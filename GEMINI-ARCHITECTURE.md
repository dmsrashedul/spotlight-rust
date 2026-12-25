# Gemini Architecture (verbatim as delivered to builder)

Source: Gemini chat https://gemini.google.com/app/4e1d9a91b37d3dbf (account wpansarali@gmail.com, 2026-12-25 evening Dhaka). Rashed's rule: plan/architecture is Gemini's; code follows this instruction. Note from parent: section tables/citations condensed only where formatting required.

Recommended Architecture (Direct Verdict)

Build a split-binary, hybrid-indexed Windows 11 launcher in pure Rust using the `windows` crate:

1. `spotlight-svc.exe` (optional Windows Service, ~1–2 MB RAM) — runs as `LocalSystem` only when installed, enumerates NTFS volumes via `FSCTL_ENUM_USN_DATA` and streams deltas via `FSCTL_READ_USN_JOURNAL` over a named pipe (modeled on the Everything Service pattern).

2. `spotlight.exe` (single small UI + fallback binary) — connects to the pipe if available; otherwise falls back automatically to a no-admin parallel directory walk (`ReadDirectoryChangesW` for live deltas, `FindFirstFileExW` / `jwalk` for initial scan).

3. In-memory index: Arena-backed File-Record Table + Parent-Directory Table + Interned Name/Ext Pool + Flat ASCII/UTF-8 Lowercase Name Slice, paired with a SIMD-accelerated scan (for 500k–1M entries) and an optional trigram posting index only if multi-drive counts exceed ~1.5M.

What I would NOT do (and why):
- Do NOT use Windows Search Index API as the primary engine. It is heavy, slow to catch up on rapid churn, biased toward indexed user libraries rather than "any file anywhere", and gives you poor control over latency and memory.
- Do NOT put a prefix trie on top of 500k–1M file records. Node-heavy tries bloat RAM, thrash L2/L3 caches, and still struggle with substring/fuzzy queries (which users expect in Spotlight).
- Do NOT run the UI process permanently elevated (runAs admin) just to read MFT. Elevated UI windows break drag-and-drop from non-elevated apps (UIPI), complicate hotkey/shell integration, and launch child files/folders with admin privileges.
- Do NOT make x86_64-pc-windows-gnu cross-compilation a hard requirement for every Win32/DirectComposition API. MinGW headers/import libraries lag behind newer Windows 11 SDK structs and COM vtables; keep the core indexer + cache + search engine strictly gnu-clean, and verify Win32/DWM/DirectComposition linkage in CI (or target msvc when using bleeding-edge COM interfaces).

A. Indexing Strategy & Privilege Model
- NTFS MFT / USN Enumeration (FSCTL_ENUM_USN_DATA): Fastest, Admin/Service, primary on NTFS/ReFS.
- Parallel Directory Walk (FindFirstFileExW): Fast on warm SSDs, standard user, no-admin fallback & non-NTFS/network roots.
- Windows Search Index: skip for v1.
Everything separates privileged volume reading into a tiny background service so UI runs as normal user. Mirror that:
- Tier 1: If spotlight-svc running, query NTFS via DeviceIoControl FSCTL_ENUM_USN_DATA building (file_ref, parent_ref, name, attrs), reconstruct paths via parent_ref -> entry map (avoid per-file OpenFileById during initial build).
- Tier 2: No service: enumerate accessible roots in parallel using Win32 directory handles (FILE_FLAG_BACKUP_SEMANTICS where allowed), skipping AccessDenied cleanly rather than aborting.

B. Live Updates: FSCTL_READ_USN_JOURNAL
Dedicated per-volume watcher thread (or overlapped I/O), coalescing batch queue 25–50ms debounce.
- Persist (volume_guid, journal_id, next_usn) with cache.
- Handle USN_RECORD_V2 and V3, mask reasons (FILE_CREATE, RENAME_OLD_NAME, RENAME_NEW_NAME, FILE_DELETE, CLOSE).
- Rename: pair OLD (removal) with NEW (insert); directory rename updates parent_ref/prefix, don't walk descendants eagerly.
- Wrap/overflow: ERROR_JOURNAL_ENTRY_DELETED, journal_id/volume GUID change, dismount, long sleep restart => mark volume dirty, async FSCTL_ENUM_USN_DATA re-sync, serve stale with "Syncing…" badge until swap.

