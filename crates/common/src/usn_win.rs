//! NTFS USN enumeration + journal reading (Gemini sections A/B,
//! Gemini fix §1 literal implementation).
//! Windows-only; all byte parsing lives in the platform-independent core
//! (`parse_usn_records`) so it is unit-tested on Linux.
//!
//! Opening `\\.\C:` requires admin / LocalSystem — that is exactly why
//! Gemini's architecture puts this in spotlight-svc.exe and keeps the UI
//! unelevated. Every function returns the real Win32 error code on
//! failure (Gemini fix §1d: never swallow ACCESS_DENIED /
//! SHARING_VIOLATION / INVALID_FUNCTION / JOURNAL_NOT_ACTIVE) so the
//! service can log it and the UI can fall back to the parallel walk.

use crate::{parse_usn_records, UsnRecord};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetVolumeInformationW, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub struct VolumeHandle(pub HANDLE);

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Extract the plain Win32 error code from a windows-crate error.
pub fn win32_code(e: &windows::core::Error) -> u32 {
    (e.code().0 as u32) & 0xFFFF
}

/// Gemini fix §1e: enable SE_BACKUP_NAME on our token if present
/// (LocalSystem service token normally has it, possibly disabled).
/// Best-effort; returns the Win32 error code (0 = enabled / already on).
/// Failure is logged by the caller, never fatal by itself — the volume
/// open that follows reports the real error.
pub fn enable_backup_privilege() -> u32 {
    unsafe {
        let mut token = HANDLE(std::ptr::null_mut());
        if let Err(e) = OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) {
            return win32_code(&e);
        }
        let name = wide("SeBackupPrivilege");
        let mut luid = LUID::default();
        let r = LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(name.as_ptr()), &mut luid);
        if let Err(e) = r {
            let code = win32_code(&e);
            let _ = CloseHandle(token);
            return code;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let r = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        // AdjustTokenPrivileges can "succeed" with ERROR_NOT_ALL_ASSIGNED.
        let last = GetLastError().0;
        let _ = CloseHandle(token);
        match r {
            Ok(()) => last,
            Err(e) => win32_code(&e),
        }
    }
}

/// Filesystem name for a drive root ("NTFS", "exFAT", ...), for diag log.
pub fn volume_fs_name(drive: u8) -> String {
    let root = wide(&format!("{}:\\", drive as char));
    let mut fs = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(root.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut fs),
        )
    };
    if ok.is_err() {
        return "UNKNOWN".to_string();
    }
    let len = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
    String::from_utf16_lossy(&fs[..len])
}

/// Open `\\.\X:` for USN access — Gemini fix §1 literal flags:
/// FILE_GENERIC_READ, FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,
/// OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS.
/// Err = real Win32 error code (5 ACCESS_DENIED, 32 SHARING_VIOLATION, ...).
pub fn open_volume(drive: u8) -> Result<VolumeHandle, u32> {
    let path = format!(r"\\.\{}:", drive as char);
    let w = wide(&path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| win32_code(&e))?;
    Ok(VolumeHandle(handle))
}

/// FSCTL_ENUM_USN_DATA full-volume enumeration — Gemini fix §1 literal:
/// MFT_ENUM_DATA_V0{0,0,i64::MAX}, 1MiB buffer, ERROR_HANDLE_EOF break,
/// ERROR_MORE_DATA continue processing the returned records, other error
/// returns its code, returned<=8 break, next_frn = first 8 bytes, parse
/// records from offset 8, StartFileReferenceNumber = next_frn, loop.
/// `on_batch` returning false stops early (client disconnected).
/// Ok(total_records) or Err(win32_error_code).
pub fn enum_volume(
    vol: &VolumeHandle,
    on_batch: &mut dyn FnMut(&[UsnRecord]) -> bool,
) -> Result<usize, u32> {
    const ERROR_HANDLE_EOF: u32 = 38;
    const ERROR_MORE_DATA: u32 = 234;
    let mut input = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: i64::MAX,
    };
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0usize;
    loop {
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                vol.0,
                FSCTL_ENUM_USN_DATA,
                Some(&input as *const _ as *const _),
                std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        if let Err(e) = ok {
            let code = win32_code(&e);
            if code == ERROR_HANDLE_EOF {
                break;
            }
            if code != ERROR_MORE_DATA {
                return Err(code);
            }
            // ERROR_MORE_DATA: process what was returned, then continue.
        }
        if returned <= 8 {
            break;
        }
        let next_frn = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let records = parse_usn_records(&buf[8..returned as usize]);
        total += records.len();
        if !records.is_empty() && !on_batch(&records) {
            break;
        }
        input.StartFileReferenceNumber = next_frn;
    }
    Ok(total)
}

pub struct JournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

pub fn query_journal(vol: &VolumeHandle) -> Result<JournalInfo, u32> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut returned: u32 = 0;
    unsafe {
        DeviceIoControl(
            vol.0,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut data as *mut _ as *mut _),
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| win32_code(&e))?;
    Ok(JournalInfo {
        journal_id: data.UsnJournalID,
        first_usn: data.FirstUsn,
        next_usn: data.NextUsn,
        lowest_valid_usn: data.LowestValidUsn,
    })
}

/// Reason mask (Gemini B): create, delete, rename old/new, close.
pub const REASON_MASK: u32 = 0x0000_0100 // FILE_CREATE
    | 0x0000_0200 // FILE_DELETE
    | 0x0000_1000 // RENAME_OLD_NAME
    | 0x0000_2000 // RENAME_NEW_NAME
    | 0x8000_0000; // CLOSE

/// One FSCTL_READ_USN_JOURNAL batch starting at `start_usn`.
/// Returns (next_usn, records). Err(win32 code) on journal wrap/deleted
/// (ERROR_JOURNAL_ENTRY_DELETED etc.) — caller marks volume dirty and
/// stops streaming it rather than sending bad deltas (Gemini B).
pub fn read_journal(
    vol: &VolumeHandle,
    journal_id: u64,
    start_usn: i64,
) -> Result<(i64, Vec<UsnRecord>), u32> {
    let input = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: start_usn,
        ReasonMask: REASON_MASK,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: journal_id,
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut returned: u32 = 0;
    unsafe {
        DeviceIoControl(
            vol.0,
            FSCTL_READ_USN_JOURNAL,
            Some(&input as *const _ as *const _),
            std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
            Some(buf.as_mut_ptr() as *mut _),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| win32_code(&e))?;
    if returned < 8 {
        return Ok((start_usn, Vec::new()));
    }
    let next_usn = i64::from_le_bytes(buf[0..8].try_into().unwrap());
    let records = parse_usn_records(&buf[8..returned as usize]);
    Ok((next_usn, records))
}
