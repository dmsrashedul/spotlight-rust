//! Native Win32 Spotlight UI (Gemini section E): borderless topmost popup,
//! DWM rounded corners + Win11 acrylic backdrop, Alt+Space hotkey,
//! Per-Monitor V2 DPI, tray icon, single instance, hybrid result icons
//! (Gemini fix-5: real app icons, media thumbnails, custom tiles),
//! search worker thread with per-keystroke cancellation (Gemini G).

use crate::indexer::{self, Shared, WM_APP_SEARCH_DONE, WM_APP_SHOW, WM_APP_STATUS};
use spotlight_common::apps::{launch_target, LaunchTarget};
use spotlight_common::icons::{
    category_for, extension_of, icon_invalidate_allowed, is_thumbnail_ext, render_tile,
    tile_master_px, IconCategory,
};
use spotlight_common::diag;
use spotlight_common::{
    blink_interval_ms, caret_geometry, caret_height_logical, parse_launch_mode, parse_path_query,
    AppMeta, InputState, LaunchMode, VisibilityGate, KIND_APP, KIND_DIR, KIND_FILE,
    KIND_SHORTCUT, KIND_WEB,
};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, COLORREF, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    AlphaBlend, BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection,
    CreateFontW, CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint,
    FillRect, GetTextExtentPoint32W, GetTextMetricsW, IntersectClipRect, RestoreDC, RoundRect,
    SaveDC, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS, HBRUSH, HDC, HFONT,
    GetMonitorInfoW, InvalidateRect, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, REG_SAM_FLAGS, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_RETURN, VK_SPACE, VK_UP,
};
use windows::Win32::UI::Shell::{
    ShellExecuteExW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCaretBlinkTime, GetClientRect, GetCursorPos,
    GetMessageW, KillTimer, LoadCursorW, LoadIconW, LoadImageW, SetCursor, IMAGE_ICON,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, SetWindowPos,
    ShowWindow, TrackPopupMenu, TranslateMessage, HCURSOR, HICON, IDC_ARROW, IDC_IBEAM,
    IDI_APPLICATION, MENU_ITEM_FLAGS, MSG, SET_WINDOW_POS_FLAGS, SW_HIDE, SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_APP, WM_CHAR, WM_COMMAND, WM_DESTROY,
    WM_DEVICECHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_HOTKEY, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS,
    WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const WM_APP_TRAY: u32 = WM_APP + 10;
const HOTKEY_ID: i32 = 1;
const TIMER_SMOKE: usize = 99;
const TIMER_RERUN: usize = 98; // 16ms snapshot re-run debounce (fix-2 §2)
const TIMER_CARET: usize = 97; // caret blink (ChatGPT input stage 1)
const MAX_ROWS: usize = 9;

#[derive(Clone)]
struct Row {
    name: String,
    path: String,
    dir: String,
    kind: u8,
    app: Option<AppMeta>,
    mtime: i64,
}

struct UiState {
    query: String,
    rows: Vec<Row>,
    sel: usize,
    gate: VisibilityGate,
    shown_tick: u64,
    hotkey_label: String,
    search_ms: Option<f64>,
    /// Static tile cache (category, master px) -> premultiplied BGRA,
    /// byte-capped <200KB with oldest-first eviction (fix-5).
    tile_cache: Vec<(IconCategory, i32, Arc<Vec<u8>>)>, 
    search_gen: u64,
    font_big: HFONT,
    font_row: HFONT,
    font_small: HFONT,
    dpi: u32,
    published_generation: u64,
    /// Explicit input state {focused, window_active, caret_visible}.
    input: InputState,
    /// Last painted caret rect (physical px) for blink invalidation.
    caret_rect: RECT,
}

thread_local! {
    static UI: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
static QUERY_TX: OnceLock<crossbeam_channel::Sender<(u64, String)>> = OnceLock::new();
static GEN: AtomicU64 = AtomicU64::new(0);
/// Explorer-restart broadcast (TaskbarCreated): re-add tray icon only,
/// never show the window (Gemini fix-8).
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static RESULTS: Mutex<Option<(u64, Vec<Row>, f64)>> = Mutex::new(None);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Embedded app icon, resource ID 1 (Gemini fix §5: assets/app.ico via
/// windres). Falls back to the stock icon only if the resource is absent.
fn app_icon(size: i32) -> HICON {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(PCWSTR::null())
            .map(|h| HINSTANCE(h.0))
            .unwrap_or_default();
        // MAKEINTRESOURCE(1)
        let name = PCWSTR(1usize as *const u16);
        match LoadImageW(
            hinstance,
            name,
            IMAGE_ICON,
            size,
            size,
            windows::Win32::UI::WindowsAndMessaging::IMAGE_FLAGS(0),
        ) {
            Ok(handle) if !handle.0.is_null() => HICON(handle.0),
            _ => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

/// Pre-rendered antialiased search magnifier (Gemini fix-2 §1): 22x22
/// logical to match the 26px font, stroke 2.0 logical #5F6672 round
/// caps, circle diameter 13, handle ~6px at 45°. Masters 22/28/32/44/64
/// (100/125/150/200/300%); smallest master >= target px, fallback 64.
fn magnifier_source(target_px: i32, accent: bool) -> (i32, &'static [u8]) {
    // Muted #5F6672 inactive, accent #3478F6 active (ChatGPT input §).
    match (target_px, accent) {
        (i32::MIN..=22, false) => (22, include_bytes!("../assets/magnifier_22.rgba")),
        (23..=28, false) => (28, include_bytes!("../assets/magnifier_28.rgba")),
        (29..=32, false) => (32, include_bytes!("../assets/magnifier_32.rgba")),
        (33..=44, false) => (44, include_bytes!("../assets/magnifier_44.rgba")),
        (_, false) => (64, include_bytes!("../assets/magnifier_64.rgba")),
        (i32::MIN..=22, true) => (22, include_bytes!("../assets/magnifier_accent_22.rgba")),
        (23..=28, true) => (28, include_bytes!("../assets/magnifier_accent_28.rgba")),
        (29..=32, true) => (32, include_bytes!("../assets/magnifier_accent_32.rgba")),
        (33..=44, true) => (44, include_bytes!("../assets/magnifier_accent_44.rgba")),
        (_, true) => (64, include_bytes!("../assets/magnifier_accent_64.rgba")),
    }
}

fn draw_magnifier(hdc: HDC, x: i32, y: i32, size: i32, accent: bool) {
    let (src_size, pixels) = magnifier_source(size, accent);
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: src_size,
                biHeight: -src_size, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(dib);
            return;
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
        let src_dc = CreateCompatibleDC(hdc);
        let old = SelectObject(src_dc, dib);
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = AlphaBlend(hdc, x, y, size, size, src_dc, 0, 0, src_size, src_size, blend);
        SelectObject(src_dc, old);
        let _ = DeleteDC(src_dc);
        let _ = DeleteObject(dib);
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

pub fn run() {
    // Gemini fix-8: logon autostart launches with --hidden and must
    // stay in the tray; manual launch / --show shows the search box.
    // Smoke/screenshot env still shows so verification keeps working.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = parse_launch_mode(args.iter().map(|a| a.as_str()));
    let smoke = std::env::var_os("SPOTLIGHT_SMOKE").is_some()
        || std::env::var_os("SPOTLIGHT_QUERY").is_some();
    let start_visible = mode.start_visible() || smoke;
    diag::log_line(
        "START",
        &format!(
            "mode={} start_visible={} smoke={} version={}",
            mode.tag(),
            start_visible,
            smoke,
            env!("CARGO_PKG_VERSION")
        ),
    );
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let taskbar_created = wide("TaskbarCreated");
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(PCWSTR(taskbar_created.as_ptr())),
            Ordering::SeqCst,
        );
    }
    // Single instance (Gemini E): mutex + named event to focus existing.
    let mutex_name = wide(r"Local\SpotlightRS-UI");
    let event_name = wide(r"Local\SpotlightRS-Show");
    unsafe {
        let _mutex = CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr()));
        if GetLastError().0 == 183 {
            // ERROR_ALREADY_EXISTS: a manual/--show second launch tells
            // the first instance to show; a --hidden (autostart) second
            // launch must never pop the window up (Gemini fix-8).
            if mode.second_instance_shows() || smoke {
                diag::log_line("START", "second-instance action=signal-show");
                if let Ok(ev) = CreateEventW(None, false, false, PCWSTR(event_name.as_ptr())) {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
            } else {
                diag::log_line("START", "second-instance mode=hidden-tray action=stay-hidden");
            }
            return;
        }
    }

    let shared = Shared::new();
    let _ = SHARED.set(shared.clone());

    // Search worker (Gemini G): cancellation per keystroke via generation.
    let (tx, rx) = crossbeam_channel::unbounded::<(u64, String)>();
    let _ = QUERY_TX.set(tx);
    {
        let shared = shared.clone();
        // Fix-6 B: persistent search worker, 512KB stack.
        let _ = std::thread::Builder::new()
            .name("spotlight-search-worker".into())
            .stack_size(512 * 1024)
            .spawn(move || {
            while let Ok((mut gen, mut query)) = rx.recv() {
                // drain to newest query only
                while let Ok((g, q)) = rx.try_recv() {
                    gen = g;
                    query = q;
                }
                let t0 = std::time::Instant::now();
                let rows = {
                    // Clone Arc under microsecond lock, scan lock-free
                    // across sealed segments, merging top-K (ChatGPT §6).
                    let snap = shared.snapshot();
                    shared.mark_consumed(snap.generation);
                    let mut rows: Vec<Row> = snap
                        .search(&query, MAX_ROWS)
                        .iter()
                        .map(|h| {
                            let (name, path, dir, kind, app, mtime) = snap.resolve_hit(h);
                            Row { name, path, dir, kind, app, mtime }
                        })
                        .collect();
                    // Fix-6 C direct disk hit: an existing full
                    // drive/UNC path is rank #1 even when unindexed
                    // or excluded; dedupe the index copy of it.
                    if let Some(direct) = direct_disk_hit(&query) {
                        rows.retain(|r| !r.path.eq_ignore_ascii_case(&direct.path));
                        rows.insert(0, direct);
                        rows.truncate(MAX_ROWS);
                    }
                    rows
                };
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                *RESULTS.lock().unwrap() = Some((gen, rows, ms));
                let hwnd = shared.hwnd.load(Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            HWND(hwnd as *mut _),
                            WM_APP_SEARCH_DONE,
                            WPARAM(gen as usize),
                            LPARAM(0),
                        );
                    }
                }
            }
            });
    }

    let hwnd = create_window();
    shared.hwnd.store(hwnd.0 as usize, Ordering::SeqCst);

    // named-event listener -> show window
    {
        let shared = shared.clone();
        std::thread::spawn(move || unsafe {
            if let Ok(ev) = CreateEventW(None, false, false, PCWSTR(event_name.as_ptr())) {
                loop {
                    WaitForSingleObject(ev, u32::MAX);
                    let hwnd = shared.hwnd.load(Ordering::SeqCst);
                    if hwnd != 0 {
                        let _ = PostMessageW(
                            HWND(hwnd as *mut _),
                            WM_APP_SHOW,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
        });
    }

    indexer::start(shared.clone());
    add_tray(hwnd);
    if start_visible {
        let reason = if smoke && !mode.start_visible() {
            "smoke"
        } else if mode == LaunchMode::ForceShow {
            "force-show"
        } else {
            "manual"
        };
        show_window(hwnd, reason);
    } else {
        // Autostart: SW_HIDE once, tray + hotkey only until summoned.
        hide_window(hwnd, "autostart-hidden");
    }

    // optional initial query (screenshot/smoke verification)
    if let Ok(q) = std::env::var("SPOTLIGHT_QUERY") {
        UI.with(|ui| {
            if let Some(state) = ui.borrow_mut().as_mut() {
                state.query = q;
            }
        });
        request_search();
    }
    if std::env::var_os("SPOTLIGHT_SMOKE").is_some() {
        unsafe {
            SetTimer(hwnd, TIMER_SMOKE, 4000, None);
        }
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn make_font(px: i32, weight: i32) -> HFONT {
    let face = wide("Segoe UI Variable Text"); // falls back to Segoe UI
    unsafe {
        CreateFontW(
            -px, 0, 0, 0, weight, 0, 0, 0,
            1, // DEFAULT_CHARSET
            0, 0, 5, // CLEARTYPE_QUALITY
            0,
            PCWSTR(face.as_ptr()),
        )
    }
}

fn scale(dpi: u32, v: i32) -> i32 {
    (v as f64 * dpi as f64 / 96.0).round() as i32
}

fn create_window() -> HWND {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(PCWSTR::null())
            .map(|h| HINSTANCE(h.0))
            .unwrap_or_default();
        let class_name = wide("SpotlightRSWindow");
        let cursor: HCURSOR = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES(0x0002_0000), // CS_DROPSHADOW
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: app_icon(32),
            hCursor: cursor,
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            hIconSm: app_icon(16),
        };
        RegisterClassExW(&wc);
        let title = wide("Spotlight");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WINDOW_STYLE(WS_POPUP.0),
            0,
            0,
            680,
            94,
            None,
            None,
            hinstance,
            None,
        )
        .unwrap_or_default();

        // DWM rounded corners + Win11 acrylic/transient backdrop (Gemini E).
        // Failures are fine (older Windows / Wine): opaque light paint below.
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        let backdrop = DWMSBT_TRANSIENTWINDOW;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const _ as *const _,
            std::mem::size_of_val(&backdrop) as u32,
        );

        let dpi = GetDpiForWindow(hwnd).max(96);
        UI.with(|ui| {
            *ui.borrow_mut() = Some(UiState {
                query: String::new(),
                rows: Vec::new(),
                sel: 0,
                gate: VisibilityGate::new(false),
                shown_tick: 0,
                hotkey_label: "Alt+Space".to_string(),
                search_ms: None,
                tile_cache: Vec::new(),
                search_gen: 0,
                font_big: make_font(scale(dpi, 26), 400),
                font_row: make_font(scale(dpi, 16), 600),
                font_small: make_font(scale(dpi, 12), 400),
                dpi,
                published_generation: 0,
                input: InputState::default(),
                caret_rect: RECT::default(),
            });
        });

        // Alt+Space, fallback Ctrl+Alt+Space on conflict (Gemini E/H).
        let alt_space = HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_NOREPEAT.0);
        if RegisterHotKey(hwnd, HOTKEY_ID, alt_space, VK_SPACE.0 as u32).is_err() {
            let fallback = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
            if RegisterHotKey(hwnd, HOTKEY_ID, fallback, VK_SPACE.0 as u32).is_ok() {
                UI.with(|ui| {
                    if let Some(s) = ui.borrow_mut().as_mut() {
                        s.hotkey_label = "Ctrl+Alt+Space".to_string();
                    }
                });
            } else {
                UI.with(|ui| {
                    if let Some(s) = ui.borrow_mut().as_mut() {
                        s.hotkey_label = "tray icon".to_string();
                    }
                });
            }
        }
        hwnd
    }
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: windows::Win32::UI::Shell::NOTIFY_ICON_DATA_FLAGS(
                NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0,
            ),
            uCallbackMessage: WM_APP_TRAY,
            hIcon: app_icon(32),
            ..Default::default()
        };
        let tip = wide(concat!("SpotlightRS ", env!("CARGO_PKG_VERSION"), " — Alt+Space"));
        for (i, c) in tip.iter().take(127).enumerate() {
            data.szTip[i] = *c;
        }
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
    }
}

