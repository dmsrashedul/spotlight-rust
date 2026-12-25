//! Result-row icons (Gemini fix-5): category mapping + original
//! programmatic antialiased tiles. No copied/downloaded icon art.
//! Tiles are 34x34 logical, radius 8, glyph in an 18px box, stroke
//! 1.75 rounded, no extension text. DPI masters 34/43/51/68 are
//! rendered supersampled 2x and box-downsampled. Output is
//! premultiplied BGRA, top-down (AlphaBlend AC_SRC_ALPHA ready).

use crate::{KIND_APP, KIND_DIR, KIND_SHORTCUT, KIND_WEB};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconCategory {
    Folder,
    Pdf,
    Image,
    Video,
    Audio,
    Document,
    Spreadsheet,
    Presentation,
    Archive,
    Code,
    Text,
    Executable,
    Unknown,
}

impl IconCategory {
    pub const ALL: [IconCategory; 13] = [
        IconCategory::Folder,
        IconCategory::Pdf,
        IconCategory::Image,
        IconCategory::Video,
        IconCategory::Audio,
        IconCategory::Document,
        IconCategory::Spreadsheet,
        IconCategory::Presentation,
        IconCategory::Archive,
        IconCategory::Code,
        IconCategory::Text,
        IconCategory::Executable,
        IconCategory::Unknown,
    ];

    /// Tile base colour (Gemini fix-5 palette).
    pub fn base_rgb(self) -> (u8, u8, u8) {
        match self {
            IconCategory::Folder => (0x2F, 0x7C, 0xF6),
            IconCategory::Pdf => (0xE5, 0x39, 0x35),
            IconCategory::Image => (0x26, 0xA6, 0x9A),
            IconCategory::Video => (0x7E, 0x57, 0xC2),
            IconCategory::Audio => (0xEC, 0x40, 0x7A),
            IconCategory::Document => (0x2B, 0x6C, 0xB0),
            IconCategory::Spreadsheet => (0x2E, 0x7D, 0x32),
            IconCategory::Presentation => (0xEF, 0x6C, 0x00),
            IconCategory::Archive => (0x8D, 0x6E, 0x63),
            IconCategory::Code => (0x37, 0x47, 0x4F),
            IconCategory::Text => (0x60, 0x7D, 0x8B),
            IconCategory::Executable => (0x45, 0x5A, 0x64),
            IconCategory::Unknown => (0x90, 0xA4, 0xAE),
        }
    }
}

pub fn extension_of(name: &str) -> String {
    match name.rfind('.') {
        Some(pos) if pos > 0 && pos + 1 < name.len() => {
            name[pos + 1..].to_ascii_lowercase()
        }
        _ => String::new(),
    }
}

/// Extensions that get an async shell thumbnail (Gemini fix-5 list).
pub fn is_thumbnail_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "mp4" | "mkv" | "mov"
            | "avi" | "webm"
    )
}

/// Category for a result row. Apps/shortcuts use their real icon;
/// this is their tile fallback (Executable). Folders always Folder.
pub fn category_for(kind: u8, name: &str) -> IconCategory {
    if kind == KIND_DIR {
        return IconCategory::Folder;
    }
    if kind == KIND_APP || kind == KIND_SHORTCUT || kind == KIND_WEB {
        return IconCategory::Executable;
    }
    match extension_of(name).as_str() {
        "pdf" => IconCategory::Pdf,
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" | "dcp" | "raw"
        | "tif" | "tiff" | "ico" | "heic" | "heif" | "avif" | "psd" | "cr2"
        | "nef" | "arw" => IconCategory::Image,
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" | "flv" | "m4v" | "mpg"
        | "mpeg" => IconCategory::Video,
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "wma" | "opus" => {
            IconCategory::Audio
        }
        "doc" | "docx" | "odt" | "rtf" | "pages" | "epub" | "mobi" => {
            IconCategory::Document
        }
        "xls" | "xlsx" | "csv" | "ods" | "tsv" => IconCategory::Spreadsheet,
        "ppt" | "pptx" | "odp" | "key" => IconCategory::Presentation,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "cab" => {
            IconCategory::Archive
        }
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "html" | "htm" | "css"
        | "json" | "toml" | "yaml" | "yml" | "xml" | "c" | "cpp" | "h" | "hpp"
        | "java" | "go" | "rb" | "php" | "sh" | "ps1" | "bat" | "cmd" | "sql"
        | "swift" | "kt" => IconCategory::Code,
        "txt" | "md" | "log" | "ini" | "cfg" | "conf" => IconCategory::Text,
        "exe" | "msi" | "com" | "scr" => IconCategory::Executable,
        _ => IconCategory::Unknown,
    }
}

