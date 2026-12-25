//! AppIndex enumeration (Gemini fix-3): dedicated STA thread owns all
//! Shell COM — AppsFolder enumeration, .lnk target resolution and
//! IShellItemImageFactory icons. Never MTA, never the UI thread.
//! Publishes the AppIndex segment FIRST (before USN/walk results),
//! caches it separately, refreshes on Start Menu changes / show diff /
//! show-focus. WindowsApps is never scanned directly.

use crate::indexer::Shared;
use spotlight_common::apps::{
    app_index, app_paths_entry, dedupe_apps, deserialize_apps_cache, parse_url_file,
    serialize_apps_cache, AppEntry, AppSource,
};
use spotlight_common::diag;
use spotlight_common::icons::{
    apply_rounded_border, convert_bgra_rows, icon_cache_allowed, BoundedCache, NegativeCache,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{Interface, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, DIBSECTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_FLAGS_AND_ATTRIBUTES, FILE_NOTIFY_CHANGE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, STGM_READ,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, REG_SAM_FLAGS,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::Controls::IImageList;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2,
    IShellItemImageFactory, IShellLinkW, SHCreateItemFromParsingName, SHGetFileInfoW,
    SHGetImageList, SHGetKnownFolderItem, SHFILEINFOW, SHGFI_FLAGS, SHGFI_SYSICONINDEX,
    SHIL_EXTRALARGE, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY, SIIGBF,
    SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, PostMessageW, HICON, ICONINFO, WM_APP,
};

const WM_APP_ICON_READY: u32 = WM_APP + 4;
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn pwstr_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.0.add(len) != 0 && len < 4096 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
}

// ---- icon/thumbnail caches (Gemini fix-5 bounds) ---------------------
// Apps: canonical key, max 256. Thumbnails: path-hash+mtime+px,
// max 128. Static tiles live in the UI (<200KB). Total ~4MB.

pub struct AppIcon {
    pub w: i32,
    pub h: i32,
    pub bgra: Vec<u8>, // premultiplied BGRA, top-down
    pub conv: &'static str, // dibsection | getdibits (fix-7 log)
    pub alpha: bool,
}

static ICON_CACHE: Mutex<Option<BoundedCache<String, Arc<AppIcon>>>> = Mutex::new(None);
static THUMB_CACHE: Mutex<Option<BoundedCache<String, Arc<AppIcon>>>> = Mutex::new(None);
/// Fix-6 A: failed extractions are negative-cached (TTL 300s, cap
/// 1024) so paint never re-extracts a broken icon; cleared on app
/// refresh / WM_DEVICECHANGE.
static NEG_CACHE: Mutex<Option<NegativeCache>> = Mutex::new(None);

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn neg_is_failed(req_key: &str) -> bool {
    let mut guard = NEG_CACHE.lock().unwrap();
    guard
        .get_or_insert_with(NegativeCache::new)
        .is_negative(req_key, now_secs())
}

fn neg_mark_failed(req_key: &str) {
    let mut guard = NEG_CACHE.lock().unwrap();
    guard
        .get_or_insert_with(NegativeCache::new)
        .mark_failed(req_key, now_secs());
}

/// Clear the negative cache (app refresh / devicechange, fix-6 A).
pub fn clear_negative_cache() {
    if let Some(neg) = NEG_CACHE.lock().unwrap().as_mut() {
        neg.clear();
    }
}

/// Total cached icon+thumbnail bytes for [MEM_AUDIT] (fix-6 B).
pub fn icon_cache_bytes() -> usize {
    let mut total = 0usize;
    for cache in [&ICON_CACHE, &THUMB_CACHE] {
        let guard = cache.lock().unwrap();
        if let Some(c) = guard.as_ref() {
            total += c.values().map(|i| i.bgra.len()).sum::<usize>();
        }
    }
    total
}

thread_local! {
    /// Enumerated AppsFolder IShellItems held on the STA thread
    /// (fix-6 A primary source), keyed by lowercased AUMID and
    /// parsing name. Replaced wholesale on each enumeration.
    static HELD_ITEMS: RefCell<HashMap<String, IShellItem>> =
        RefCell::new(HashMap::new());
    /// Reused GetDIBits scratch (fix-6 A): no fresh large alloc per icon.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}
static ICON_REQUESTED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));
/// Current search generation. Fix-6 A: it gates ONLY the row
/// invalidate, never caching an extracted icon.
static ICON_GEN: AtomicU64 = AtomicU64::new(0);

