# Gemini fix instruction 1 (verbatim, 2026-12-25)

Context: Rashed installed SpotlightRS 0.1.0 on real Windows 11; footer
"Ready — 0 files (service)", searching "telegram" gave no results, and the
search-box magnifier icon did not match the modern UI. Per Rashed's rule
(plan/architecture all Gemini's, code only per Gemini's instruction), the
fix below was obtained from Gemini and implemented literally.

---

Root cause: silent-failure contract bug svc<->UI + volume-open/enumeration bug. Service swallowed errors, emitted end-of-enum 0 records, UI treated as success, Tier-2 never ran, no log.

1. Causes probability order: (a) missing FILE_SHARE_READ|WRITE|DELETE on \\.\X: open -> ERROR_SHARING_VIOLATION 32; (b) buffer/cursor: FSCTL_ENUM_USN_DATA output = 8-byte next FRN + records; ERROR_MORE_DATA 234 / returned<=8 loop breaking instead of advancing StartFileReferenceNumber returns 0; (c) MFT_ENUM_DATA_V0 ok Win11 standard FRNs, V1 needs Min/MaxMajorVersion 2/3, wrong size -> ERROR_INVALID_PARAMETER 87; (d) treating errors as done hides ACCESS_DENIED 5, INVALID_FUNCTION 1 (FAT/exFAT), NOT_READY, JOURNAL_NOT_ACTIVE; (e) SE_BACKUP_NAME privilege if token disabled/non-elevated, AdjustTokenPrivileges.
Literal fix: open_volume CreateFileW(\\.\X:, FILE_GENERIC_READ, FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS). enum: MFT_ENUM_DATA_V0{0,0,i64::MAX}, 1MiB buffer, DeviceIoControl FSCTL_ENUM_USN_DATA, on error ERROR_HANDLE_EOF break, ERROR_MORE_DATA continue processing, other error return code; returned<=8 break; next_frn = first 8 bytes; parse records from offset 8; StartFileReferenceNumber = next_frn; loop. Return total_records or Win32 error code.

2. Fail-safe contract: end-of-enum frame carries explicit status. Service tracks volumes_attempted/succeeded, total_records, per-volume last_error. Only EndOfEnum{ok:true,total} if volumes_succeeded>0 && total_records>0. Else EndOfEnum{ok:false,total,error_code:last_error or ERROR_NO_MORE_FILES}, do not persist empty cache. UI: on pipe disconnect/read error/ok:false/records empty -> mark service failed, log reason, immediately run Tier-2 walk. Never footer "Ready — 0 files (service)"; show "Indexing (fallback walk)..." until Tier-2 completes.

3. Logging: C:\ProgramData\SpotlightRS\logs\spotlight-diag.log append-only line-buffered, both svc and UI, create dir at install/first run, grant Users:(OI)(CI)M on C:\ProgramData\SpotlightRS. Per-volume lines: timestamp [SVC] vol=C: drive_type=FIXED fs=NTFS open=OK err=0 enum=OK records=N elapsed_ms=M ; failures open=ERR err=5 enum=SKIP records=0; [SVC] SUMMARY volumes_ok volumes_fail total_records status; [UI] PIPE end_of_enum ok=false err=5 total=0 -> TRIGGER_TIER2_WALK; [UI] TIER2_WALK complete records=N apps_lnk=N elapsed_ms=M.

4. Walk roots explicitly include: %ProgramData%\Microsoft\Windows\Start Menu\Programs, %APPDATA%\Microsoft\Windows\Start Menu\Programs, %LOCALAPPDATA%\Programs (Telegram.exe there), %ProgramFiles%, %ProgramFiles(x86)%, Desktop/Downloads/Documents. Index .lnk and .exe anywhere, EntryKind File/Dir/Shortcut, never hide Shortcut/Exe behind type filter.

5. Icon: search magnifier embedded PNG/ICO drawn via GDI+ or pre-rendered RGBA (avoid Direct2D/COM MinGW caveats, replace Ellipse+LineTo); spec 16x16 logical, DPI sources 24/32, stroke 1.5-1.75px rounded caps, color #5F6672, vertically centered, 8px gap. App/tray/installer: assets/app.ico 16/24/32/48/256 PNG/ARGB frames; assets/app.rc `1 ICON "app.ico"`; crates/app/build.rs gnu only: x86_64-w64-mingw32-windres -O coff assets/app.rc -o OUT_DIR/app.res.o, cargo:rustc-link-arg-bins=<path> (.o directly, never .a); load resource ID 1 LoadImageW/LoadIconW for WNDCLASSEXW hIcon/hIconSm and NOTIFYICONDATAW hIcon.

6. Real-PC verification: footer Ready N>0 (service) or Indexing fallback -> Ready M>0 (walk); log has vol open=OK enum=OK records non-zero + SUMMARY status=OK, or TRIGGER_TIER2_WALK + TIER2_WALK complete non-zero; telegram returns Telegram.exe and/or Telegram.lnk, Enter launches, Ctrl+Enter Explorer select.