/// Smallest DPI master >= target px (34/43/51/68 = 100/125/150/200%).
pub fn tile_master_px(target_px: i32) -> i32 {
    match target_px {
        i32::MIN..=34 => 34,
        35..=43 => 43,
        44..=51 => 51,
        _ => 68,
    }
}

// ---- bounded LRU (apps 256 / thumbnails 128, Gemini fix-5) -----------

pub struct BoundedCache<K: PartialEq, V> {
    entries: Vec<(K, V)>, // front = oldest
    max: usize,
}

impl<K: PartialEq, V> BoundedCache<K, V> {
    pub fn new(max: usize) -> Self {
        BoundedCache { entries: Vec::new(), max: max.max(1) }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    /// Get + promote to most-recently-used.
    pub fn get_promote(&mut self, key: &K) -> Option<&V> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos);
        self.entries.push(entry);
        self.entries.last().map(|(_, v)| v)
    }
    pub fn contains(&self, key: &K) -> bool {
        self.entries.iter().any(|(k, _)| k == key)
    }
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.iter().map(|(_, v)| v)
    }
    /// Insert/replace, evicting oldest beyond the bound.
    pub fn insert(&mut self, key: K, value: V) {
        self.entries.retain(|(k, _)| k != &key);
        self.entries.push((key, value));
        while self.entries.len() > self.max {
            self.entries.remove(0);
        }
    }
}

// ---- negative cache + stale-generation gate (Gemini fix-6 A) ---------
//
// Extracted icons are cached UNCONDITIONALLY (a stale search
// generation must never throw away a good icon — that was the
// v0.1.5 "app icons don't work" churn); only the row invalidate is
// gated on generation/visibility. Failures go in a negative cache
// (TTL 300s, cap 1024) so a broken icon is not re-extracted on every
// paint; cleared on app refresh / devicechange.

pub const NEG_CACHE_TTL_SECS: u64 = 300;
pub const NEG_CACHE_CAP: usize = 1024;

pub struct NegativeCache {
    entries: Vec<(String, u64)>, // (key, failed_at_secs), front = oldest
    ttl_secs: u64,
    cap: usize,
}

impl NegativeCache {
    pub fn new() -> Self {
        NegativeCache { entries: Vec::new(), ttl_secs: NEG_CACHE_TTL_SECS, cap: NEG_CACHE_CAP }
    }
    pub fn with(ttl_secs: u64, cap: usize) -> Self {
        NegativeCache { entries: Vec::new(), ttl_secs, cap: cap.max(1) }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    /// True while `key` failed within the TTL (do not re-extract).
    pub fn is_negative(&mut self, key: &str, now_secs: u64) -> bool {
        match self.entries.iter().position(|(k, _)| k == key) {
            Some(pos) => {
                if now_secs.saturating_sub(self.entries[pos].1) < self.ttl_secs {
                    true
                } else {
                    self.entries.remove(pos); // expired: allow retry
                    false
                }
            }
            None => false,
        }
    }
    pub fn mark_failed(&mut self, key: &str, now_secs: u64) {
        self.entries.retain(|(k, _)| k != key);
        self.entries.push((key.to_string(), now_secs));
        while self.entries.len() > self.cap {
            self.entries.remove(0);
        }
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }
}

impl Default for NegativeCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Fix-6: caching an extracted icon is NEVER gated on generation.
pub fn icon_cache_allowed(_req_gen: u64, _current_gen: u64) -> bool {
    true
}

/// Only the row invalidate is gated: same generation + visible.
pub fn icon_invalidate_allowed(req_gen: u64, current_gen: u64, visible: bool) -> bool {
    visible && req_gen == current_gen
}

// ---- tile rasterizer (original art, supersampled 2x) ------------------

type Rgba = (f32, f32, f32, f32); // straight alpha, 0..=255 / 0..=1

const WHITE: Rgba = (255.0, 255.0, 255.0, 1.0);

fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    (
        a.0 as f32 + (b.0 as f32 - a.0 as f32) * t,
        a.1 as f32 + (b.1 as f32 - a.1 as f32) * t,
        a.2 as f32 + (b.2 as f32 - a.2 as f32) * t,
        1.0,
    )
}

