# SpotlightRS — Spotlight-style file search for Windows, in pure Rust

A macOS Spotlight-style search box for Windows: press **Alt+Space**, type a
name, and any file, folder, or installed application appears within
milliseconds — no extension or type filtering, ever.

> Working codename: `spotlight-rust` / SpotlightRS. The final product name
> is still to be chosen by the author.

## Download

Grab `SpotlightRS-Setup.exe` from the
[latest release](https://github.com/dmsrashedul/spotlight-rust/releases) and
run it. One file, nothing else to launch.

- The installer asks for admin (UAC) once: it installs a LocalSystem index
  service so NTFS volumes can be enumerated via the USN journal. The search
  UI itself always runs as your normal user, never elevated.
- SmartScreen may warn because the installer is unsigned:
  **More info → Run anyway**.
- Upgrading: just run the newer Setup over the old install. No uninstall
  needed; the installer stops the old service/UI, replaces files, restarts.

## Features

- **Alt+Space** global hotkey, borderless modern popup, tray icon,
  Per-Monitor V2 DPI, blinking caret with visible focus state.
  At Windows logon it starts **hidden in the tray** (`--hidden`
  autostart); the search box only appears when you press Alt+Space,
  click the tray icon, or launch it manually.
- **Any file**: images, videos, folders, documents, extensionless files —
  everything on every fixed drive is indexed, nothing filtered by type.
- **Applications first**: installed apps from the Windows AppsFolder
  (UWP/Store and Win32), Start Menu/Desktop shortcuts and `.url` files,
  deduplicated, with real app icons and an App badge.
- **Full-path search**: paste `C:\ProgramData\SpotlightRS\logs\spotlight-diag.log`
  and it is result #1, even if unindexed. Partial paths
  (`logs\spotlight-diag`) and folder paths ending in `\` (lists children)
  work too. **Enter** opens, **Ctrl+Enter** reveals in Explorer.
- **Real icons and thumbnails**: app icons via `IShellItemImageFactory`,
  image/video thumbnails asynchronously, clean modern file-type tiles for
  everything else (original programmatic art, no copied icons).
- **Search while indexing**: results appear incrementally from the first
  second; the footer shows indexing progress and only says Ready when done.
- **Fail-safe**: if the service index is unavailable the app falls back to
  its own parallel directory walk — it never shows "Ready — 0 files".
- **Live updates**: USN journal deltas (service) / `ReadDirectoryChangesW`
  (fallback), coalesced so idle CPU stays at ~0%.

## Measured performance (author's PC, v0.1.7)

- 1,642,469 files indexed, 138 apps
- **94.9 MB RAM, 0% idle CPU** in Task Manager at Ready
  (index data itself ~58 MB: 16-byte packed entries + name arena +
  parent-chain directory table)
- Search results in single-digit to low-double-digit milliseconds

For reference, voidtools Everything publishes roughly 100 MB RAM per
1 million files; this app measured 94.9 MB at 1.64 million files on the
author's machine. Your numbers will vary with file count and name lengths.

## Architecture

Pure Rust, native Win32 via the `windows` crate. No Electron, no WebView.

- `crates/app` — unelevated UI + no-admin parallel-walk fallback indexer
- `crates/svc` — optional LocalSystem service: NTFS `FSCTL_ENUM_USN_DATA`
  enumeration + `FSCTL_READ_USN_JOURNAL` live deltas over a named pipe
- `crates/common` — search index engine: packed 16-byte entries, name arena,
  parent-chain `DirNode` table, immutable segment snapshots, ranking
  (exact > prefix > word-boundary > substring > subsequence, apps boosted),
  compact binary cache for instant relaunch, USN record parsing

Design and fix research notes are kept in the repo for provenance:
`GEMINI-ARCHITECTURE.md`, `GEMINI-FIX-*.md`, `CHATGPT-WALKING.md`,
`CHATGPT-FIX7-CROSSCHECK.md`.

Diagnostics log: `C:\ProgramData\SpotlightRS\logs\spotlight-diag.log`

## Build from source

Requirements: Rust (stable), Python 3 with Pillow (icon generation), and for
the Windows build the `x86_64-pc-windows-gnu` target with MinGW-w64
(`x86_64-w64-mingw32-gcc`, `x86_64-w64-mingw32-windres`) plus NSIS for the
installer. The project is developed and cross-compiled from Linux; the
index/search core also builds and tests on Linux.

```sh
# 1. Generate icon assets (original art, committed outputs are gitignored)
python3 tools/make_icons.py

# 2. Run the core test suite
cargo test --release

# 3. Cross-compile the Windows binaries
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu

# 4. Build the installer (expects spotlight.exe + spotlight-svc.exe in dist/)
makensis installer.nsi
```

## License

MIT — see [LICENSE](LICENSE). Contributions welcome.