fn remove_tray(hwnd: HWND) {
    unsafe {
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

fn window_height(state: &UiState) -> i32 {
    let dpi = state.dpi;
    let header = scale(dpi, 64);
    let footer = scale(dpi, 30);
    let body = if !state.rows.is_empty() {
        scale(dpi, 54) * state.rows.len() as i32 + scale(dpi, 8)
    } else if state.query.trim().is_empty() {
        scale(dpi, 44)
    } else {
        scale(dpi, 44)
    };
    header + body + footer
}

fn layout(hwnd: HWND, center: bool) {
    UI.with(|ui| {
        let borrowed = ui.borrow();
        let Some(state) = borrowed.as_ref() else { return };
        let dpi = state.dpi;
        let w = scale(dpi, 680);
        let h = window_height(state);
        unsafe {
            if center {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let (mut mx, mut my, mut mw, mut mh) = (0, 0, 1920, 1080);
                if GetMonitorInfoW(monitor, &mut info).0 != 0 {
                    mx = info.rcWork.left;
                    my = info.rcWork.top;
                    mw = info.rcWork.right - info.rcWork.left;
                    mh = info.rcWork.bottom - info.rcWork.top;
                }
                let x = mx + (mw - w) / 2;
                let y = my + (mh as f64 * 0.18) as i32;
                let _ = SetWindowPos(
                    hwnd,
                    HWND(std::ptr::null_mut()),
                    x,
                    y,
                    w,
                    h,
                    SET_WINDOW_POS_FLAGS(0x0004 | 0x0010), // NOZORDER | NOACTIVATE
                );
            } else {
                let mut rect = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect);
                let _ = SetWindowPos(
                    hwnd,
                    HWND(std::ptr::null_mut()),
                    rect.left,
                    rect.top,
                    w,
                    h,
                    SET_WINDOW_POS_FLAGS(0x0004 | 0x0010),
                );
            }
        }
    });
}

/// (Re)start caret blink from a solid-visible phase. Interval from
/// GetCaretBlinkTime; disabled blink = always visible, no timer.
fn reset_caret_blink(hwnd: HWND) {
    unsafe {
        let _ = KillTimer(hwnd, TIMER_CARET);
        if let Some(ms) = blink_interval_ms(GetCaretBlinkTime()) {
            SetTimer(hwnd, TIMER_CARET, ms, None);
        }
    }
}

/// Single visibility gate (Gemini fix-8): every show/hide path goes
/// through here with a reason, logged as [SHOW]/[HIDE] reason=...
/// Index publish / resume / display changes never call this.
fn set_visible(hwnd: HWND, visible: bool, reason: &str) {
    if visible {
        diag::log_line("SHOW", &format!("reason={reason}"));
        if let Some(shared) = SHARED.get() {
            shared.window_visible.store(true, std::sync::atomic::Ordering::SeqCst);
            let shared = shared.clone();
            std::thread::spawn(move || indexer::flush_pending_deltas(&shared, true));
        }
        UI.with(|ui| {
            if let Some(s) = ui.borrow_mut().as_mut() {
                s.gate.set(true);
                s.shown_tick = tick_ms();
                s.query.clear();
                s.rows.clear();
                s.sel = 0;
                s.search_ms = None;
                s.input.on_activate(true);
                s.input.on_set_focus();
            }
        });
        layout(hwnd, true);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);
            let _ = InvalidateRect(hwnd, None, true);
        }
        reset_caret_blink(hwnd);
        // Show/focus apps diff refresh (Gemini fix-3, throttled in STA).
        crate::apps_win::request_refresh();
    } else {
        let was_visible = UI.with(|ui| {
            ui.borrow_mut()
                .as_mut()
                .map(|s| {
                    let was = s.gate.visible;
                    s.gate.set(false);
                    s.input.on_activate(false);
                    was
                })
                .unwrap_or(false)
        });
        // Log real transitions plus the initial autostart hide;
        // redundant hides (focus loss after Esc) stay silent.
        if was_visible || reason == "autostart-hidden" {
            diag::log_line("HIDE", &format!("reason={reason}"));
        }
        if let Some(shared) = SHARED.get() {
            shared.window_visible.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        unsafe {
            let _ = KillTimer(hwnd, TIMER_CARET);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn show_window(hwnd: HWND, reason: &str) {
    set_visible(hwnd, true, reason);
}

fn hide_window(hwnd: HWND, reason: &str) {
    set_visible(hwnd, false, reason);
}

/// Typing/backspace/paste: caret solid + blink phase reset.
fn note_typing(hwnd: HWND) {
    UI.with(|ui| {
        if let Some(s) = ui.borrow_mut().as_mut() {
            s.input.on_typing();
        }
    });
    reset_caret_blink(hwnd);
}

fn toggle_window(hwnd: HWND, reason: &str) {
    let visible = UI.with(|ui| ui.borrow().as_ref().map(|s| s.gate.visible).unwrap_or(false));
    set_visible(hwnd, !visible, reason);
}

fn tick_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn request_search() {
    let query = UI.with(|ui| {
        ui.borrow()
            .as_ref()
            .map(|s| s.query.clone())
            .unwrap_or_default()
    });
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    crate::apps_win::set_icon_generation(gen);
    if query.trim().is_empty() {
        UI.with(|ui| {
            if let Some(s) = ui.borrow_mut().as_mut() {
                s.rows.clear();
                s.sel = 0;
                s.search_ms = None;
            }
        });
        return;
    }
    if let Some(tx) = QUERY_TX.get() {
        let _ = tx.send((gen, query));
    }
}

/// Fix-6 C: GetFileAttributesW on a full drive/UNC path query.
/// Existing file/folder becomes the rank-#1 row (Enter opens,
/// Ctrl+Enter reveals via the normal row path); trailing-separator
/// folder queries still get children from the index below it.
fn direct_disk_hit(query: &str) -> Option<Row> {
    let pq = parse_path_query(query)?;
    if !pq.is_absolute {
        return None;
    }
    let path = pq.display.clone();
    let w = wide(&path);
    let attrs = unsafe {
        windows::Win32::Storage::FileSystem::GetFileAttributesW(PCWSTR(w.as_ptr()))
    };
    if attrs == u32::MAX {
        return None; // INVALID_FILE_ATTRIBUTES: not on disk
    }
    let is_dir = attrs & 0x10 != 0; // FILE_ATTRIBUTE_DIRECTORY
    let (dir, name) = match spotlight_common::split_path(&path) {
        Some((d, n)) if !n.is_empty() => (d.to_string(), n.to_string()),
        _ => (path.clone(), path.clone()),
    };
    Some(Row {
        name,
        path,
        dir,
        kind: if is_dir { KIND_DIR } else { KIND_FILE },
        app: None,
        mtime: 0,
    })
}

/// Fix-6 A icon fallback candidates for an app row, in order:
/// UWP shell:AppsFolder\AUMID, parsing name, Win32 target exe,
/// .lnk path (target<->lnk both ways), row path. Deduped.
fn icon_candidates(row: &Row) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |v: Option<&str>| {
        if let Some(v) = v {
            let v = v.trim();
            if !v.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(v)) {
                out.push(v.to_string());
            }
        }
    };
    if let Some(m) = &row.app {
        if let Some(aumid) = &m.aumid {
            push(Some(&format!("shell:AppsFolder\\{aumid}")));
        }
        push(m.parsing.as_deref());
        push(m.target.as_deref());
        push(m.path.as_deref());
    }
    push(Some(&row.path));
    out
}

fn icon_key_source(row: &Row) -> (String, String) {
    match &row.app {
        Some(m) => (m.canonical.clone(), m.source.tag().to_string()),
        None => (row.path.to_lowercase(), "shortcut".to_string()),
    }
}

/// Prefetch visible app-row icons, deduped by the requested set +
/// negative cache inside icon_for (fix-6 A).
fn prefetch_app_icons(hwnd: HWND) {
    let (rows, gen, dpi) = UI.with(|ui| {
        let borrowed = ui.borrow();
        match borrowed.as_ref() {
            Some(s) => (s.rows.clone(), s.search_gen, s.dpi),
            None => (Vec::new(), 0, 96),
        }
    });
    let icon_px = scale(dpi, 34);
    for (i, row) in rows.iter().enumerate() {
        let is_app_row = row.app.is_some()
            || row.kind == KIND_APP
            || row.kind == KIND_SHORTCUT
            || row.kind == KIND_WEB;
        if is_app_row {
            let (key, source) = icon_key_source(row);
            let _ = crate::apps_win::icon_for(
                &key,
                &icon_candidates(row),
                &source,
                row.kind,
                icon_px,
                hwnd,
                gen,
                i,
            );
        }
    }
}

fn open_row(hwnd: HWND, ctrl: bool) {
    let row = UI.with(|ui| {
        ui.borrow()
            .as_ref()
            .and_then(|s| s.rows.get(s.sel).cloned())
    });
    let Some(row) = row else { return };
    hide_window(hwnd, "open-result");
    // Gemini fix-3 launch: aumid/UWP via shell:AppsFolder\<aumid>
    // (SEE_MASK_FLAG_NO_UI), Win32 via real path, Ctrl+Enter reveals
    // real path or opens AppsFolder for pure UWP — never silent fail.
    let target = match &row.app {
        Some(m) => launch_target(
            m.aumid.as_deref(),
            m.path.as_deref(),
            m.target.as_deref(),
            ctrl,
        ),
        None => {
            if ctrl {
                LaunchTarget::Reveal(row.path.clone())
            } else {
                LaunchTarget::Open(row.path.clone())
            }
        }
    };
    unsafe {
        let verb = wide("open");
        match target {
            LaunchTarget::Reveal(path) => {
                let file = wide("explorer.exe");
                let params = wide(&format!("/select,\"{path}\""));
                let mut info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    fMask: SEE_MASK_FLAG_NO_UI,
                    hwnd,
                    lpVerb: PCWSTR(verb.as_ptr()),
                    lpFile: PCWSTR(file.as_ptr()),
                    lpParameters: PCWSTR(params.as_ptr()),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let _ = ShellExecuteExW(&mut info);
            }
            LaunchTarget::Open(file_str) => {
                let file_str = file_str;
                let file = wide(&file_str);
                let mut info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    fMask: SEE_MASK_FLAG_NO_UI,
                    hwnd,
                    lpVerb: PCWSTR(verb.as_ptr()),
                    lpFile: PCWSTR(file.as_ptr()),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let _ = ShellExecuteExW(&mut info);
            }
            LaunchTarget::AppsFolder => {
                let file = wide("shell:AppsFolder");
                let mut info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    fMask: SEE_MASK_FLAG_NO_UI,
                    hwnd,
                    lpVerb: PCWSTR(verb.as_ptr()),
                    lpFile: PCWSTR(file.as_ptr()),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let _ = ShellExecuteExW(&mut info);
            }
        }
    }
}

fn paste_clipboard(hwnd: HWND) {
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return;
        }
        if let Ok(handle) = GetClipboardData(13) {
            // CF_UNICODETEXT
            let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
            if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 && len < 512 {
                    len += 1;
                }
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                let text: String = text.chars().filter(|c| !c.is_control()).collect();
                UI.with(|ui| {
                    if let Some(s) = ui.borrow_mut().as_mut() {
                        s.query.push_str(&text);
                    }
                });
                let _ = GlobalUnlock(HGLOBAL(handle.0));
            }
        }
        let _ = CloseClipboard();
    }
}