pub fn icon_generation() -> u64 {
    ICON_GEN.load(Ordering::SeqCst)
}

pub fn set_icon_generation(gen: u64) {
    ICON_GEN.store(gen, Ordering::SeqCst);
}

enum AppCmd {
    Refresh,
    Icon {
        key: String,
        /// Fallback candidates in order: held-item key / UWP
        /// shell:AppsFolder\AUMID / Win32 target exe / .lnk both ways.
        candidates: Vec<String>,
        source: String,
        kind: u8,
        size: i32,
        hwnd: usize,
        gen: u64,
        row: usize,
    },
    Thumb { key: String, path: String, size: i32, hwnd: usize, gen: u64, row: usize },
}

static APP_TX: OnceLock<crossbeam_channel::Sender<AppCmd>> = OnceLock::new();

fn cache_get(
    cache: &Mutex<Option<BoundedCache<String, Arc<AppIcon>>>>,
    key: &str,
    max: usize,
) -> Option<Arc<AppIcon>> {
    let mut guard = cache.lock().unwrap();
    let cache = guard.get_or_insert_with(|| BoundedCache::new(max));
    cache.get_promote(&key.to_string()).cloned()
}

fn queue(cmd: AppCmd, req_key: String) {
    if !ICON_REQUESTED.lock().unwrap().insert(req_key.clone()) {
        return;
    }
    // Bounded queue (128): full = drop request, fallback tile stays,
    // paint never blocks. Allow retry on next paint/show.
    let sent = APP_TX
        .get()
        .map(|tx| tx.try_send(cmd).is_ok())
        .unwrap_or(false);
    if !sent {
        ICON_REQUESTED.lock().unwrap().remove(&req_key);
    }
}

/// UI paint path: cached app icon or None (+ async STA request).
/// Never blocks, never COM on the UI thread. Negative-cached
/// failures return the tile without re-queueing (fix-6 A).
#[allow(clippy::too_many_arguments)]
pub fn icon_for(
    key: &str,
    candidates: &[String],
    source: &str,
    kind: u8,
    size_px: i32,
    hwnd: HWND,
    gen: u64,
    row: usize,
) -> Option<Arc<AppIcon>> {
    if let Some(icon) = cache_get(&ICON_CACHE, key, 256) {
        return Some(icon);
    }
    let req_key = format!("app:{key}");
    if neg_is_failed(&req_key) {
        return None;
    }
    queue(
        AppCmd::Icon {
            key: key.to_string(),
            candidates: candidates.to_vec(),
            source: source.to_string(),
            kind,
            size: size_px.max(16),
            hwnd: hwnd.0 as usize,
            gen,
            row,
        },
        req_key,
    );
    None
}

/// UI paint path: cached thumbnail or None (+ async STA request).
/// Key = path-hash + mtime + px (built by caller).
pub fn thumb_for(
    key: &str,
    path: &str,
    size_px: i32,
    hwnd: HWND,
    gen: u64,
    row: usize,
) -> Option<Arc<AppIcon>> {
    if let Some(icon) = cache_get(&THUMB_CACHE, key, 128) {
        return Some(icon);
    }
    let req_key = format!("thumb:{key}");
    if neg_is_failed(&req_key) {
        return None;
    }
    queue(
        AppCmd::Thumb {
            key: key.to_string(),
            path: path.to_string(),
            size: size_px.max(16),
            hwnd: hwnd.0 as usize,
            gen,
            row,
        },
        req_key,
    );
    None
}

pub fn request_refresh() {
    if let Some(tx) = APP_TX.get() {
        let _ = tx.try_send(AppCmd::Refresh);
    }
}

fn cache_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("SpotlightRS")
}

fn start_menu_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(ad) = std::env::var_os("APPDATA") {
        dirs.push(std::path::PathBuf::from(ad).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        dirs.push(std::path::PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    dirs
}

fn desktop_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        dirs.push(std::path::PathBuf::from(home).join("Desktop"));
    }
    if let Some(pd) = std::env::var_os("PUBLIC") {
        dirs.push(std::path::PathBuf::from(pd).join("Desktop"));
    }
    dirs
}

