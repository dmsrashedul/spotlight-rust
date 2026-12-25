//! spotlight-svc.exe — optional LocalSystem service (Gemini verdict/A/B/G).
//!
//! Enumerates NTFS volumes via FSCTL_ENUM_USN_DATA and streams journal
//! deltas via FSCTL_READ_USN_JOURNAL over `\\.\pipe\SpotlightRS` to the
//! unelevated spotlight.exe UI (Everything Service pattern).
//!
//! Usage:
//!   spotlight-svc --install    (admin: create + start service, UAC)
//!   spotlight-svc --uninstall  (admin: stop + delete service)
//!   spotlight-svc --console    (run pipe server in foreground; needs
//!                               admin for USN, else clients fall back)
//!   spotlight-svc              (service dispatcher; if not started by
//!                               SCM, falls back to --console)

#[cfg(not(windows))]
fn main() {
    println!("spotlight-svc is a Windows service. Core tests: cargo test");
}

#[cfg(windows)]
fn main() {
    win::main();
}

#[cfg(windows)]
mod win {
    use spotlight_common::diag;
    use spotlight_common::ipc::{
        encode_end_of_enum, encode_frame, end_of_enum_status, PIPE_NAME, SERVICE_NAME,
    };
    use spotlight_common::usn_win;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDrives, WriteFile, PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, NAMED_PIPE_MODE, PIPE_TYPE_BYTE,
    };
    use windows::Win32::System::Services::{
        CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW,
        OpenServiceW, RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        StartServiceW, SERVICE_ACCEPT_STOP, SERVICE_AUTO_START, SERVICE_CONTROL_STOP,
        SERVICE_ERROR_NORMAL, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
        SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
        SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };

    static STOP: AtomicBool = AtomicBool::new(false);
    static mut STATUS_HANDLE: SERVICE_STATUS_HANDLE = SERVICE_STATUS_HANDLE(std::ptr::null_mut());

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(|s| s.as_str()) {
            Some("--install") => std::process::exit(install()),
            Some("--uninstall") => std::process::exit(uninstall()),
            Some("--console") => serve_forever(),
            _ => {
                // Started by SCM? Dispatcher blocks until service stops.
                // If it errors (console launch), run as console server.
                let name = wide(SERVICE_NAME);
                let table = [
                    SERVICE_TABLE_ENTRYW {
                        lpServiceName: PWSTR(name.as_ptr() as *mut u16),
                        lpServiceProc: Some(service_main),
                    },
                    SERVICE_TABLE_ENTRYW {
                        lpServiceName: PWSTR(std::ptr::null_mut()),
                        lpServiceProc: None,
                    },
                ];
                let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
                if ok.is_err() {
                    serve_forever();
                }
            }
        }
    }

    fn set_status(state: SERVICE_STATUS_CURRENT_STATE) {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: SERVICE_ACCEPT_STOP,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: 0,
        };
        unsafe {
            let _ = SetServiceStatus(STATUS_HANDLE, &status);
        }
    }

    unsafe extern "system" fn service_ctrl(
        control: u32,
        _event_type: u32,
        _event_data: *mut core::ffi::c_void,
        _context: *mut core::ffi::c_void,
    ) -> u32 {
        if control == SERVICE_CONTROL_STOP {
            STOP.store(true, Ordering::SeqCst);
            set_status(SERVICE_STOP_PENDING);
        }
        0
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let name = wide(SERVICE_NAME);
        if let Ok(h) = RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(service_ctrl), None)
        {
            STATUS_HANDLE = h;
        }
        set_status(SERVICE_START_PENDING);
        set_status(SERVICE_RUNNING);
        serve_forever();
        set_status(SERVICE_STOPPED);
    }

    fn install() -> i32 {
        unsafe {
            let scm = match OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), 0xF003F) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("OpenSCManager failed (run as administrator): {e}");
                    return 1;
                }
            };
            let exe = std::env::current_exe().unwrap_or_default();
            let name = wide(SERVICE_NAME);
            let display = wide("SpotlightRS Index Service (codename)");
            let path = wide(&format!("\"{}\"", exe.display()));
            let svc = CreateServiceW(
                scm,
                PCWSTR(name.as_ptr()),
                PCWSTR(display.as_ptr()),
                0xF01FF, // SERVICE_ALL_ACCESS
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(), // LocalSystem
                PCWSTR::null(),
            );
            let svc = match svc {
                Ok(h) => h,
                Err(_) => match OpenServiceW(scm, PCWSTR(name.as_ptr()), 0xF01FF) {
                    Ok(h) => h, // already exists
                    Err(e) => {
                        eprintln!("CreateService failed: {e}");
                        let _ = CloseServiceHandle(scm);
                        return 1;
                    }
                },
            };
            let _ = StartServiceW(svc, None);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            println!("{SERVICE_NAME} installed and started.");
            0
        }
    }

    fn uninstall() -> i32 {
        unsafe {
            let scm = match OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), 0xF003F) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("OpenSCManager failed (run as administrator): {e}");
                    return 1;
                }
            };
            let name = wide(SERVICE_NAME);
            match OpenServiceW(scm, PCWSTR(name.as_ptr()), 0xF01FF) {
                Ok(svc) => {
                    let mut status = SERVICE_STATUS::default();
                    let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let r = DeleteService(svc);
                    let _ = CloseServiceHandle(svc);
                    let _ = CloseServiceHandle(scm);
                    match r {
                        Ok(()) => {
                            println!("{SERVICE_NAME} uninstalled.");
                            0
                        }
                        Err(e) => {
                            eprintln!("DeleteService failed: {e}");
                            1
                        }
                    }
                }
                Err(e) => {
                    eprintln!("OpenService failed: {e}");
                    let _ = CloseServiceHandle(scm);
                    1
                }
            }
        }
    }

    fn fixed_drives() -> Vec<u8> {
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for i in 0..26u8 {
            if mask & (1u32 << i) == 0 {
                continue;
            }
            let root = wide(&format!("{}:\\", (b'A' + i) as char));
            let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
            if kind == 3 {
                // DRIVE_FIXED only; network/removable excluded (Gemini H)
                out.push(b'A' + i);
            }
        }
        out
    }

    fn write_all(pipe: HANDLE, bytes: &[u8]) -> bool {
        let mut written: u32 = 0;
        let ok = unsafe { WriteFile(pipe, Some(bytes), Some(&mut written), None).is_ok() };
        ok && written as usize == bytes.len()
    }

    /// Serve one connected UI client: full USN enum for every fixed NTFS
    /// volume, end-of-enum WITH explicit status (Gemini fix §2), then
    /// journal deltas until disconnect/stop. Every volume result is
    /// logged with its real Win32 error (Gemini fix §3) — nothing is
    /// silently skipped any more.
    fn serve_client(pipe: HANDLE) {
        let drives = fixed_drives();
        struct Vol {
            drive: u8,
            handle: usn_win::VolumeHandle,
            journal_id: u64,
            next_usn: i64,
        }
        let mut vols: Vec<Vol> = Vec::new();
        let mut volumes_attempted = 0usize;
        let mut volumes_succeeded = 0usize;
        let mut total_records: u64 = 0;
        let mut last_error: u32 = 0;
        for drive in drives {
            if STOP.load(Ordering::SeqCst) {
                return;
            }
            volumes_attempted += 1;
            let t0 = std::time::Instant::now();
            let fs = usn_win::volume_fs_name(drive);
            let handle = match usn_win::open_volume(drive) {
                Ok(h) => h,
                Err(code) => {
                    last_error = code;
                    diag::log_line(
                        "SVC",
                        &format!(
                            "vol={}: drive_type=FIXED fs={} open=ERR err={} enum=SKIP records=0 elapsed_ms={}",
                            drive as char,
                            fs,
                            code,
                            t0.elapsed().as_millis()
                        ),
                    );
                    continue;
                }
            };
            let journal = usn_win::query_journal(&handle);
            let mut client_gone = false;
            // Pipe flush batches: 25,000 records or 250ms (ChatGPT
            // walking §6) so the UI seals incremental segments instead
            // of waiting for EndOfEnum.
            let mut pending: Vec<u8> = Vec::with_capacity(1 << 20);
            let mut pending_records = 0usize;
            let mut last_flush = std::time::Instant::now();
            let enum_result = usn_win::enum_volume(&handle, &mut |records| {
                for r in records {
                    pending.extend_from_slice(&encode_frame(drive, r));
                }
                pending_records += records.len();
                if pending_records >= 25_000
                    || last_flush.elapsed() >= std::time::Duration::from_millis(250)
                {
                    if !write_all(pipe, &pending) {
                        client_gone = true;
                        return false;
                    }
                    pending.clear();
                    pending_records = 0;
                    last_flush = std::time::Instant::now();
                }
                true
            });
            if !client_gone && !pending.is_empty() && !write_all(pipe, &pending) {
                client_gone = true;
            }
            if client_gone {
                diag::log_line("SVC", "client disconnected during enum");
                return;
            }
            match enum_result {
                Ok(records) => {
                    volumes_succeeded += 1;
                    total_records += records as u64;
                    diag::log_line(
                        "SVC",
                        &format!(
                            "vol={}: drive_type=FIXED fs={} open=OK err=0 enum=OK records={} elapsed_ms={}",
                            drive as char,
                            fs,
                            records,
                            t0.elapsed().as_millis()
                        ),
                    );
                    match journal {
                        Ok(j) => vols.push(Vol {
                            drive,
                            handle,
                            journal_id: j.journal_id,
                            next_usn: j.next_usn,
                        }),
                        Err(code) => {
                            diag::log_line(
                                "SVC",
                                &format!(
                                    "vol={}: journal=ERR err={} (enum ok, live deltas off for this volume)",
                                    drive as char, code
                                ),
                            );
                        }
                    }
                }
                Err(code) => {
                    last_error = code;
                    diag::log_line(
                        "SVC",
                        &format!(
                            "vol={}: drive_type=FIXED fs={} open=OK err=0 enum=ERR err={} records=0 elapsed_ms={}",
                            drive as char,
                            fs,
                            code,
                            t0.elapsed().as_millis()
                        ),
                    );
                }
            }
        }
        let volumes_fail = volumes_attempted - volumes_succeeded;
        let (ok, error_code) = end_of_enum_status(volumes_succeeded, total_records, last_error);
        diag::log_line(
            "SVC",
            &format!(
                "SUMMARY volumes_ok={} volumes_fail={} total_records={} status={} err={}",
                volumes_succeeded,
                volumes_fail,
                total_records,
                if ok { "OK" } else { "FAIL" },
                error_code
            ),
        );
        if !write_all(pipe, &encode_end_of_enum(ok, total_records, error_code)) {
            return;
        }
        if !ok {
            // Gemini fix §2: UI will run Tier-2 walk. Keep pipe open only
            // briefly is pointless — close so UI fallback starts at once.
            return;
        }
        // Journal delta streaming (fix-4 idle): adaptive backoff
        // 500ms -> 2000ms when no deltas, no IPC when nothing changed;
        // deltas batched >=250ms or >=4096 records before pipe write.
        let mut idle_sleep_ms: u64 = 500;
        let mut pending: Vec<u8> = Vec::new();
        let mut pending_records = 0usize;
        let mut pending_since: Option<std::time::Instant> = None;
        while !STOP.load(Ordering::SeqCst) {
            let mut any = false;
            for vol in vols.iter_mut() {
                if vol.next_usn == i64::MAX {
                    continue;
                }
                match usn_win::read_journal(&vol.handle, vol.journal_id, vol.next_usn) {
                    Ok((next, records)) => {
                        vol.next_usn = next;
                        if !records.is_empty() {
                            any = true;
                            if pending_since.is_none() {
                                pending_since = Some(std::time::Instant::now());
                            }
                            for r in &records {
                                pending.extend_from_slice(&encode_frame(vol.drive, r));
                            }
                            pending_records += records.len();
                        }
                    }
                    Err(code) => {
                        diag::log_line(
                            "SVC",
                            &format!(
                                "vol={}: journal read err={} — streaming stopped, Rescan re-syncs",
                                vol.drive as char, code
                            ),
                        );
                        vol.next_usn = i64::MAX;
                    }
                }
            }
            let flush = pending_records >= 4096
                || pending_since
                    .map(|t| t.elapsed() >= std::time::Duration::from_millis(250))
                    .unwrap_or(false);
            if flush && !pending.is_empty() {
                if !write_all(pipe, &pending) {
                    return;
                }
                pending.clear();
                pending.shrink_to_fit();
                pending_records = 0;
                pending_since = None;
            }
            if any {
                idle_sleep_ms = 500;
                // Short coalesce wait so a burst batches to 250ms.
                std::thread::sleep(std::time::Duration::from_millis(50));
            } else {
                std::thread::sleep(std::time::Duration::from_millis(idle_sleep_ms));
                idle_sleep_ms = (idle_sleep_ms * 2).min(2000);
            }
        }
    }

    fn serve_forever() {
        diag::ensure_log_dir();
        diag::log_line("SVC", &format!("start version={}", env!("CARGO_PKG_VERSION")));
        let priv_err = usn_win::enable_backup_privilege();
        diag::log_line("SVC", &format!("SeBackupPrivilege enable err={priv_err}"));
        while !STOP.load(Ordering::SeqCst) {
            let name = wide(PIPE_NAME);
            let pipe = unsafe {
                CreateNamedPipeW(
                    PCWSTR(name.as_ptr()),
                    PIPE_ACCESS_DUPLEX,
                    NAMED_PIPE_MODE(PIPE_TYPE_BYTE.0),
                    4, // max instances
                    1024 * 1024,
                    64 * 1024,
                    0,
                    None,
                )
            };
            if pipe == INVALID_HANDLE_VALUE {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
            let connected = unsafe { ConnectNamedPipe(pipe, None) };
            // ERROR_PIPE_CONNECTED (535) also means a client is there.
            let ok = connected.is_ok()
                || connected
                    .as_ref()
                    .err()
                    .map(|e| e.code().0 as u32 & 0xFFFF == 535)
                    .unwrap_or(false);
            if ok {
                serve_client(pipe);
            }
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
                let _ = CloseHandle(pipe);
            }
        }
    }
}