fn type_label(row: &Row) -> String {
    if row.kind == KIND_DIR {
        "Folder".to_string()
    } else if row.kind == KIND_APP {
        "App".to_string()
    } else if row.kind == KIND_WEB {
        "Web".to_string()
    } else if row.kind == KIND_SHORTCUT {
        "Shortcut".to_string()
    } else if let Some(pos) = row.name.rfind('.') {
        if pos > 0 && pos + 1 < row.name.len() {
            row.name[pos + 1..].to_ascii_uppercase()
        } else {
            "File".to_string()
        }
    } else {
        "File".to_string()
    }
}

fn draw_text(hdc: HDC, text: &str, rect: &mut RECT, format: u32) {
    let mut w: Vec<u16> = text.encode_utf16().collect();
    if w.is_empty() {
        return;
    }
    unsafe {
        DrawTextW(
            hdc,
            &mut w,
            rect,
            windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(format),
        );
    }
}

const DT_LEFT: u32 = 0x0;
const DT_RIGHT: u32 = 0x2;
const DT_VCENTER: u32 = 0x4;
const DT_SINGLELINE: u32 = 0x20;
const DT_END_ELLIPSIS: u32 = 0x8000;
const DT_NOPREFIX: u32 = 0x800;

/// AlphaBlend a premultiplied BGRA bitmap into the buffer.
fn draw_bgra(hdc: HDC, x: i32, y: i32, w: i32, h: i32, bmp: &crate::apps_win::AppIcon) {
    draw_bgra_raw(hdc, x, y, w, h, bmp.w, bmp.h, &bmp.bgra);
}