/// Start the STA apps thread. Called before cache/walk build so the
/// AppIndex segment publishes first (<1s target).
pub fn start_apps(shared: Arc<Shared>) {
    let (tx, rx) = crossbeam_channel::bounded::<AppCmd>(128); // bounded icon queue (fix-5)
    let _ = APP_TX.set(tx.clone());
    // Start Menu watchers -> Refresh (Gemini fix-3).
    for dir in start_menu_dirs() {
        let tx = tx.clone();
        std::thread::spawn(move || watch_dir(dir, tx));
    }
    std::thread::spawn(move || sta_thread(shared, rx));
}

fn watch_dir(dir: std::path::PathBuf, tx: crossbeam_channel::Sender<AppCmd>) {
    let w = wide(&dir.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            0x0001, // FILE_LIST_DIRECTORY
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0x0200_0000), // BACKUP_SEMANTICS
            None,
        )
    };
    let Ok(handle) = handle else { return };
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let mut returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                true,
                FILE_NOTIFY_CHANGE(0x0000_0001 | 0x0000_0002),
                Some(&mut returned),
                None,
                None,
            )
        };
        if ok.is_err() {
            break;
        }
        // Any change (incl. overflow returned==0): ask STA to diff.
        let _ = tx.try_send(AppCmd::Refresh);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
}

fn sta_thread(shared: Arc<Shared>, rx: crossbeam_channel::Receiver<AppCmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // 1) Separate apps cache first: instant app results on relaunch.
    let cache_path = cache_dir().join("apps.idx");
    if let Ok(bytes) = std::fs::read(&cache_path) {
        if let Some((entries, ts)) = deserialize_apps_cache(&bytes) {
            if !entries.is_empty() {
                diag::log_line(
                    "APP",
                    &format!("apps cache loaded apps={} timestamp={ts}", entries.len()),
                );
                shared.publish_app_segment(Arc::new(app_index(&entries)), entries.len());
            }
        }
    }
    // 2) Fresh enumeration, publish, save cache.
    let mut last_signature = enumerate_and_publish(&shared, &cache_path, None);
    let mut last_enum = std::time::Instant::now();
    // 3) Commands only (fix-4 idle: NO 30s timer; refresh on Start
    // Menu change / show-throttled diff / manual only).
    loop {
        match rx.recv() {
            Ok(AppCmd::Refresh) => {
                // Show/focus + watcher refresh, throttled: diff only.
                if last_enum.elapsed() < std::time::Duration::from_secs(3) {
                    continue;
                }
                last_enum = std::time::Instant::now();
                clear_negative_cache(); // fix-6 A: refresh retries icons
                last_signature =
                    enumerate_and_publish(&shared, &cache_path, Some(&last_signature));
            }
            Ok(AppCmd::Icon { key, candidates, source, kind, size, hwnd, gen, row }) => {
                handle_app_icon(key, candidates, source, kind, size, hwnd, gen, row);
            }
            Ok(AppCmd::Thumb { key, path, size, hwnd, gen, row }) => {
                handle_image(&THUMB_CACHE, 128, format!("thumb:{key}"), key, &path, size, hwnd, gen, row, true);
            }
            Err(crossbeam_channel::RecvError) => break,
        }
    }
}


/// STA worker (fix-6 A): extract, cache UNCONDITIONALLY (stale
/// generation never discards a good icon), negative-cache total
/// failure, and post the row-invalidate (UI gates it on
/// generation + visibility).
fn log_icon_ok_once(source: &str, key: &str, icon: &AppIcon) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::SeqCst) {
        diag::log_line("ICON_OK", &format!(
            "source={source} key={key} w={} h={} alpha={} path={}", icon.w, icon.h, icon.alpha, icon.conv));
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_app_icon(
    key: String,
    candidates: Vec<String>,
    source: String,
    kind: u8,
    size: i32,
    hwnd: usize,
    gen: u64,
    row: usize,
) {
    let req_key = format!("app:{key}");
    let extracted = extract_app_icon(&key, &candidates, &source, kind, size);
    ICON_REQUESTED.lock().unwrap().remove(&req_key);
    match extracted {
        Some(icon) => {
            log_icon_ok_once(&source, &key, &icon);
            debug_assert!(icon_cache_allowed(gen, icon_generation()));
            let mut guard = ICON_CACHE.lock().unwrap();
            let cache = guard.get_or_insert_with(|| BoundedCache::new(256));
            cache.insert(key, Arc::new(icon));
            post_icon_ready(hwnd, gen, row);
        }
        None => neg_mark_failed(&req_key),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_image(
    cache: &Mutex<Option<BoundedCache<String, Arc<AppIcon>>>>,
    max: usize,
    req_key: String,
    key: String,
    parsing: &str,
    size: i32,
    hwnd: usize,
    gen: u64,
    row: usize,
    thumbnail: bool,
) {
    let extracted = extract_image(parsing, size, thumbnail);
    ICON_REQUESTED.lock().unwrap().remove(&req_key);
    match extracted {
        Ok(icon) => {
            log_icon_ok_once("thumb", &key, &icon);
            debug_assert!(icon_cache_allowed(gen, icon_generation()));
            let mut guard = cache.lock().unwrap();
            let cache = guard.get_or_insert_with(|| BoundedCache::new(max));
            cache.insert(key, Arc::new(icon));
            post_icon_ready(hwnd, gen, row);
        }
        Err((hr, stage)) => {
            diag::log_line(
                "ICON_ERR",
                &format!(
                    "source=thumb kind=thumb key={key} hr=0x{hr:08x} stage={stage} parsing={parsing} fallback=tile"
                ),
            );
            neg_mark_failed(&req_key);
        }
    }
}

fn post_icon_ready(hwnd: usize, gen: u64, row: usize) {
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd as *mut _),
                WM_APP_ICON_READY,
                windows::Win32::Foundation::WPARAM(gen as usize),
                windows::Win32::Foundation::LPARAM(row as isize),
            );
        }
    }
}

