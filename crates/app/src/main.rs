#![cfg_attr(windows, windows_subsystem = "windows")]
//! spotlight.exe — Spotlight-like instant file search for Windows.
//! Pure Rust, native Win32 via the `windows` crate (Gemini architecture:
//! GEMINI-ARCHITECTURE.md). UI runs unelevated; NTFS USN indexing is done
//! by the optional spotlight-svc.exe service over a named pipe, with a
//! no-admin parallel directory walk fallback.

#[cfg(not(windows))]
fn main() {
    println!("spotlight is a Windows app. Core engine tests: cargo test");
}

#[cfg(windows)]
mod apps_win;
#[cfg(windows)]
mod indexer;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() {
    ui::run();
}