#[allow(clippy::too_many_arguments)]
fn draw_bgra_raw(hdc: HDC, x: i32, y: i32, w: i32, h: i32, sw: i32, sh: i32, bgra: &[u8]) {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: sw,
                biHeight: -sh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(dib);
            return;
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
        let src_dc = CreateCompatibleDC(hdc);
        let old = SelectObject(src_dc, dib);
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = AlphaBlend(hdc, x, y, w, h, src_dc, 0, 0, sw, sh, blend);
        SelectObject(src_dc, old);
        let _ = DeleteDC(src_dc);
        let _ = DeleteObject(dib);
    }
}


/// Custom tile for a category at the DPI master size, cached with a
/// <200KB byte cap (oldest evicted). Generated once per category/size,
/// never scaled per frame from a single bitmap (Gemini fix-5).
fn tile_for(state: &mut UiState, cat: IconCategory, target_px: i32) -> Arc<Vec<u8>> {
    let px = tile_master_px(target_px);
    if let Some(pos) = state.tile_cache.iter().position(|(c, p, _)| *c == cat && *p == px) {
        let entry = state.tile_cache.remove(pos);
        let tile = entry.2.clone();
        state.tile_cache.push(entry);
        return tile;
    }
    // Fix-6 B: keep only the active DPI tile set.
    state.tile_cache.retain(|(_, p, _)| *p == px);
    let tile = Arc::new(render_tile(cat, px));
    state.tile_cache.push((cat, px, tile.clone()));
    let mut bytes: usize = state.tile_cache.iter().map(|(_, _, t)| t.len()).sum();
    while bytes >= 200_000 && state.tile_cache.len() > 1 {
        let (_, _, old) = state.tile_cache.remove(0);
        bytes -= old.len();
    }
    tile
}