/// Enumerate all sources, dedupe, publish AppIndex segment, save apps
/// cache. With `prev_signature`, publishes only when the canonical
/// set changed (periodic/wake diff). Returns the new signature.
fn enumerate_and_publish(
    shared: &Arc<Shared>,
    cache_path: &std::path::Path,
    prev_signature: Option<&str>,
) -> String {
    let t0 = std::time::Instant::now();
    let mut entries: Vec<AppEntry> = Vec::new();
    let apps_folder = enumerate_apps_folder();
    let n_af = apps_folder.len();
    entries.extend(apps_folder);
    let (lnk, url) = scan_shortcuts();
    let (n_lnk, n_url) = (lnk.len(), url.len());
    entries.extend(lnk);
    entries.extend(url);
    let app_paths = scan_app_paths();
    let n_ap = app_paths.len();
    entries.extend(app_paths);
    if std::env::var_os("SPOTLIGHT_DEMO_SEED").is_some() {
        // Wine screenshot proof only (env-gated): seeded app segment.
        for (name, aumid) in [
            ("Settings", "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"),
            ("Calculator", "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            ("Telegram", "TelegramDesktop.Telegram"),
            ("Google Chrome", "Chrome"),
        ] {
            entries.push(AppEntry {
                name: name.into(),
                aumid: Some(aumid.into()),
                path: None,
                target: None,
                parsing: Some(format!("shell:AppsFolder\\{aumid}")),
                source: AppSource::AppsFolder,
            });
        }
        diag::log_line("APP", "demo seed apps added (SPOTLIGHT_DEMO_SEED)");
    }
    let deduped = dedupe_apps(entries);
    let mut keys: Vec<String> = deduped.iter().map(|e| e.canonical_key()).collect();
    keys.sort();
    let signature = {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        keys.hash(&mut h);
        format!("{:x}", h.finish())
    };
    diag::log_line(
        "APP",
        &format!(
            "apps_folder={n_af} lnk={n_lnk} app_paths={n_ap} url={n_url} deduped={} elapsed_ms={}",
            deduped.len(),
            t0.elapsed().as_millis()
        ),
    );
    if prev_signature == Some(signature.as_str()) {
        return signature; // diff: nothing changed, no swap
    }
    if deduped.is_empty() {
        diag::log_line("APP", "no apps found from any source (AppsFolder empty?)");
        return signature;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = cache_path.with_extension("tmp");
    if std::fs::write(&tmp, serialize_apps_cache(&deduped, ts)).is_ok() {
        let _ = std::fs::rename(&tmp, cache_path);
    }
    shared.publish_app_segment(Arc::new(app_index(&deduped)), deduped.len());
    shared.log_timing("T2_first_app_result");
    signature
}

/// Shell AppsFolder enumeration on the STA thread (Gemini fix-3).
fn enumerate_apps_folder() -> Vec<AppEntry> {
    let mut out = Vec::new();
    // Fix-6 A: hold enumerated IShellItems for icon extraction.
    let mut held: HashMap<String, IShellItem> = HashMap::new();
    unsafe {
        let folder: IShellItem = match SHGetKnownFolderItem(
            &FOLDERID_AppsFolder,
            windows::Win32::UI::Shell::KNOWN_FOLDER_FLAG(0),
            HANDLE(std::ptr::null_mut()),
        ) {
            Ok(f) => f,
            Err(e) => {
                diag::log_line("APP", &format!("SHGetKnownFolderItem AppsFolder err={e}"));
                return out;
            }
        };
        let enumerator: IEnumShellItems = match folder.BindToHandler(None, &BHID_EnumItems) {
            Ok(e) => e,
            Err(e) => {
                diag::log_line("APP", &format!("BindToHandler BHID_EnumItems err={e}"));
                return out;
            }
        };
        loop {
            let mut batch: [Option<IShellItem>; 64] = std::array::from_fn(|_| None);
            let mut fetched: u32 = 0;
            let hr = enumerator.Next(&mut batch, Some(&mut fetched));
            if fetched == 0 {
                break;
            }
            for item in batch.iter_mut().take(fetched as usize) {
                let Some(item) = item.take() else { continue };
                let name = match item.GetDisplayName(SIGDN_NORMALDISPLAY) {
                    Ok(p) => {
                        let s = pwstr_to_string(p);
                        CoTaskMemFree(Some(p.0 as *const _));
                        s
                    }
                    Err(_) => continue,
                };
                if name.trim().is_empty() {
                    continue;
                }
                let parsing = match item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) {
                    Ok(p) => {
                        let s = pwstr_to_string(p);
                        CoTaskMemFree(Some(p.0 as *const _));
                        if s.is_empty() { None } else { Some(s) }
                    }
                    Err(_) => None,
                };
                // AUMID via IShellItem2::GetProperty(PKEY_AppUserModel_ID)
                let mut aumid: Option<String> = None;
                if let Ok(item2) = item.cast::<IShellItem2>() {
                    if let Ok(mut pv) = item2.GetProperty(&PKEY_APP_USER_MODEL_ID) {
                        let raw = pv.as_raw();
                        // VT_LPWSTR = 31
                        if raw.Anonymous.Anonymous.vt == 31 {
                            let p = raw.Anonymous.Anonymous.Anonymous.pwszVal;
                            if !p.is_null() {
                                let s = pwstr_to_string(PWSTR(p));
                                if !s.trim().is_empty() {
                                    aumid = Some(s);
                                }
                            }
                        }
                        let _ = PropVariantClear(&mut pv);
                    }
                }
                // Fallback: parsing name shell:AppsFolder\<aumid>
                if aumid.is_none() {
                    if let Some(p) = &parsing {
                        if let Some(rest) = p
                            .strip_prefix("shell:AppsFolder\\")
                            .or_else(|| p.strip_prefix("::{4234d49b-0245-4df3-b780-3893943456e1}\\"))
                        {
                            if !rest.is_empty() && !rest.contains('\\') {
                                aumid = Some(rest.to_string());
                            }
                        }
                    }
                }
                let path = parsing
                    .as_deref()
                    .filter(|p| spotlight_common::apps::is_real_path(p))
                    .map(|p| p.to_string());
                if let Some(a) = &aumid {
                    held.insert(a.to_lowercase(), item.clone());
                }
                if let Some(p) = &parsing {
                    held.insert(p.to_lowercase(), item.clone());
                }
                out.push(AppEntry {
                    name,
                    aumid: aumid.clone(),
                    target: path.clone(),
                    path,
                    parsing: parsing.or_else(|| {
                        aumid.as_ref().map(|a| format!("shell:AppsFolder\\{a}"))
                    }),
                    source: AppSource::AppsFolder,
                });
            }
            if hr.is_err() {
                break;
            }
        }
    }
    HELD_ITEMS.with(|h| *h.borrow_mut() = held);
    out
}

/// Start Menu + Desktop .lnk/.url scan (recursive, small trees).
fn scan_shortcuts() -> (Vec<AppEntry>, Vec<AppEntry>) {
    let mut lnk = Vec::new();
    let mut url = Vec::new();
    let mut stack: Vec<std::path::PathBuf> = Vec::new();
    stack.extend(start_menu_dirs());
    stack.extend(desktop_dirs());
    let mut seen_dirs: HashSet<String> = HashSet::new();
    while let Some(dir) = stack.pop() {
        if !seen_dirs.insert(dir.to_string_lossy().to_lowercase()) {
            continue;
        }
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for e in read.flatten() {
            let path = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            let path_str = path.to_string_lossy().to_string();
            if lower.ends_with(".lnk") {
                let display = spotlight_common::strip_ext(&name, "lnk").to_string();
                let target = resolve_lnk_target(&path_str);
                lnk.push(AppEntry {
                    name: display,
                    aumid: None,
                    path: Some(path_str.clone()),
                    target,
                    parsing: Some(path_str),
                    source: AppSource::Shortcut,
                });
            } else if lower.ends_with(".url") {
                let display = spotlight_common::strip_ext(&name, "url").to_string();
                let target_url = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|c| parse_url_file(&c));
                url.push(AppEntry {
                    name: display,
                    aumid: None,
                    // Launch the .url file itself (shell opens browser);
                    // target keeps the URL for diagnostics.
                    path: Some(path_str.clone()),
                    target: target_url,
                    parsing: Some(path_str),
                    source: AppSource::Web,
                });
            }
        }
    }
    (lnk, url)
}

