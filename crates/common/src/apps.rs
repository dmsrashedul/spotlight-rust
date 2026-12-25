//! AppIndex model (Gemini fix-3): canonical app entries merged from
//! Shell AppsFolder (UWP + Win32), Start Menu/Desktop .lnk + .url and
//! App Paths registry. Platform-independent: dedupe, ranking inputs,
//! launch-target construction and the separate apps cache are all
//! unit-tested on any OS; COM enumeration lives in the app crate.

use crate::{strip_ext, Index, KIND_APP, KIND_WEB};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppSource {
    AppsFolder,
    Shortcut, // Start Menu / Desktop .lnk
    Web,      // .url
    AppPaths,
}

impl AppSource {
    /// Dedupe winner priority: AppsFolder > .lnk > App Paths > raw exe.
    /// .url sits with shortcuts (it is the only source for web apps).
    pub fn priority(self) -> u8 {
        match self {
            AppSource::AppsFolder => 0,
            AppSource::Shortcut => 1,
            AppSource::Web => 1,
            AppSource::AppPaths => 2,
        }
    }
    pub fn tag(self) -> &'static str {
        match self {
            AppSource::AppsFolder => "appsfolder",
            AppSource::Shortcut => "lnk",
            AppSource::Web => "url",
            AppSource::AppPaths => "apppaths",
        }
    }
    fn from_tag(s: &str) -> Option<AppSource> {
        match s {
            "appsfolder" => Some(AppSource::AppsFolder),
            "lnk" => Some(AppSource::Shortcut),
            "url" => Some(AppSource::Web),
            "apppaths" => Some(AppSource::AppPaths),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppEntry {
    pub name: String, // display name, no .lnk/.url extension
    pub aumid: Option<String>,
    /// Real launch path: .lnk/.url file, target .exe, or URL for web.
    pub path: Option<String>,
    /// Resolved target exe (from .lnk resolution / App Paths), for
    /// canonical dedupe against AppsFolder entries.
    pub target: Option<String>,
    /// Shell parsing name for icon extraction (shell:AppsFolder\<aumid>
    /// or a filesystem path).
    pub parsing: Option<String>,
    pub source: AppSource,
}

impl AppEntry {
    pub fn kind(&self) -> u8 {
        if self.source == AppSource::Web {
            KIND_WEB
        } else {
            KIND_APP
        }
    }
    /// Canonical dedupe key: aumid_lower if present, else resolved
    /// target exe path lower, else normalized name+kind.
    pub fn canonical_key(&self) -> String {
        if let Some(a) = &self.aumid {
            if !a.trim().is_empty() {
                return format!("aumid:{}", a.trim().to_lowercase());
            }
        }
        if let Some(t) = &self.target {
            if is_real_path(t) {
                return format!("exe:{}", t.trim().to_lowercase());
            }
        }
        if self.source == AppSource::AppPaths {
            if let Some(p) = &self.path {
                if is_real_path(p) {
                    return format!("exe:{}", p.trim().to_lowercase());
                }
            }
        }
        format!("name:{}:{}", normalize_app_name(&self.name), self.kind())
    }
    /// Secondary suppression key: normalized display name. A raw
    /// Telegram.exe / Telegram.lnk file hit whose stem normalizes to
    /// an app's name is the same app (winner = the app row).
    pub fn name_key(&self) -> String {
        normalize_app_name(&self.name)
    }
}

pub fn is_real_path(p: &str) -> bool {
    let b = p.as_bytes();
    (b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || p.starts_with("\\\\")
}

/// Normalize for dedupe: lowercase, strip .lnk/.url/.exe, strip
/// "(x64)"/"(x86)"/"(64-bit)" and trailing "shortcut" noise,
/// collapse whitespace, trim separators.
pub fn normalize_app_name(name: &str) -> String {
    let mut s = name.trim().to_lowercase();
    for ext in ["lnk", "url", "exe"] {
        s = strip_ext(&s, ext).to_string();
    }
    for noise in ["(x64)", "(x86)", "(64-bit)", "(32-bit)", "(64 bit)", "(32 bit)"] {
        s = s.replace(noise, " ");
    }
    let mut words: Vec<&str> = s.split_whitespace().collect();
    while matches!(words.last(), Some(&"shortcut") | Some(&"-") | Some(&"–")) {
        words.pop();
    }
    words.join(" ").trim_matches(|c| c == '-' || c == ' ').to_string()
}

/// Merge + dedupe: same canonical key keeps the winner by source
/// priority; the winner absorbs aumid/path/target/parsing from losers
/// when it lacks them (App Paths is a resolver, never a duplicate).
/// Also dedupes by normalized name when one side is AppsFolder and
/// the other resolves to the same display name (Settings appears as
/// AppsFolder AUMID and sometimes a .lnk with no resolvable target).
pub fn dedupe_apps(entries: Vec<AppEntry>) -> Vec<AppEntry> {
    let mut out: Vec<AppEntry> = Vec::new();
    for e in entries {
        if e.name.trim().is_empty() {
            continue;
        }
        let key = e.canonical_key();
        let pos = out.iter().position(|o: &AppEntry| {
            o.canonical_key() == key
                || (o.name_key() == e.name_key()
                    && o.kind() == e.kind()
                    && (o.source == AppSource::AppsFolder
                        || e.source == AppSource::AppsFolder
                        || o.target.is_some() && o.target == e.target))
        });
        match pos {
            None => out.push(e),
            Some(i) => {
                let existing = &mut out[i];
                if e.source.priority() < existing.source.priority() {
                    // New winner; absorb fields it lacks from the loser.
                    let mut winner = e;
                    if winner.aumid.is_none() {
                        winner.aumid = existing.aumid.take();
                    }
                    if winner.path.is_none() {
                        winner.path = existing.path.take();
                    }
                    if winner.target.is_none() {
                        winner.target = existing.target.take();
                    }
                    if winner.parsing.is_none() {
                        winner.parsing = existing.parsing.take();
                    }
                    *existing = winner;
                } else {
                    if existing.aumid.is_none() {
                        existing.aumid = e.aumid;
                    }
                    if existing.path.is_none() {
                        existing.path = e.path;
                    }
                    if existing.target.is_none() {
                        existing.target = e.target;
                    }
                    if existing.parsing.is_none() {
                        existing.parsing = e.parsing;
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

/// What Enter / Ctrl+Enter should execute for an app row.
#[derive(Clone, Debug, PartialEq)]
pub enum LaunchTarget {
    /// ShellExecuteExW this (shell:AppsFolder\<aumid>, path, or URL).
    Open(String),
    /// explorer.exe /select,"<path>"
    Reveal(String),
    /// Open the AppsFolder itself (pure UWP Ctrl+Enter).
    AppsFolder,
}

pub fn launch_target(
    aumid: Option<&str>,
    path: Option<&str>,
    target: Option<&str>,
    ctrl: bool,
) -> LaunchTarget {
    let real = [target, path]
        .into_iter()
        .flatten()
        .find(|p| is_real_path(p));
    if ctrl {
        return match real {
            Some(p) => LaunchTarget::Reveal(p.to_string()),
            None => LaunchTarget::AppsFolder,
        };
    }
    if let Some(a) = aumid {
        if !a.trim().is_empty() {
            return LaunchTarget::Open(format!("shell:AppsFolder\\{}", a.trim()));
        }
    }
    if let Some(p) = path {
        if !p.trim().is_empty() {
            return LaunchTarget::Open(p.to_string());
        }
    }
    if let Some(t) = target {
        return LaunchTarget::Open(t.to_string());
    }
    LaunchTarget::AppsFolder
}

/// Parse a .url file body: the URL= line under [InternetShortcut].
pub fn parse_url_file(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("URL=") {
            let url = rest.trim();
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// App Paths registry entry: subkey name is like "telegram.exe",
/// default value is the full exe path (may be quoted / env-expanded
/// by the caller). Display name = stem. Returns None for junk.
pub fn app_paths_entry(subkey: &str, value: &str) -> Option<AppEntry> {
    let path = value.trim().trim_matches('"').trim().to_string();
    if !is_real_path(&path) {
        return None;
    }
    let stem = strip_ext(subkey.trim(), "exe");
    if stem.is_empty() {
        return None;
    }
    // Title-case-ish display only when the stem is all lowercase.
    let name = if stem.chars().any(|c| c.is_ascii_uppercase()) {
        stem.to_string()
    } else {
        let mut c = stem.chars();
        match c.next() {
            Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
            None => return None,
        }
    };
    Some(AppEntry {
        name,
        aumid: None,
        path: Some(path.clone()),
        target: Some(path.clone()),
        parsing: Some(path),
        source: AppSource::AppPaths,
    })
}

/// Build the dedicated AppIndex segment from deduped entries.
pub fn app_index(entries: &[AppEntry]) -> Index {
    let mut idx = Index::new();
    for e in entries {
        idx.add_app(e);
    }
    idx.seal();
    idx
}

// ---- separate apps cache (version + timestamp + entries) -------------

pub const APPS_CACHE_VERSION: u32 = 1;

pub fn serialize_apps_cache(entries: &[AppEntry], timestamp_unix: i64) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"SPOTAPPS");
    buf.extend_from_slice(&APPS_CACHE_VERSION.to_le_bytes());
    buf.extend_from_slice(&timestamp_unix.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    let body_start = buf.len();
    for e in entries {
        write_str(&mut buf, &e.name);
        write_opt(&mut buf, &e.aumid);
        write_opt(&mut buf, &e.path);
        write_opt(&mut buf, &e.target);
        write_opt(&mut buf, &e.parsing);
        write_str(&mut buf, e.source.tag());
    }
    let crc = crc32fast::hash(&buf[body_start..]);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf
}

pub fn deserialize_apps_cache(data: &[u8]) -> Option<(Vec<AppEntry>, i64)> {
    let mut r = crate::Reader { data, pos: 0 };
    if r.bytes(8)? != b"SPOTAPPS" {
        return None;
    }
    if r.u32()? != APPS_CACHE_VERSION {
        return None;
    }
    let timestamp = r.i64()?;
    let n = r.u32()? as usize;
    if n > 100_000 {
        return None;
    }
    if data.len() < 4 {
        return None;
    }
    let (body, crc_bytes) = data[r.pos..].split_at(data.len() - r.pos - 4);
    if crc32fast::hash(body) != u32::from_le_bytes(crc_bytes.try_into().ok()?) {
        return None;
    }
    let mut r = crate::Reader { data: body, pos: 0 };
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let name = read_str(&mut r)?;
        let aumid = read_opt(&mut r)?;
        let path = read_opt(&mut r)?;
        let target = read_opt(&mut r)?;
        let parsing = read_opt(&mut r)?;
        let source = AppSource::from_tag(&read_str(&mut r)?)?;
        out.push(AppEntry { name, aumid, path, target, parsing, source });
    }
    Some((out, timestamp))
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}
fn write_opt(buf: &mut Vec<u8>, o: &Option<String>) {
    match o {
        None => buf.extend_from_slice(&u32::MAX.to_le_bytes()),
        Some(s) => write_str(buf, s),
    }
}
fn read_str(r: &mut crate::Reader) -> Option<String> {
    let len = r.u32()? as usize;
    if len > 8192 {
        return None;
    }
    Some(std::str::from_utf8(r.bytes(len)?).ok()?.to_string())
}
fn read_opt(r: &mut crate::Reader) -> Option<Option<String>> {
    let len = r.u32()?;
    if len == u32::MAX {
        return Some(None);
    }
    let len = len as usize;
    if len > 8192 {
        return None;
    }
    Some(Some(std::str::from_utf8(r.bytes(len)?).ok()?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, source: AppSource) -> AppEntry {
        AppEntry {
            name: name.into(),
            aumid: None,
            path: None,
            target: None,
            parsing: None,
            source,
        }
    }

    #[test]
    fn normalize_strips_noise() {
        assert_eq!(normalize_app_name("Telegram (x64)"), "telegram");
        assert_eq!(normalize_app_name("Google Chrome - Shortcut"), "google chrome");
        assert_eq!(normalize_app_name("Telegram.lnk"), "telegram");
        assert_eq!(normalize_app_name("  Visual   Studio  Code "), "visual studio code");
        assert_eq!(normalize_app_name("Settings"), "settings");
    }

    #[test]
    fn canonical_key_precedence() {
        let mut e = entry("Settings", AppSource::AppsFolder);
        e.aumid = Some("windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel".into());
        e.target = Some(r"C:\Windows\SystemSettings.exe".into());
        assert!(e.canonical_key().starts_with("aumid:windows.immersive"));
        e.aumid = None;
        assert_eq!(e.canonical_key(), r"exe:c:\windows\systemsettings.exe");
        e.target = None;
        assert_eq!(e.canonical_key(), "name:settings:2");
    }

    #[test]
    fn dedupe_winner_appsfolder_absorbs_lnk() {
        let mut lnk = entry("Telegram", AppSource::Shortcut);
        lnk.path = Some(r"C:\Users\R\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Telegram.lnk".into());
        lnk.target = Some(r"C:\Users\R\AppData\Local\Programs\Telegram Desktop\Telegram.exe".into());
        let mut af = entry("Telegram", AppSource::AppsFolder);
        af.aumid = Some("TelegramDesktop.Telegram".into());
        af.parsing = Some(r"shell:AppsFolder\TelegramDesktop.Telegram".into());
        let ap = app_paths_entry("telegram.exe", r"C:\Users\R\AppData\Local\Programs\Telegram Desktop\Telegram.exe").unwrap();
        let out = dedupe_apps(vec![lnk, ap, af]);
        assert_eq!(out.len(), 1, "same app once: {out:?}");
        assert_eq!(out[0].source, AppSource::AppsFolder);
        assert_eq!(out[0].aumid.as_deref(), Some("TelegramDesktop.Telegram"));
        assert!(out[0].target.as_deref().unwrap().ends_with("Telegram.exe"));
    }

    #[test]
    fn dedupe_keeps_distinct_apps() {
        let out = dedupe_apps(vec![
            entry("Calculator", AppSource::AppsFolder),
            entry("Calendar", AppSource::AppsFolder),
            entry("Telegram", AppSource::Shortcut),
        ]);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn launch_targets() {
        // UWP enter via AppsFolder, ctrl-enter pure UWP -> AppsFolder
        assert_eq!(
            launch_target(Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"), None, None, false),
            LaunchTarget::Open(r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into())
        );
        assert_eq!(
            launch_target(Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"), None, None, true),
            LaunchTarget::AppsFolder
        );
        // Win32 with real path: ctrl-enter reveals target
        assert_eq!(
            launch_target(None, Some(r"C:\Start\Telegram.lnk"), Some(r"C:\Apps\Telegram.exe"), true),
            LaunchTarget::Reveal(r"C:\Apps\Telegram.exe".into())
        );
        assert_eq!(
            launch_target(None, Some(r"C:\Start\Telegram.lnk"), Some(r"C:\Apps\Telegram.exe"), false),
            LaunchTarget::Open(r"C:\Start\Telegram.lnk".into())
        );
        // AUMID + real path: enter via aumid, ctrl reveals real path
        assert_eq!(
            launch_target(Some("Chrome"), Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), None, true),
            LaunchTarget::Reveal(r"C:\Program Files\Google\Chrome\Application\chrome.exe".into())
        );
    }

    #[test]
    fn url_and_app_paths_parsing() {
        assert_eq!(
            parse_url_file("[InternetShortcut]\r\nURL=https://example.com/app\r\nIconIndex=0"),
            Some("https://example.com/app".into())
        );
        assert_eq!(parse_url_file("[InternetShortcut]\nIconIndex=0"), None);
        let e = app_paths_entry("chrome.exe", "\"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\"").unwrap();
        assert_eq!(e.name, "Chrome");
        assert_eq!(e.source, AppSource::AppPaths);
        assert!(app_paths_entry("junk.exe", "relative\\path.exe").is_none());
        assert!(app_paths_entry("", r"C:\x.exe").is_none());
    }

    #[test]
    fn app_segment_ranks_first_and_suppresses_raw_exe() {
        use crate::{Index, IndexSnapshot, KIND_FILE};
        use std::sync::Arc;
        let mut settings = entry("Settings", AppSource::AppsFolder);
        settings.aumid = Some("windows.immersivecontrolpanel_x!App".into());
        let mut calc = entry("Calculator", AppSource::AppsFolder);
        calc.aumid = Some("Microsoft.WindowsCalculator_x!App".into());
        let mut telegram = entry("Telegram", AppSource::AppsFolder);
        telegram.aumid = Some("TelegramDesktop.Telegram".into());
        telegram.target = Some(r"C:\Users\R\AppData\Local\Programs\Telegram Desktop\Telegram.exe".into());
        let apps = dedupe_apps(vec![settings, calc, telegram]);
        let app_seg = Arc::new(app_index(&apps));
        let mut files = Index::new();
        files.add(r"C:\Users\R\AppData\Local\Programs\Telegram Desktop", "Telegram.exe", KIND_FILE, 0, 0, b'C');
        files.add(r"C:\Users\R\Documents", "settings-notes.txt", KIND_FILE, 0, 0, b'C');
        files.add(r"C:\Windows\System32", "calc.exe", KIND_FILE, 0, 0, b'C');
        files.add(r"C:\etc\opt", "chrome", crate::KIND_DIR, 0, 0, b'C');
        let snap = IndexSnapshot::from_segments(
            1, vec![app_seg, Arc::new(files)], Arc::new(Vec::new()), false, "walk", 6,
        );
        // Settings app #1, exact name
        let hits = snap.search("settings", 9);
        assert_eq!(snap.resolve_hit(&hits[0]).0, "Settings");
        assert_eq!(snap.resolve_hit(&hits[0]).3, crate::KIND_APP);
        // Telegram once only, app row wins over raw exe
        let hits = snap.search("telegram", 9);
        assert_eq!(hits.len(), 1);
        assert_eq!(snap.resolve_hit(&hits[0]).3, crate::KIND_APP);
        assert!(snap.resolve_hit(&hits[0]).4.unwrap().aumid.is_some());
        // "chrome" word-prefix app beats exact chrome folder/file
        let mut chrome = entry("Google Chrome", AppSource::AppsFolder);
        chrome.aumid = Some("Chrome".into());
        let snap2 = IndexSnapshot::from_segments(
            2,
            vec![Arc::new(app_index(&[chrome])), snap.segments[1].clone()],
            Arc::new(Vec::new()), false, "walk", 4,
        );
        let hits = snap2.search("chrome", 9);
        assert_eq!(snap2.resolve_hit(&hits[0]).0, "Google Chrome");
        // Calculator app beats calc.exe prefix file
        let hits = snap.search("calc", 9);
        assert_eq!(snap.resolve_hit(&hits[0]).0, "Calculator");
    }

    #[test]
    fn apps_cache_roundtrip() {
        let mut e = entry("Settings", AppSource::AppsFolder);
        e.aumid = Some("windows.immersivecontrolpanel_x!App".into());
        e.parsing = Some(r"shell:AppsFolder\windows.immersivecontrolpanel_x!App".into());
        let entries = vec![e, entry("Telegram", AppSource::Shortcut)];
        let bytes = serialize_apps_cache(&entries, 1_798_000_000);
        let (back, ts) = deserialize_apps_cache(&bytes).unwrap();
        assert_eq!(ts, 1_798_000_000);
        assert_eq!(back, entries);
        let mut bad = bytes.clone();
        let n = bad.len();
        bad[n - 6] ^= 0xFF;
        assert!(deserialize_apps_cache(&bad).is_none());
        assert!(deserialize_apps_cache(b"garbage").is_none());
    }
}