C. In-Memory Index & Ranking (500k–1M)
- volumes: Vec<VolumeMeta>; dirs: Vec<DirNode>(parent_dir_id u32, name_off u32, name_len u16, volume_id u16); files: Vec<FileNode>(dir_id u32, name_off u32, name_len u16, file_ref u64, flags u16); string arena name_bytes Vec<u8> + parallel lowercase ASCII buffer (+ Unicode fallback non-ASCII).
- Path materialization only for top N (50–100) hits, walking dir_id chains.
- No trie, sorted array weak alone, trigram only >1.5M, contiguous flat SIMD-friendly scan best for v1, tombstones + periodic compaction.
- Ranking: exact > prefix > word-boundary prefix (after -, _, ., space, camelCase) > substring > ordered subsequence/fuzzy; tie-break shorter name, recency/pinned. Never filter by extension.

D. Persistence & Cache
Binary cache per volume (%LOCALAPPDATA%\SpotlightRS\vol_<guid>.idx), atomic write-temp-and-replace. Header: magic, schema version, pointer_width, volume_guid, journal_id, last_usn, record_count, crc64/xxhash64. Body aligned flat slices, single buffered/mmap read, zero per-item allocation. Mismatch schema/guid/journal/last_usn below oldest => background rebuild that volume only.

E. Native Win32 UI (windows crate)
- Borderless popup WS_POPUP, WS_EX_TOPMOST, WS_EX_TOOLWINDOW, rounded DwmSetWindowAttribute DWMWA_WINDOW_CORNER_PREFERENCE, Win11 backdrop DWMWA_SYSTEMBACKDROP_TYPE DWMSBT_TRANSIENTWINDOW/Acrylic.
- RegisterHotKey Alt+Space, configurable fallback on conflict.
- Per-Monitor V2 DPI, centered on MonitorFromPoint(cursor)/foreground monitor.
- Single instance named mutex + WM_COPYDATA/event to focus existing.
- Shell_NotifyIconW tray; hide on WM_KILLFOCUS with brief ignore window after ShowWindow.
- Icons: never SHGetFileInfoW in search loop; lazy bounded LRU for visible rows, generic fallbacks while loading.
- Enter ShellExecuteExW; Ctrl+Enter explorer.exe /select,"<path>".
- Pitfalls: Alt+Space system menu collision, WS_EX_LAYERED + DWM backdrop alpha fight, WM_ACTIVATE multi-monitor.

F. Crates & gnu cross-compile
- windows crate features Win32_System_Ioctl, Win32_Storage_FileSystem, Win32_UI_WindowsAndMessaging, Win32_UI_Shell, Win32_Graphics_Dwm, Win32_Foundation.
- rayon (fallback walk), crossbeam-channel (UI/watcher queues), xxhash-rust or crc32fast, bytemuck (alignment care) or explicit LE readers.
- gnu works for core/crossbeam/rayon/basic Win32; risks: custom COM/DirectComposition, .rc manifest/icon, newer SDK constants in old MinGW libs; isolate FFI #[cfg(windows)], smoke-test Win11.

G. Structure & Build Order
spotlight-rs/ Cargo.toml workspace; crates/common (cache, arena, matcher, ranking, IPC); crates/svc (optional service USN enum+journal); crates/app (Win32 UI, hotkey, tray, fallback walker, LRU icon cache).
Threads: UI, search worker pool (cancellation per keystroke), USN/watcher per volume, cache writer/compactor.
- v1 workable: flat index + case-insensitive substring/prefix matcher + fallback parallel walker + basic Win32 search box + Enter/Ctrl+Enter + cache save/load.
- v2 polish: spotlight-svc USN journal live updates + DWM acrylic/rounded + fuzzy/word-boundary ranking + LRU shell icons + tombstone compaction.

H. Pitfalls & Honest Limits
First index seconds on large drives, SSD vs HDD dominates. Unsigned exe SmartScreen; service install needs UAC. Alt+Space conflicts (PowerToys/IME) — tray rebind. Network/exFAT/FAT32 no USN — exclude by default or cap/opt-in.