/// Resolve .lnk target exe via IShellLinkW + IPersistFile (STA thread).
fn resolve_lnk_target(lnk_path: &str) -> Option<String> {
    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&CLSID_SHELL_LINK, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        let w = wide(lnk_path);
        persist.Load(PCWSTR(w.as_ptr()), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if len == 0 {
            return None;
        }
        let target = String::from_utf16_lossy(&buf[..len]);
        if spotlight_common::apps::is_real_path(&target) {
            Some(target)
        } else {
            None
        }
    }
}

/// App Paths registry (HKLM + HKCU), secondary resolver.
fn scan_app_paths() -> Vec<AppEntry> {
    let mut out = Vec::new();
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let sub = wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths");
        let mut key = HKEY(std::ptr::null_mut());
        let r = unsafe {
            RegOpenKeyExW(root, PCWSTR(sub.as_ptr()), 0, REG_SAM_FLAGS(0x0001), &mut key)
        };
        if r.0 != 0 {
            continue;
        }
        let mut index = 0u32;
        loop {
            let mut name_buf = [0u16; 512];
            let mut name_len = name_buf.len() as u32;
            let r = unsafe {
                RegEnumKeyExW(
                    key,
                    index,
                    PWSTR(name_buf.as_mut_ptr()),
                    &mut name_len,
                    None,
                    PWSTR(std::ptr::null_mut()),
                    None,
                    None,
                )
            };
            if r.0 != 0 {
                break;
            }
            index += 1;
            let subkey = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            // default value of the subkey
            let sub_w = wide(&subkey);
            let mut sub_handle = HKEY(std::ptr::null_mut());
            let r = unsafe {
                RegOpenKeyExW(key, PCWSTR(sub_w.as_ptr()), 0, REG_SAM_FLAGS(0x0001), &mut sub_handle)
            };
            if r.0 != 0 {
                continue;
            }
            let mut data = [0u8; 2048];
            let mut data_len = data.len() as u32;
            let r = unsafe {
                RegQueryValueExW(
                    sub_handle,
                    PCWSTR::null(),
                    None,
                    None,
                    Some(data.as_mut_ptr()),
                    Some(&mut data_len),
                )
            };
            unsafe {
                let _ = RegCloseKey(sub_handle);
            }
            if r.0 != 0 || data_len < 2 {
                continue;
            }
            let units: Vec<u16> = data[..data_len as usize]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            let raw = String::from_utf16_lossy(&units);
            let expanded = expand_env(&raw);
            if let Some(entry) = app_paths_entry(&subkey, &expanded) {
                out.push(entry);
            }
        }
        unsafe {
            let _ = RegCloseKey(key);
        }
    }
    out
}