/// Thumbnail cache key: path-hash + mtime + px (Gemini fix-5).
fn thumb_key(path: &str, mtime: i64, px: i32) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.to_lowercase().hash(&mut h);
    format!("{:016x}:{mtime}:{px}", h.finish())
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (w, h) = (client.right, client.bottom);
        // double buffer
        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp);

        UI.with(|ui| {
            let mut borrowed = ui.borrow_mut();
            let Some(state) = borrowed.as_mut() else { return };
            let dpi = state.dpi;
            let s = |v: i32| scale(dpi, v);

            let input_active = state.input.is_active();
            // background: light frosted Spotlight look
            let bg = CreateSolidBrush(rgb(247, 247, 249));
            FillRect(mem, &client, bg);
            let _ = DeleteObject(bg);
            // border: subtle neutral 1px outline always (Rashed v0.1.4:
            // blue rounded border removed; caret/magnifier unchanged)
            let pen = CreatePen(PS_SOLID, 1, rgb(210, 210, 218));
            let old_pen = SelectObject(mem, pen);
            let null_brush = CreateSolidBrush(rgb(247, 247, 249));
            let old_brush = SelectObject(mem, null_brush);
            let _ = RoundRect(mem, 0, 0, w, h, s(20), s(20));
            SelectObject(mem, old_pen);
            SelectObject(mem, old_brush);
            let _ = DeleteObject(pen);
            let _ = DeleteObject(null_brush);

            SetBkMode(mem, TRANSPARENT);

            // magnifier (Gemini fix-2 §1): 22x22 logical at (22,21),
            // centre y=32 in the 64px header, 12px gap, text x=56.
            // Accent when input active, muted otherwise (ChatGPT).
            draw_magnifier(mem, s(22), s(21), s(22), input_active);

            // Query + custom caret (ChatGPT input stage 1): caret x =
            // text_x + measured width (GetTextExtentPoint32W, actual
            // font), long query scrolls so end+caret stay visible,
            // clipped to the input rect, drawn in the same buffer.
            SelectObject(mem, state.font_big);
            let text_x = s(56);
            let input_right = w - s(20);
            let caret_w = s(2).max(1);
            let query_wide: Vec<u16> = state.query.encode_utf16().collect();
            let mut measured = 0i32;
            if !query_wide.is_empty() {
                let mut size = SIZE::default();
                let _ = GetTextExtentPoint32W(mem, &query_wide, &mut size);
                measured = size.cx;
            }
            let avail = (input_right - text_x).max(caret_w);
            let (caret_x, scroll) = caret_geometry(text_x, measured, avail, caret_w);
            // Caret height from font metrics, ~27-30 logical at 100%.
            let mut tm = TEXTMETRICW::default();
            let _ = GetTextMetricsW(mem, &mut tm);
            let caret_h = if tm.tmHeight > 0 {
                tm.tmHeight.min(s(caret_height_logical(26) + 2)).max(s(27))
            } else {
                s(caret_height_logical(26))
            };
            let caret_y = (s(64) - caret_h) / 2;
            state.caret_rect = RECT {
                left: caret_x,
                top: caret_y,
                right: caret_x + caret_w,
                bottom: caret_y + caret_h,
            };
            if state.query.is_empty() {
                // Placeholder after the caret (caret at text start).
                SetTextColor(mem, rgb(160, 160, 170));
                let mut qrect = RECT {
                    left: text_x + caret_w + s(4),
                    top: 0,
                    right: input_right,
                    bottom: s(64),
                };
                draw_text(mem, "Search apps, files and folders", &mut qrect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            } else {
                SetTextColor(mem, rgb(28, 28, 32));
                let q = state.query.clone();
                let saved = SaveDC(mem);
                let _ = IntersectClipRect(mem, text_x, 0, input_right, s(64));
                let mut qrect = RECT {
                    left: text_x - scroll,
                    top: 0,
                    right: text_x - scroll + measured + s(4),
                    bottom: s(64),
                };
                draw_text(mem, &q, &mut qrect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                let _ = RestoreDC(mem, saved);
            }
            if state.input.caret_shown() {
                let brush = CreateSolidBrush(rgb(0x34, 0x78, 0xF6));
                FillRect(mem, &state.caret_rect.clone(), brush);
                let _ = DeleteObject(brush);
            }

            // separator
            let sep = CreateSolidBrush(rgb(225, 225, 232));
            let sep_rect = RECT { left: s(16), top: s(64), right: w - s(16), bottom: s(64) + 1 };
            FillRect(mem, &sep_rect, sep);
            let _ = DeleteObject(sep);

            // rows
            let rows = state.rows.clone();
            if rows.is_empty() && state.query.trim().is_empty() {
                SelectObject(mem, state.font_row);
                SetTextColor(mem, rgb(150, 150, 160));
                let mut hrect = RECT { left: s(24), top: s(64), right: w - s(24), bottom: s(108) };
                draw_text(mem, "Type to search files, folders and apps  •  Enter opens  •  Ctrl+Enter shows in folder", &mut hrect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
            }
            if rows.is_empty() && !state.query.trim().is_empty() {
                SelectObject(mem, state.font_row);
                SetTextColor(mem, rgb(130, 130, 140));
                let mut rrect = RECT { left: s(24), top: s(64), right: w - s(24), bottom: s(108) };
                let text = format!("No results for \u{201c}{}\u{201d}", state.query.trim());
                draw_text(mem, &text, &mut rrect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
            }
            for (i, row) in rows.iter().enumerate() {
                let top = s(68) + s(54) * i as i32;
                let bottom = top + s(54);
                if i == state.sel {
                    let sel_brush = CreateSolidBrush(rgb(10, 132, 255));
                    let sel_rect = RECT { left: s(10), top: top + s(2), right: w - s(10), bottom: bottom - s(2) };
                    let pen = CreatePen(PS_SOLID, 1, rgb(10, 132, 255));
                    let old_pen = SelectObject(mem, pen);
                    let old_brush = SelectObject(mem, sel_brush);
                    let _ = RoundRect(mem, sel_rect.left, sel_rect.top, sel_rect.right, sel_rect.bottom, s(12), s(12));
                    SelectObject(mem, old_pen);
                    SelectObject(mem, old_brush);
                    let _ = DeleteObject(pen);
                    let _ = DeleteObject(sel_brush);
                }
                // Hybrid result icon (Gemini fix-5), 34x34 logical at
                // x18, row top+10: real app icon / media thumbnail
                // async from the STA worker, custom tile instantly as
                // fallback. Paint never blocks on COM or disk.
                let icon_px = s(34);
                let cat = category_for(row.kind, &row.name);
                let is_app_row = row.app.is_some()
                    || row.kind == KIND_APP
                    || row.kind == KIND_SHORTCUT
                    || row.kind == KIND_WEB;
                let mut drawn = false;
                if is_app_row {
                    let (key, source) = icon_key_source(row);
                    if let Some(bmp) = crate::apps_win::icon_for(
                        &key,
                        &icon_candidates(row),
                        &source,
                        row.kind,
                        icon_px,
                        hwnd,
                        state.search_gen,
                        i,
                    ) {
                        draw_bgra(mem, s(18), top + s(10), icon_px, icon_px, &bmp);
                        drawn = true;
                    }
                } else if is_thumbnail_ext(&extension_of(&row.name)) {
                    let key = thumb_key(&row.path, row.mtime, icon_px);
                    if let Some(bmp) = crate::apps_win::thumb_for(
                        &key,
                        &row.path,
                        icon_px,
                        hwnd,
                        state.search_gen,
                        i,
                    ) {
                        draw_bgra(mem, s(18), top + s(10), icon_px, icon_px, &bmp);
                        drawn = true;
                    }
                }
                if !drawn {
                    let master = tile_master_px(icon_px);
                    let tile = tile_for(state, cat, icon_px);
                    draw_bgra_raw(mem, s(18), top + s(10), icon_px, icon_px, master, master, &tile);
                }
                let selected = i == state.sel;
                SelectObject(mem, state.font_row);
                SetTextColor(mem, if selected { rgb(255, 255, 255) } else { rgb(28, 28, 32) });
                let mut nrect = RECT { left: s(64), top: top + s(10), right: w - s(110), bottom: top + s(30) };
                draw_text(mem, &row.name, &mut nrect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                SelectObject(mem, state.font_small);
                SetTextColor(mem, if selected { rgb(220, 235, 255) } else { rgb(135, 135, 145) });
                let mut prect = RECT { left: s(64), top: top + s(30), right: w - s(110), bottom: top + s(50) };
                draw_text(mem, &row.dir, &mut prect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                let mut trect = RECT { left: w - s(104), top, right: w - s(24), bottom };
                draw_text(mem, &type_label(row), &mut trect, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            }

            // footer status
            SelectObject(mem, state.font_small);
            SetTextColor(mem, rgb(140, 140, 150));
            let status = SHARED
                .get()
                .map(|sh| sh.status.lock().unwrap().clone())
                .unwrap_or_default();
            let mut footer = status;
            if let Some(ms) = state.search_ms {
                footer.push_str(&format!("  •  {ms:.1} ms"));
            }
            footer.push_str(&format!("  •  {}  •  v{}", state.hotkey_label, env!("CARGO_PKG_VERSION")));
            let mut frect = RECT { left: s(20), top: h - s(30), right: w - s(20), bottom: h - s(4) };
            draw_text(mem, &footer, &mut frect, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
        });

        let _ = BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn tray_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let items: [(usize, &str); 5] = [
            (1, "Show Spotlight"),
            (2, "Rescan index"),
            (3, "Install fast index service (admin)…"),
            (5, "Start with Windows"),
            (4, "Exit"),
        ];
        for (id, label) in items {
            let w = wide(label);
            let flags = if id == 5 && autostart_enabled() {
                MENU_ITEM_FLAGS(0x0008) // MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            windows::Win32::UI::WindowsAndMessaging::TRACK_POPUP_MENU_FLAGS(
                TPM_LEFTALIGN.0 | TPM_BOTTOMALIGN.0,
            ),
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}

fn autostart_key() -> Option<HKEY> {
    let sub = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut key = HKEY(std::ptr::null_mut());
    let r = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            REG_SAM_FLAGS(0x0002 | 0x0001), // KEY_SET_VALUE | KEY_QUERY_VALUE
            &mut key,
        )
    };
    if r.0 == 0 { Some(key) } else { None }
}

fn autostart_enabled() -> bool {
    let Some(key) = autostart_key() else { return false };
    let name = wide("SpotlightRS");
    let r = unsafe { RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, None, None) };
    unsafe { let _ = RegCloseKey(key); }
    r.0 == 0
}

fn set_autostart(enable: bool) {
    let Some(key) = autostart_key() else { return };
    let name = wide("SpotlightRS");
    unsafe {
        if enable {
            if let Ok(exe) = std::env::current_exe() {
                let value = wide(&format!("\"{}\" --hidden", exe.display()));
                let bytes: &[u8] = std::slice::from_raw_parts(
                    value.as_ptr() as *const u8,
                    value.len() * 2,
                );
                let _ = RegSetValueExW(key, PCWSTR(name.as_ptr()), 0, REG_VALUE_TYPE(1), Some(bytes));
            }
        } else {
            let _ = RegDeleteValueW(key, PCWSTR(name.as_ptr()));
        }
        let _ = RegCloseKey(key);
    }
}

fn install_service(hwnd: HWND) {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("spotlight-svc.exe")));
    let Some(svc) = exe.filter(|p| p.exists()) else {
        if let Some(shared) = SHARED.get() {
            shared.set_status("spotlight-svc.exe not found beside spotlight.exe".to_string());
        }
        return;
    };
    unsafe {
        let verb = wide("runas"); // UAC elevation for service install (Gemini H)
        let file = wide(&svc.to_string_lossy());
        let params = wide("--install");
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            hwnd,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let _ = ShellExecuteExW(&mut info);
    }
    if let Some(shared) = SHARED.get() {
        shared.set_status("Service install requested — Rescan after UAC approval".to_string());
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::SeqCst) => {
            // Explorer restarted: tray icon only, window stays as-is.
            diag::log_line("START", "explorer-restart tray-readded");
            add_tray(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY => {
            toggle_window(hwnd, "hotkey");
            LRESULT(0)
        }
        WM_APP_SHOW => {
            show_window(hwnd, "second-instance");
            LRESULT(0)
        }
        WM_APP_SEARCH_DONE => {
            let gen = wparam.0 as u64;
            if gen == GEN.load(Ordering::SeqCst) {
                if let Some((g, rows, ms)) = RESULTS.lock().unwrap().take() {
                    if g == gen {
                        UI.with(|ui| {
                            if let Some(s) = ui.borrow_mut().as_mut() {
                                s.rows = rows;
                                s.search_gen = g;
                                s.sel = 0;
                                s.search_ms = Some(ms);
                            }
                        });
                        layout(hwnd, false);
                        let _ = InvalidateRect(hwnd, None, true);
                        prefetch_app_icons(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        x if x == WM_APP + 4 => {
            // STA icon/thumbnail ready: invalidate ONLY that row,
            // gated on generation + visibility (fix-6 A; the icon
            // itself was cached unconditionally in the worker).
            let visible = UI.with(|ui| {
                ui.borrow().as_ref().map(|s| s.gate.visible).unwrap_or(false)
            });
            if icon_invalidate_allowed(
                wparam.0 as u64,
                GEN.load(Ordering::SeqCst),
                visible,
            ) {
                let row = lparam.0 as usize;
                let dpi = UI.with(|ui| ui.borrow().as_ref().map(|s| s.dpi).unwrap_or(96));
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                let top = scale(dpi, 68) + scale(dpi, 54) * row as i32;
                let rect = RECT {
                    left: scale(dpi, 10),
                    top,
                    right: client.right - scale(dpi, 10),
                    bottom: top + scale(dpi, 54),
                };
                let _ = InvalidateRect(hwnd, Some(&rect), false);
            }
            LRESULT(0)
        }
        WM_APP_STATUS => {
            // New snapshot published (fix-2 §2): track generation, mark
            // consumed, and re-run a non-empty query against the new
            // snapshot after a 16ms debounce — results appear while
            // indexing is still running, not only at Ready.
            let generation = SHARED.get().map(|sh| sh.snapshot().generation).unwrap_or(0);
            if let Some(sh) = SHARED.get() {
                sh.mark_consumed(generation);
            }
            // Fix-4 idle: re-run search ONLY when visible with a
            // non-empty query; hidden window does zero search/layout.
            let (changed, has_query, visible) = UI.with(|ui| {
                let mut borrowed = ui.borrow_mut();
                match borrowed.as_mut() {
                    Some(s) => {
                        let changed = s.published_generation != generation;
                        s.published_generation = generation;
                        (changed, !s.query.trim().is_empty(), s.gate.visible)
                    }
                    None => (false, false, false),
                }
            });
            if changed && has_query && visible {
                let _ = SetTimer(hwnd, TIMER_RERUN, 16, None);
            }
            if visible {
                layout(hwnd, false);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP {
                tray_menu(hwnd);
            } else if event == WM_LBUTTONDBLCLK {
                show_window(hwnd, "tray");
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                1 => show_window(hwnd, "tray-menu"),
                2 => {
                    if let Some(shared) = SHARED.get() {
                        indexer::rescan(shared);
                    }
                }
                3 => install_service(hwnd),
                5 => set_autostart(!autostart_enabled()),
                4 => {
                    remove_tray(hwnd);
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Input-active state + hide on focus loss (brief ignore
            // window after show, Gemini E).
            let active = (wparam.0 & 0xFFFF) != 0;
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    s.input.on_activate(active);
                }
            });
            if active {
                reset_caret_blink(hwnd);
            } else {
                let _ = KillTimer(hwnd, TIMER_CARET);
            }
            let _ = InvalidateRect(hwnd, None, false);
            if !active {
                let shown = UI.with(|ui| {
                    ui.borrow().as_ref().map(|s| s.shown_tick).unwrap_or(0)
                });
                if tick_ms().saturating_sub(shown) > 300 {
                    hide_window(hwnd, "focus-loss");
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATEAPP => {
            let active = wparam.0 != 0;
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    s.input.on_activate(active);
                }
            });
            if active {
                reset_caret_blink(hwnd);
            } else {
                let _ = KillTimer(hwnd, TIMER_CARET);
            }
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_SETFOCUS => {
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    s.input.on_set_focus();
                }
            });
            reset_caret_blink(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            let _ = KillTimer(hwnd, TIMER_CARET);
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    s.input.on_kill_focus();
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            // I-beam over the input header rect (ChatGPT).
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mut rect = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect);
            let dpi = UI.with(|ui| ui.borrow().as_ref().map(|s| s.dpi).unwrap_or(96));
            if pt.y >= rect.top && pt.y < rect.top + scale(dpi, 64) {
                if let Ok(cur) = LoadCursorW(None, IDC_IBEAM) {
                    let _ = SetCursor(cur);
                    return LRESULT(1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            match vk {
                x if x == VK_ESCAPE.0 => hide_window(hwnd, "esc"),
                x if x == VK_RETURN.0 => open_row(hwnd, ctrl),
                x if x == VK_DOWN.0 => {
                    UI.with(|ui| {
                        if let Some(s) = ui.borrow_mut().as_mut() {
                            if !s.rows.is_empty() {
                                s.sel = (s.sel + 1).min(s.rows.len() - 1);
                            }
                        }
                    });
                    let _ = InvalidateRect(hwnd, None, false);
                }
                x if x == VK_UP.0 => {
                    UI.with(|ui| {
                        if let Some(s) = ui.borrow_mut().as_mut() {
                            s.sel = s.sel.saturating_sub(1);
                        }
                    });
                    let _ = InvalidateRect(hwnd, None, false);
                }
                0x08 => {
                    // Backspace
                    note_typing(hwnd);
                    UI.with(|ui| {
                        if let Some(s) = ui.borrow_mut().as_mut() {
                            s.query.pop();
                        }
                    });
                    request_search();
                    layout(hwnd, false);
                    let _ = InvalidateRect(hwnd, None, true);
                }
                x if x == VK_HOME.0 || x == VK_END.0 => {}
                0x41 if ctrl => {
                    note_typing(hwnd);
                    // Ctrl+A: clear query
                    UI.with(|ui| {
                        if let Some(s) = ui.borrow_mut().as_mut() {
                            s.query.clear();
                        }
                    });
                    request_search();
                    layout(hwnd, false);
                    let _ = InvalidateRect(hwnd, None, true);
                }
                0x56 if ctrl => {
                    note_typing(hwnd);
                    paste_clipboard(hwnd);
                    request_search();
                    layout(hwnd, false);
                    let _ = InvalidateRect(hwnd, None, true);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let ch = wparam.0 as u32;
            if ch >= 0x20 && ch != 0x7F {
                if let Some(c) = char::from_u32(ch) {
                    let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                    if !ctrl {
                        note_typing(hwnd);
                        UI.with(|ui| {
                            if let Some(s) = ui.borrow_mut().as_mut() {
                                if s.query.chars().count() < 512 {
                                    s.query.push(c);
                                }
                            }
                        });
                        request_search();
                        layout(hwnd, false);
                        let _ = InvalidateRect(hwnd, None, true);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    let dpi = s.dpi;
                    let top0 = scale(dpi, 68);
                    let row_h = scale(dpi, 54);
                    if y >= top0 && !s.rows.is_empty() {
                        let idx = ((y - top0) / row_h) as usize;
                        if idx < s.rows.len() && idx != s.sel {
                            s.sel = idx;
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            // Click in the input header: SetFocus + caret (ChatGPT).
            let dpi = UI.with(|ui| ui.borrow().as_ref().map(|s| s.dpi).unwrap_or(96));
            if y < scale(dpi, 64) {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);
                UI.with(|ui| {
                    if let Some(s) = ui.borrow_mut().as_mut() {
                        s.input.on_activate(true);
                        s.input.on_set_focus();
                    }
                });
                reset_caret_blink(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            let mut open = false;
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    let dpi = s.dpi;
                    let top0 = scale(dpi, 68);
                    let row_h = scale(dpi, 54);
                    if y >= top0 && !s.rows.is_empty() {
                        let idx = ((y - top0) / row_h) as usize;
                        if idx < s.rows.len() {
                            s.sel = idx;
                            open = true;
                        }
                    }
                }
            });
            if open {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                open_row(hwnd, ctrl);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    if !s.rows.is_empty() {
                        if delta < 0 {
                            s.sel = (s.sel + 1).min(s.rows.len() - 1);
                        } else {
                            s.sel = s.sel.saturating_sub(1);
                        }
                    }
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xFFFF) as u32;
            UI.with(|ui| {
                if let Some(s) = ui.borrow_mut().as_mut() {
                    s.dpi = dpi.max(96);
                    let (a, b, c) = (s.font_big, s.font_row, s.font_small);
                    s.font_big = make_font(scale(s.dpi, 26), 400);
                    s.font_row = make_font(scale(s.dpi, 16), 600);
                    s.font_small = make_font(scale(s.dpi, 12), 400);
                    let _ = DeleteObject(a);
                    let _ = DeleteObject(b);
                    let _ = DeleteObject(c);
                }
            });
            layout(hwnd, true);
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_CARET {
                // Blink: toggle phase, invalidate only the caret rect.
                let rect = UI.with(|ui| {
                    let mut borrowed = ui.borrow_mut();
                    match borrowed.as_mut() {
                        Some(s) => {
                            s.input.on_blink_tick();
                            s.caret_rect.clone()
                        }
                        None => RECT::default(),
                    }
                });
                let _ = InvalidateRect(hwnd, Some(&rect), false);
            } else if wparam.0 == TIMER_RERUN {
                let _ = KillTimer(hwnd, TIMER_RERUN);
                request_search(); // cancels in-flight via GEN bump
            } else if wparam.0 == TIMER_SMOKE {
                let _ = KillTimer(hwnd, TIMER_SMOKE);
                remove_tray(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            // Fix-6 A/B: device change clears icon negative cache
            // and refreshes the app list.
            crate::apps_win::clear_negative_cache();
            crate::apps_win::request_refresh();
            LRESULT(1)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