fn in_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if x < x0 || x > x1 || y < y0 || y > y1 {
        return false;
    }
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    (x - cx) * (x - cx) + (y - cy) * (y - cy) <= r * r
}

fn in_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> bool {
    (x - cx) * (x - cx) + (y - cy) * (y - cy) <= r * r
}

fn seg_dist(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((x - ax) * dx + (y - ay) * dy) / len2).clamp(0.0, 1.0)
    };
    let (px, py) = (ax + t * dx, ay + t * dy);
    ((x - px) * (x - px) + (y - py) * (y - py)).sqrt()
}

/// Stroke (rounded caps) along a polyline, width 1.75 logical.
fn on_stroke(x: f32, y: f32, pts: &[(f32, f32)]) -> bool {
    pts.windows(2)
        .any(|w| seg_dist(x, y, w[0].0, w[0].1, w[1].0, w[1].1) <= 0.875)
}

fn in_polygon(x: f32, y: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Folded-corner document silhouette: doc x0..x1, y0..y1, fold size f.
/// Returns 0 = outside, 1 = body, 2 = fold flap.
fn doc_part(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, f: f32) -> u8 {
    if !in_rounded_rect(x, y, x0, y0, x1, y1, 1.6) {
        return 0;
    }
    // Cut corner triangle (top-right) is outside the body.
    if x > x1 - f && y < y0 + f && (x - (x1 - f)) + (y - y0) > f {
        return 0;
    }
    // Fold flap triangle under the cut.
    if x > x1 - f && y < y0 + f {
        return 2;
    }
    1
}

fn glyph_color(cat: IconCategory, x: f32, y: f32) -> Option<Rgba> {
    let base = cat.base_rgb();
    let dark = mix(base, (0, 0, 0), 0.22);
    match cat {
        IconCategory::Folder => {
            // White folder: tab + body, soft inner shade line.
            let tab = in_rounded_rect(x, y, 9.0, 11.0, 17.5, 15.0, 1.8);
            let body = in_rounded_rect(x, y, 8.5, 13.0, 25.5, 23.5, 2.2);
            if body && y > 21.6 {
                Some(mix((255, 255, 255), base, 0.18))
            } else if tab || body {
                Some(WHITE)
            } else {
                None
            }
        }
        IconCategory::Pdf => {
            // White folded doc + dark-red ribbon band.
            if in_rounded_rect(x, y, 10.6, 18.2, 23.4, 22.6, 1.0) {
                if on_stroke(x, y, &[(13.0, 20.4), (21.0, 20.4)]) {
                    return Some(WHITE);
                }
                return Some(mix(base, (0, 0, 0), 0.30));
            }
            match doc_part(x, y, 12.0, 8.5, 22.0, 25.5, 3.6) {
                1 => Some(WHITE),
                2 => Some(mix((255, 255, 255), base, 0.35)),
                _ => None,
            }
        }
        IconCategory::Image => {
            // Frame + sun + mountains.
            let frame = in_rounded_rect(x, y, 8.5, 9.5, 25.5, 24.5, 2.0)
                && !in_rounded_rect(x, y, 10.2, 11.2, 23.8, 22.8, 1.2);
            if frame || in_circle(x, y, 20.2, 14.2, 2.1) {
                return Some(WHITE);
            }
            if in_polygon(x, y, &[(10.2, 22.8), (15.0, 15.8), (18.6, 20.2), (21.0, 17.4), (23.8, 22.8)]) {
                return Some(WHITE);
            }
            None
        }
        IconCategory::Video => {
            if in_polygon(x, y, &[(13.8, 11.8), (13.8, 22.2), (23.2, 17.0)]) {
                Some(WHITE)
            } else {
                None
            }
        }
        IconCategory::Audio => {
            // Note: stem + beam + head.
            let stem = on_stroke(x, y, &[(20.2, 10.0), (20.2, 21.5)]);
            let beam = in_polygon(x, y, &[(20.2, 10.0), (24.2, 11.6), (24.2, 14.4), (20.2, 12.8)]);
            let head = ((x - 16.9) / 3.3).powi(2) + ((y - 22.2) / 2.6).powi(2) <= 1.0;
            if stem || beam || head {
                Some(WHITE)
            } else {
                None
            }
        }
        IconCategory::Document => {
            match doc_part(x, y, 11.5, 8.5, 22.5, 25.5, 3.6) {
                1 => {
                    for ly in [15.5, 18.5, 21.5] {
                        if on_stroke(x, y, &[(14.2, ly), (19.8, ly)]) {
                            return Some(mix(base, (255, 255, 255), 0.08));
                        }
                    }
                    Some(WHITE)
                }
                2 => Some(mix((255, 255, 255), base, 0.35)),
                _ => None,
            }
        }
        IconCategory::Spreadsheet => {
            if in_rounded_rect(x, y, 9.5, 9.5, 24.5, 24.5, 2.0) {
                let grid = [14.5, 19.5].iter().any(|&gx| (x - gx).abs() <= 0.7)
                    || [14.5, 19.5].iter().any(|&gy| (y - gy).abs() <= 0.7);
                if grid {
                    Some(mix(base, (255, 255, 255), 0.10))
                } else {
                    Some(WHITE)
                }
            } else {
                None
            }
        }
        IconCategory::Presentation => {
            let slide = in_rounded_rect(x, y, 9.0, 10.0, 25.0, 20.5, 1.8);
            if slide {
                if on_stroke(x, y, &[(12.0, 17.5), (15.5, 14.0), (18.5, 16.0), (22.0, 12.5)]) {
                    return Some(mix(base, (255, 255, 255), 0.05));
                }
                return Some(WHITE);
            }
            if on_stroke(x, y, &[(17.0, 20.5), (17.0, 23.0)])
                || on_stroke(x, y, &[(13.5, 24.5), (20.5, 24.5)])
            {
                return Some(WHITE);
            }
            None
        }
        IconCategory::Archive => {
            // Zipper: alternating teeth + pull ring.
            for i in 0..6 {
                let ty = 9.5 + i as f32 * 2.1;
                let (tx0, tx1) = if i % 2 == 0 { (14.8, 17.0) } else { (17.0, 19.2) };
                if in_rounded_rect(x, y, tx0, ty, tx1, ty + 1.7, 0.5) {
                    return Some(WHITE);
                }
            }
            let d = ((x - 17.0).powi(2) + (y - 23.6).powi(2)).sqrt();
            if (1.1..=2.2).contains(&d) {
                return Some(WHITE);
            }
            None
        }
        IconCategory::Code => {
            if on_stroke(x, y, &[(13.5, 12.0), (9.5, 17.0), (13.5, 22.0)])
                || on_stroke(x, y, &[(20.5, 12.0), (24.5, 17.0), (20.5, 22.0)])
                || on_stroke(x, y, &[(18.6, 11.0), (15.4, 23.0)])
            {
                Some(WHITE)
            } else {
                None
            }
        }
        IconCategory::Text => {
            for (i, ly) in [11.5, 15.5, 19.5, 23.5].iter().enumerate() {
                let end = if i == 3 { 19.0 } else { 24.0 };
                if on_stroke(x, y, &[(10.0, *ly), (end, *ly)]) {
                    return Some(WHITE);
                }
            }
            None
        }
        IconCategory::Executable => {
            // Window + title dot.
            let frame = in_rounded_rect(x, y, 9.0, 10.5, 25.0, 23.5, 2.0)
                && !in_rounded_rect(x, y, 10.7, 15.2, 23.3, 21.8, 1.0);
            if frame {
                if in_circle(x, y, 12.2, 13.0, 1.1) {
                    return Some(dark);
                }
                return Some(WHITE);
            }
            if in_circle(x, y, 17.0, 18.5, 1.6) {
                return Some(WHITE);
            }
            None
        }
        IconCategory::Unknown => match doc_part(x, y, 11.5, 8.5, 22.5, 25.5, 3.6) {
            1 => Some(WHITE),
            2 => Some(mix((255, 255, 255), base, 0.35)),
            _ => None,
        },
    }
}

fn sample(cat: IconCategory, x: f32, y: f32) -> Rgba {
    // Tile: 34x34 rounded rect radius 8, subtle top-light gradient.
    if !in_rounded_rect(x, y, 0.0, 0.0, 34.0, 34.0, 8.0) {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let bg = if cat == IconCategory::Folder {
        // #4DA3FF -> #2F7CF6 diagonal.
        mix((0x4D, 0xA3, 0xFF), (0x2F, 0x7C, 0xF6), (x + y) / 68.0)
    } else {
        mix(cat.base_rgb(), (255, 255, 255), 0.14 * (1.0 - y / 34.0))
    };
    glyph_color(cat, x, y).unwrap_or(bg)
}

/// Render a tile master at `px` (34/43/51/68): supersample 2x in each
/// axis (4 subsamples per output pixel), premultiplied BGRA top-down.
pub fn render_tile(cat: IconCategory, px: i32) -> Vec<u8> {
    let px = px.max(1);
    let mut out = vec![0u8; (px * px * 4) as usize];
    let scale = 34.0 / px as f32;
    for oy in 0..px {
        for ox in 0..px {
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..2 {
                for sx in 0..2 {
                    let lx = (ox as f32 + 0.25 + sx as f32 * 0.5) * scale;
                    let ly = (oy as f32 + 0.25 + sy as f32 * 0.5) * scale;
                    let (sr, sg, sb, sa) = sample(cat, lx, ly);
                    r += sr * sa;
                    g += sg * sa;
                    b += sb * sa;
                    a += sa;
                }
            }
            let i = ((oy * px + ox) * 4) as usize;
            out[i] = (b / 4.0).round().clamp(0.0, 255.0) as u8;
            out[i + 1] = (g / 4.0).round().clamp(0.0, 255.0) as u8;
            out[i + 2] = (r / 4.0).round().clamp(0.0, 255.0) as u8;
            out[i + 3] = (a / 4.0 * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Thumbnail finish (Gemini fix-5): rounded clip radius 8 logical
/// (scaled to bitmap px) + 1px rgba(0,0,0,.08) border, in place on
/// premultiplied BGRA. `logical_px` is the display size (34).
pub fn apply_rounded_border(bgra: &mut [u8], w: i32, h: i32, logical_px: i32) {
    if w <= 0 || h <= 0 || bgra.len() < (w * h * 4) as usize {
        return;
    }
    let radius = 8.0 * w as f32 / logical_px.max(1) as f32;
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            // 2x2 subsample coverage of the rounded rect.
            let mut cov = 0.0f32;
            for sy in 0..2 {
                for sx in 0..2 {
                    let fx = x as f32 + 0.25 + sx as f32 * 0.5;
                    let fy = y as f32 + 0.25 + sy as f32 * 0.5;
                    if in_rounded_rect(fx, fy, 0.0, 0.0, w as f32, h as f32, radius) {
                        cov += 0.25;
                    }
                }
            }
            if cov < 1.0 {
                for c in 0..4 {
                    bgra[i + c] = (bgra[i + c] as f32 * cov).round() as u8;
                }
            }
            // 1px border: darken edge pixels by 8% black.
            let edge = x == 0 || y == 0 || x == w - 1 || y == h - 1;
            if edge && bgra[i + 3] > 0 {
                for c in 0..3 {
                    bgra[i + c] = (bgra[i + c] as f32 * 0.92).round() as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KIND_FILE};

    #[test]
    fn category_mapping() {
        assert_eq!(category_for(KIND_DIR, "Projects"), IconCategory::Folder);
        assert_eq!(category_for(KIND_FILE, "3rd year fee.pdf"), IconCategory::Pdf);
        assert_eq!(category_for(KIND_FILE, "photo.PNG"), IconCategory::Image);
        assert_eq!(category_for(KIND_FILE, "Sony NEX-3.dcp"), IconCategory::Image);
        assert_eq!(category_for(KIND_FILE, "clip.mp4"), IconCategory::Video);
        assert_eq!(category_for(KIND_FILE, "song.flac"), IconCategory::Audio);
        assert_eq!(category_for(KIND_FILE, "report.docx"), IconCategory::Document);
        assert_eq!(category_for(KIND_FILE, "budget.xlsx"), IconCategory::Spreadsheet);
        assert_eq!(category_for(KIND_FILE, "deck.pptx"), IconCategory::Presentation);
        assert_eq!(category_for(KIND_FILE, "backup.zip"), IconCategory::Archive);
        assert_eq!(category_for(KIND_FILE, "main.rs"), IconCategory::Code);
        assert_eq!(category_for(KIND_FILE, "notes.md"), IconCategory::Text);
        assert_eq!(category_for(KIND_FILE, "setup.exe"), IconCategory::Executable);
        assert_eq!(category_for(KIND_FILE, "mystery.xyz"), IconCategory::Unknown);
        assert_eq!(category_for(KIND_FILE, "LICENSE"), IconCategory::Unknown);
        assert_eq!(category_for(KIND_APP, "Telegram"), IconCategory::Executable);
        assert!(is_thumbnail_ext("png") && is_thumbnail_ext("mp4"));
        assert!(!is_thumbnail_ext("svg") && !is_thumbnail_ext("pdf"));
    }

    #[test]
    fn tile_masters_and_generation() {
        assert_eq!(tile_master_px(34), 34);
        assert_eq!(tile_master_px(40), 43);
        assert_eq!(tile_master_px(51), 51);
        assert_eq!(tile_master_px(60), 68);
        for cat in IconCategory::ALL {
            for px in [34, 43, 51, 68] {
                let tile = render_tile(cat, px);
                assert_eq!(tile.len(), (px * px * 4) as usize);
                // Corners transparent (rounded), centre opaque.
                assert_eq!(tile[3], 0, "{cat:?} corner");
                let c = ((px / 2 * px + px / 2) * 4) as usize;
                assert_eq!(tile[c + 3], 255, "{cat:?} centre");
                // Premultiplied invariant: rgb <= alpha.
                for p in tile.chunks_exact(4) {
                    assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
                }
            }
        }
        // Static tile budget: one DPI size, all categories < 200KB
        // at 100% and 150%.
        for px in [34, 51] {
            assert!(13 * px * px * 4 < 200_000, "tiles {px}px over budget");
        }
        // PDF tile is red-dominant at a glyph-free point (top-left area).
        let pdf = render_tile(IconCategory::Pdf, 34);
        let i = ((4 * 34 + 4) * 4) as usize;
        assert!(pdf[i + 2] > 180 && pdf[i] < 110, "pdf red tile");
    }

    #[test]
    fn cache_bounds_evict_oldest() {
        let mut cache: BoundedCache<String, i32> = BoundedCache::new(128);
        for i in 0..200 {
            cache.insert(format!("k{i}"), i);
        }
        assert_eq!(cache.len(), 128);
        assert!(!cache.contains(&"k0".to_string()));
        assert!(cache.contains(&"k199".to_string()));
        // Promote protects from eviction; replace does not grow.
        assert_eq!(cache.get_promote(&"k72".to_string()), Some(&72));
        cache.insert("new".to_string(), 1);
        assert!(cache.contains(&"k72".to_string()));
        cache.insert("new".to_string(), 2);
        assert_eq!(cache.len(), 128);
        assert_eq!(cache.get_promote(&"new".to_string()), Some(&2));
    }

    #[test]
    fn rounded_border_clips_corners() {
        let mut img = vec![200u8; 34 * 34 * 4];
        for p in img.chunks_exact_mut(4) {
            p[3] = 255;
        }
        apply_rounded_border(&mut img, 34, 34, 34);
        assert_eq!(img[3], 0, "corner clipped");
        let c = ((17 * 34 + 17) * 4) as usize;
        assert_eq!(img[c + 3], 255);
        assert_eq!(img[c], 200, "centre untouched");
        let edge = ((0 * 34 + 17) * 4) as usize;
        assert!(img[edge] < 200, "border darkened");
    }

    #[test]
    fn negative_cache_ttl_cap_and_clear() {
        let mut neg = NegativeCache::with(300, 3);
        assert!(!neg.is_negative("app:a", 1000));
        neg.mark_failed("app:a", 1000);
        assert!(neg.is_negative("app:a", 1000));
        assert!(neg.is_negative("app:a", 1299));
        // TTL expiry allows one retry.
        assert!(!neg.is_negative("app:a", 1300));
        // Cap evicts oldest.
        for i in 0..5 {
            neg.mark_failed(&format!("k{i}"), 2000);
        }
        assert_eq!(neg.len(), 3);
        assert!(!neg.is_negative("k0", 2000));
        assert!(neg.is_negative("k4", 2000));
        // Refresh/devicechange clear.
        neg.clear();
        assert!(neg.is_empty());
        assert!(!neg.is_negative("k4", 2000));
        // Re-marking refreshes the timestamp, no duplicate growth.
        neg.mark_failed("x", 3000);
        neg.mark_failed("x", 3100);
        assert_eq!(neg.len(), 1);
        assert!(neg.is_negative("x", 3399));
    }

    #[test]
    fn stale_generation_still_caches_icon() {
        // Fix-6 A: extraction result is cached unconditionally, even
        // when the query generation moved on; only invalidate gates.
        assert!(icon_cache_allowed(1, 99));
        assert!(icon_cache_allowed(99, 99));
        assert!(icon_invalidate_allowed(7, 7, true));
        assert!(!icon_invalidate_allowed(7, 8, true));
        assert!(!icon_invalidate_allowed(7, 7, false));
    }
}

/// Convert raw BGRA rows (fix-7 icon conversion, pure/testable):
/// handles stride padding, bottom-up flip, alpha sanitize
/// (all-zero alpha => opaque 255) and premultiplication.
/// Returns None on blank/invalid input.
pub fn convert_bgra_rows(src: &[u8], stride: usize, w: usize, h: usize, top_down: bool) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || stride < w * 4 { return None; }
    if src.len() < stride * (h - 1) + w * 4 { return None; }
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = if top_down { y } else { h - 1 - y };
        out[y*w*4..(y+1)*w*4].copy_from_slice(&src[sy*stride..sy*stride + w*4]);
    }
    if out.iter().all(|&v| v == 0) { return None; }
    let any_alpha = out.iter().skip(3).step_by(4).any(|&a| a != 0);
    if !any_alpha {
        for a in out.iter_mut().skip(3).step_by(4) { *a = 255; }
    } else {
        for px in out.chunks_exact_mut(4) {
            let a = px[3] as u32;
            if a < 255 {
                px[0] = (px[0] as u32 * a / 255) as u8;
                px[1] = (px[1] as u32 * a / 255) as u8;
                px[2] = (px[2] as u32 * a / 255) as u8;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod convert_tests {
    use super::convert_bgra_rows;
    #[test]
    fn stride_flip_alpha_premultiply() {
        // 2x2, stride 12 (4 pad), bottom-up, alpha all zero -> opaque
        let src = vec![10,20,30,0, 40,50,60,0, 99,99,99,99,
                       70,80,90,0, 100,110,120,0, 99,99,99,99];
        let out = convert_bgra_rows(&src, 12, 2, 2, false).unwrap();
        assert_eq!(&out[0..4], &[70,80,90,255]); // flipped top row
        assert_eq!(&out[8..12], &[10,20,30,255]);
        // premultiply: a=128 halves rgb
        let src2 = vec![200,100,50,128];
        let out2 = convert_bgra_rows(&src2, 4, 1, 1, true).unwrap();
        assert_eq!(out2, vec![100,50,25,128]);
        assert!(convert_bgra_rows(&[0;16], 8, 2, 2, true).is_none()); // blank
        assert!(convert_bgra_rows(&[1;4], 4, 2, 2, true).is_none()); // short
    }
}