fn expand_env(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let var = &after[..end];
                match std::env::var(var) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => {
                        out.push('%');
                        out.push_str(var);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

// ---- RAII GDI handles (fix-6 A: every branch releases) ---------------

struct OwnedBitmap(HBITMAP);
impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}
struct OwnedDc(HDC);
impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}
struct OwnedIcon(HICON);
impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

type IconResult = Result<AppIcon, (i32, &'static str)>;

fn hr_of(e: &windows::core::Error) -> i32 {
    e.code().0
}

/// App icon fallback chain (fix-6 A): held enumerated item ->
/// IShellItemImageFactory per candidate (UWP shell:AppsFolder\AUMID,
/// Win32 target exe, .lnk both ways) -> SHGetFileInfoW SYSICONINDEX
/// + SHGetImageList SHIL_EXTRALARGE IImageList::GetIcon -> None
/// (tile). Every failure logs [ICON_ERR] with hr/stage/fallback.
fn extract_app_icon(
    key: &str,
    candidates: &[String],
    source: &str,
    kind: u8,
    size_px: i32,
) -> Option<AppIcon> {
    let log_err = |hr: i32, stage: &str, parsing: &str, fallback: &str| {
        diag::log_line(
            "ICON_ERR",
            &format!(
                "source={source} kind={kind} key={key} hr=0x{hr:08x} stage={stage} parsing={parsing} fallback={fallback}"
            ),
        );
    };
    // 1) Held enumerated AppsFolder item (primary for UWP).
    let held = HELD_ITEMS.with(|h| {
        let map = h.borrow();
        let bare = key
            .strip_prefix("aumid:")
            .or_else(|| key.strip_prefix("exe:"))
            .unwrap_or(key)
            .to_lowercase();
        map.get(&bare)
            .cloned()
            .or_else(|| {
                candidates
                    .iter()
                    .find_map(|c| map.get(&c.to_lowercase()).cloned())
            })
    });
    if let Some(item) = held {
        match extract_from_item(&item, size_px, false) {
            Ok(icon) => return Some(icon),
            Err((hr, stage)) => log_err(hr, stage, "held-item", "parsing-name"),
        }
    }
    // 2) Factory per candidate.
    for cand in candidates {
        match extract_image(cand, size_px, false) {
            Ok(icon) => return Some(icon),
            Err((hr, stage)) => log_err(hr, stage, cand, "next-candidate"),
        }
    }
    // 3) System image list (48px extra-large) for real paths.
    for cand in candidates {
        if !spotlight_common::apps::is_real_path(cand) {
            continue;
        }
        match extract_sys_icon(cand) {
            Ok(icon) => return Some(icon),
            Err((hr, stage)) => log_err(hr, stage, cand, "tile"),
        }
    }
    None
}

/// SHGetFileInfoW SYSICONINDEX + SHGetImageList(SHIL_EXTRALARGE)
/// IImageList::GetIcon -> premultiplied BGRA (fix-6 A fallback).
fn extract_sys_icon(path: &str) -> IconResult {
    unsafe {
        let w = wide(path);
        let mut sfi = SHFILEINFOW::default();
        let ret = SHGetFileInfoW(
            PCWSTR(w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_FLAGS(SHGFI_SYSICONINDEX.0),
        );
        if ret == 0 || sfi.iIcon < 0 {
            return Err((0x8000_4005u32 as i32, "sysiconindex"));
        }
        let list: IImageList =
            SHGetImageList(SHIL_EXTRALARGE as i32).map_err(|e| (hr_of(&e), "shgetimagelist"))?;
        // ILD_TRANSPARENT = 1
        let hicon = list.GetIcon(sfi.iIcon, 1).map_err(|e| (hr_of(&e), "imagelist-geticon"))?;
        let _owned = OwnedIcon(hicon);
        let mut info = ICONINFO::default();
        GetIconInfo(hicon, &mut info).map_err(|e| (hr_of(&e), "geticoninfo"))?;
        let _mask = OwnedBitmap(info.hbmMask);
        if info.hbmColor.is_invalid() {
            return Err((0x8000_4005u32 as i32, "icon-no-color"));
        }
        let color = OwnedBitmap(info.hbmColor);
        bitmap_to_icon(color.0, false, 48)
    }
}

/// IShellItemImageFactory image (STA thread): apps ICONONLY, media
/// THUMBNAILONLY, both RESIZETOFIT, no BIGGERSIZEOK (Gemini fix-5).
fn extract_image(parsing: &str, size_px: i32, thumbnail: bool) -> IconResult {
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None)
            .map_err(|e| (hr_of(&e), "create-item"))?;
        extract_from_item(&item, size_px, thumbnail)
    }
}

