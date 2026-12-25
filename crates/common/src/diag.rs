//! Diagnostic log (Gemini fix §3): append-only, line-buffered, shared by
//! spotlight-svc.exe and spotlight.exe so a silent failure can never hide
//! again. Default path: `C:\ProgramData\SpotlightRS\logs\spotlight-diag.log`
//! (`%ProgramData%` honoured). `SPOTLIGHT_LOG_PATH` overrides it for tests.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

pub fn log_path() -> PathBuf {
    if let Ok(p) = std::env::var("SPOTLIGHT_LOG_PATH") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("SpotlightRS").join("logs").join("spotlight-diag.log")
}

/// Create the log directory (install/first run, Gemini §3). Best-effort:
/// logging must never crash the app or the service.
pub fn ensure_log_dir() {
    if let Some(parent) = log_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
}

/// Append one timestamped line: `2026-12-25T13:40:01.123Z [SVC] ...`
/// (UTC ISO-8601). Flushed per line (line-buffered) so the last line
/// before a failure is on disk.
pub fn log_line(tag: &str, msg: &str) {
    let line = format!("{} [{}] {}\n", timestamp_utc(), tag, msg);
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ensure_log_dir();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

pub fn timestamp_utc() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format_unix_utc(now.as_secs() as i64, now.subsec_millis())
}

/// Civil-from-days conversion (Howard Hinnant's algorithm), no chrono dep.
pub fn format_unix_utc(secs: i64, millis: u32) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format() {
        assert_eq!(format_unix_utc(0, 0), "1970-01-01T00:00:00.000Z");
        // 2026-12-25 19:40:00 +06 == 13:40:00 UTC
        assert_eq!(format_unix_utc(1_798_206_000, 7), "2026-12-25T13:40:00.007Z");
    }
}