fn extract_from_item(item: &IShellItem, size_px: i32, thumbnail: bool) -> IconResult {
    unsafe {
        let factory: IShellItemImageFactory =
            item.cast().map_err(|e| (hr_of(&e), "cast-factory"))?;
        let size = SIZE { cx: size_px, cy: size_px };
        let kind = if thumbnail { SIIGBF_THUMBNAILONLY } else { SIIGBF_ICONONLY };
        let flags = SIIGBF(SIIGBF_RESIZETOFIT.0 | kind.0);
        let hbitmap = factory.GetImage(size, flags).map_err(|e| (hr_of(&e), "getimage"))?;
        if hbitmap.is_invalid() {
            return Err((0x8000_4005u32 as i32, "getimage-null"));
        }
        let owned = OwnedBitmap(hbitmap);
        bitmap_to_icon(owned.0, thumbnail, size_px)
    }
}

/// HBITMAP -> premultiplied BGRA (fix-7). GetImage returns a DIB
/// section; the old GetDIBits probe (0 dims, null bits) failed on it
/// 100/100. Primary: GetObjectW DIBSECTION, read bmBits directly with
/// stride + orientation. Fallback: BITMAP dims + GetDIBits with preset
/// w/h top-down. Same helper: app icons, thumbnails, syslist HICON.
fn log_convert_ok(w: i32, h: i32, bgra: &[u8], path: &str) {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if N.fetch_add(1, Ordering::SeqCst) < 3 {
        let alphas: Vec<u8> = bgra.iter().skip(3).step_by(4).copied().collect();
        diag::log_line("ICON_CONVERT_OK", &format!(
            "path={path} w={w} h={h} alpha_min={} alpha_max={} alpha_zero={} alpha_nonopaque={}",
            alphas.iter().min().copied().unwrap_or(0),
            alphas.iter().max().copied().unwrap_or(0),
            alphas.iter().filter(|&&a| a == 0).count(),
            alphas.iter().filter(|&&a| a > 0 && a < 255).count()));
    }
}

fn bitmap_to_icon(hbitmap: HBITMAP, thumbnail: bool, size_px: i32) -> IconResult {
    unsafe {
        // 1) DIBSECTION direct bits.
        let mut ds = DIBSECTION::default();
        let got = GetObjectW(
            HGDIOBJ(hbitmap.0),
            std::mem::size_of::<DIBSECTION>() as i32,
            Some(&mut ds as *mut _ as *mut _),
        );
        if got == std::mem::size_of::<DIBSECTION>() as i32 {
            let bm = ds.dsBm;
            let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
            if w > 0 && h > 0 && w <= 1024 && h <= 1024 && bm.bmBitsPixel == 32 && !bm.bmBits.is_null() && bm.bmWidthBytes >= w * 4 {
                let stride = if bm.bmWidthBytes > 0 { bm.bmWidthBytes as usize } else { w as usize * 4 };
                // dsBmih.biHeight < 0 => top-down DIB.
                let top_down = ds.dsBmih.biHeight < 0;
                let len = stride * (h as usize - 1) + w as usize * 4;
                let src = std::slice::from_raw_parts(bm.bmBits as *const u8, len);
                let alpha = src.iter().skip(3).step_by(4).any(|&a| a != 0);
                if let Some(mut bgra) = convert_bgra_rows(src, stride, w as usize, h as usize, top_down) {
                    if thumbnail { apply_rounded_border(&mut bgra, w, h, size_px); }
                    log_convert_ok(w, h, &bgra, "dibsection");
                    return Ok(AppIcon { w, h, bgra, conv: "dibsection", alpha });
                }
                // Blank DIB bits (Wine / some shell paths): fall
                // through to GetDIBits fallback below.
            }
        }
        // 2) Fallback: BITMAP dims, then GetDIBits preset top-down.
        let mut bm = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(hbitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        );
        let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
        if got == 0 || w <= 0 || h <= 0 || w > 1024 || h > 1024 {
            return Err((0x8000_4005u32 as i32, "getobject"));
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = OwnedDc(CreateCompatibleDC(None));
        let bytes = (w * h * 4) as usize;
        let raw = SCRATCH.with(|scratch| {
            let mut buf = scratch.borrow_mut();
            buf.clear();
            buf.resize(bytes, 0);
            let lines = GetDIBits(dc.0, hbitmap, 0, h as u32,
                Some(buf.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
            if lines != h as i32 { None } else { Some(buf.clone()) }
        });
        let Some(raw) = raw else {
            return Err((0x8000_4005u32 as i32, "getdibits"));
        };
        let alpha = raw.iter().skip(3).step_by(4).any(|&a| a != 0);
        let Some(mut bgra) = convert_bgra_rows(&raw, w as usize * 4, w as usize, h as usize, true) else {
            return Err((0x8000_4005u32 as i32, "blank-bitmap"));
        };
        if thumbnail { apply_rounded_border(&mut bgra, w, h, size_px); }
        log_convert_ok(w, h, &bgra, "getdibits");
        Ok(AppIcon { w, h, bgra, conv: "getdibits", alpha })
    }
}
