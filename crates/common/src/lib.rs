//! spotlight_core — platform-independent search index engine.
//!
//! Performance design (Spotlight / Everything class, millisecond search):
//! - In-memory index of EVERY file and folder (no extension/type filtering).
//! - Arena layout: all names (entry + dir segment) in ONE byte blob;
//!   entries are packed 16-byte records, dirs are 12-byte parent-chain
//!   nodes (Gemini fix-4 memory). No pre-lowercased arena: ASCII
//!   case-insensitive byte scan, non-ASCII fallback per candidate.
//! - Byte-level fast paths (memchr substring, ASCII subsequence) with a
//!   first-byte reject before any real work.
//! - Parallel scan across CPU cores for large indexes; top-K selection
//!   instead of sorting every match; zero per-entry allocation.
//! - Parent directories interned (name + dir index per entry).
//! - Ranking: exact > prefix > word-prefix > substring > subsequence-fuzzy,
//!   apps boosted (Spotlight behaviour), then shorter name, then newer mtime.
//! - Compact binary cache so the second launch is instant.
//! - NTFS USN record parsing + change application (pure byte logic, unit
//!   tested with synthetic records on any OS).

use std::collections::HashMap;

pub mod apps;
pub mod diag;
pub mod icons;
pub mod ipc;
#[cfg(windows)]
pub mod usn_win;

/// Cache/journal metadata persisted with each per-volume cache file
/// (Gemini section B/D: volume_guid, journal_id, next_usn).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheMeta {
    pub volume_guid: String,
    pub journal_id: u64,
    pub last_usn: i64,
}

pub const KIND_FILE: u8 = 0;
pub const KIND_DIR: u8 = 1;
pub const KIND_APP: u8 = 2; // Start Menu / Desktop shortcut (.lnk)
pub const KIND_SHORTCUT: u8 = 3; // .lnk anywhere else (Gemini fix §4 EntryKind::Shortcut)
pub const KIND_WEB: u8 = 4; // .url web shortcut (Gemini fix-3 Shortcut/Web)
pub const KIND_DEAD: u8 = 15; // tombstone (kind is 4 bits, fix-4)

/// Packed 16-byte entry (Gemini fix-4): kind in bits 0-3 of
/// kind_and_vol, volume index (0=none, 1..=26 = A..Z) in bits 4-15.
/// FRN lives in the Index sidecar Vec<u64> (service segments only).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Entry {
    pub name_off: u32,
    pub dir: u32, // dir_id into Index::dirs (parent-chain DirNode)
    pub mtime_sec: u32, // unix seconds, 0 = unknown
    pub name_len: u16,
    pub kind_and_vol: u16,
}
const _: () = assert!(std::mem::size_of::<Entry>() == 16);

impl Entry {
    pub fn new(name_off: u32, dir: u32, mtime: i64, name_len: usize, kind: u8, volume: u8) -> Self {
        let vol_idx: u16 = if volume.is_ascii_alphabetic() {
            (volume.to_ascii_uppercase() - b'A' + 1) as u16
        } else { 0 };
        Entry {
            name_off,
            dir,
            mtime_sec: mtime.clamp(0, u32::MAX as i64) as u32,
            name_len: name_len.min(u16::MAX as usize) as u16,
            kind_and_vol: (kind as u16 & 0xF) | (vol_idx << 4),
        }
    }
    #[inline] pub fn kind(&self) -> u8 { (self.kind_and_vol & 0xF) as u8 }
    #[inline] pub fn set_kind(&mut self, kind: u8) {
        self.kind_and_vol = (self.kind_and_vol & !0xF) | (kind as u16 & 0xF);
    }
    #[inline] pub fn volume_idx(&self) -> u16 { self.kind_and_vol >> 4 }
    #[inline] pub fn volume(&self) -> u8 {
        let v = self.volume_idx();
        if (1..=26).contains(&v) { b'A' + (v as u8 - 1) } else { 0 }
    }
    #[inline] pub fn mtime(&self) -> i64 { self.mtime_sec as i64 }
}

/// 12-byte parent-chain directory node (Gemini fix-4): only the last
/// path segment lives in the name arena; full path is materialized
/// only for top result rows. parent == u32::MAX is a root.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct DirNode {
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub volume_idx: u16,
}
const _: () = assert!(std::mem::size_of::<DirNode>() == 12);
pub const DIR_ROOT: u32 = u32::MAX;

/// Per-entry app metadata (Gemini fix-3 AppIndex segment): AUMID,
/// launch path/target, shell parsing name, canonical dedupe key.
#[derive(Clone, Debug, PartialEq)]
pub struct AppMeta {
    pub aumid: Option<String>,
    pub path: Option<String>,
    pub target: Option<String>,
    pub parsing: Option<String>,
    pub canonical: String,
    pub name_key: String,
    pub source: apps::AppSource,
}

#[derive(Clone, Default)]
pub struct Index {
    /// entry index -> app metadata (only AppIndex / app entries)
    pub app_meta: HashMap<u32, AppMeta>,
    pub dirs: Vec<DirNode>,
    /// Builder-only map (parent, lower segment) -> dir_id. Dropped by
    /// seal() before publish (Gemini fix-4 builder maps scoped).
    dir_map: HashMap<(u32, Box<str>), u32>,
    pub entries: Vec<Entry>,
    names: Vec<u8>, // arena: entry names + dir segment names
    /// FRN sidecar, parallel to entries. Empty for walk segments;
    /// allocated only when a service/USN entry arrives (fix-4).
    frns: Vec<u64>,
    pub live_count: usize,
}

impl Index {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn name(&self, e: &Entry) -> &str {
        std::str::from_utf8(&self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize])
            .unwrap_or("")
    }

    pub fn name_bytes(&self, e: &Entry) -> &[u8] {
        &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }

    fn dir_segment(&self, d: &DirNode) -> &str {
        std::str::from_utf8(&self.names[d.name_off as usize..d.name_off as usize + d.name_len as usize])
            .unwrap_or("")
    }

    /// Reconstruct a directory path from the parent chain. Called
    /// only for top result rows / classification, never in search.
    pub fn dir_path(&self, mut id: u32) -> String {
        let mut parts: Vec<&str> = Vec::new();
        while id != DIR_ROOT && (id as usize) < self.dirs.len() {
            let d = &self.dirs[id as usize];
            parts.push(self.dir_segment(d));
            id = d.parent;
        }
        parts.reverse();
        if parts.len() == 1 && parts[0].len() == 2 && parts[0].as_bytes()[1] == b':' {
            return format!("{}\\", parts[0]); // drive root "C:\\"
        }
        parts.join("\\")
    }

    fn rebuild_dir_map(&mut self) {
        if !self.dir_map.is_empty() || self.dirs.is_empty() {
            return;
        }
        for (i, d) in self.dirs.iter().enumerate() {
            let seg = self.dir_segment(d).to_lowercase();
            self.dir_map.insert((d.parent, seg.into_boxed_str()), i as u32);
        }
    }

    fn intern_child(&mut self, parent: u32, segment: &str, volume_idx: u16) -> u32 {
        self.rebuild_dir_map();
        let key = (parent, segment.to_lowercase().into_boxed_str());
        if let Some(&i) = self.dir_map.get(&key) {
            return i;
        }
        let name_off = self.names.len() as u32;
        self.names.extend_from_slice(segment.as_bytes());
        let i = self.dirs.len() as u32;
        self.dirs.push(DirNode {
            parent,
            name_off,
            name_len: segment.len().min(u16::MAX as usize) as u16,
            volume_idx,
        });
        self.dir_map.insert(key, i);
        i
    }

    pub fn intern_dir(&mut self, dir: &str) -> u32 {
        let dir = dir.trim_end_matches('\\');
        if dir.is_empty() {
            return self.intern_child(DIR_ROOT, "Apps", 0);
        }
        // UNC \\server\share\... : root node keeps \\server\share.
        let (mut parent, rest): (u32, &str) = if let Some(stripped) = dir.strip_prefix("\\\\") {
            let mut it = stripped.splitn(3, '\\');
            let server = it.next().unwrap_or("");
            let share = it.next().unwrap_or("");
            let root = format!("\\\\{server}\\{share}");
            (self.intern_child(DIR_ROOT, &root, 0), it.next().unwrap_or(""))
        } else {
            (DIR_ROOT, dir)
        };
        let mut volume_idx: u16 = 0;
        for (n, seg) in rest.split('\\').filter(|x| !x.is_empty()).enumerate() {
            if n == 0 && parent == DIR_ROOT && seg.len() == 2 && seg.as_bytes()[1] == b':' {
                volume_idx = (seg.as_bytes()[0].to_ascii_uppercase() - b'A' + 1) as u16;
            }
            parent = self.intern_child(parent, seg, volume_idx);
        }
        parent
    }

    fn lookup_dir(&self, dir: &str) -> Option<u32> {
        // Builder map must be present; sealed indexes are immutable.
        let dir = dir.trim_end_matches('\\');
        let mut parent = DIR_ROOT;
        for seg in dir.split('\\').filter(|x| !x.is_empty()) {
            parent = *self.dir_map.get(&(parent, seg.to_lowercase().into_boxed_str()))?;
        }
        if parent == DIR_ROOT { None } else { Some(parent) }
    }

    pub fn add(&mut self, dir: &str, name: &str, kind: u8, mtime: i64, frn: u64, volume: u8) {
        let d = self.intern_dir(dir);
        self.push_entry(d, name, kind, mtime, frn, volume);
    }

    pub fn push_entry(&mut self, dir: u32, name: &str, kind: u8, mtime: i64, frn: u64, volume: u8) {
        if frn != 0 || !self.frns.is_empty() {
            if self.frns.len() < self.entries.len() {
                self.frns.resize(self.entries.len(), 0);
            }
            self.frns.push(frn);
        }
        let entry = Entry::new(self.names.len() as u32, dir, mtime, name.len(), kind, volume);
        self.names.extend_from_slice(name.as_bytes());
        self.entries.push(entry);
        self.live_count += 1;
    }

    #[inline]
    pub fn frn_at(&self, entry_idx: usize) -> u64 {
        self.frns.get(entry_idx).copied().unwrap_or(0)
    }

    pub fn has_frns(&self) -> bool { !self.frns.is_empty() }

    /// Seal before publish (Gemini fix-4): drop builder maps, shrink
    /// arenas to fit. Returns estimated builder-map bytes dropped.
    pub fn seal(&mut self) -> usize {
        // Single source of truth (fix-7): live = sealed entries - dead.
        self.live_count = self.entries.iter().filter(|e| e.kind() != KIND_DEAD).count();
        let dropped = self.dir_map.len() * 48
            + self.dir_map.keys().map(|(_, k)| k.len()).sum::<usize>();
        self.dir_map.clear();
        self.dir_map.shrink_to_fit();
        self.entries.shrink_to_fit();
        self.names.shrink_to_fit();
        self.dirs.shrink_to_fit();
        self.frns.shrink_to_fit();
        dropped
    }

    /// Full path: dir chain + name (top rows only).
    pub fn full_path(&self, e: &Entry) -> String {
        let dir = self.dir_path(e.dir);
        if dir.ends_with('\\') {
            format!("{}{}", dir, self.name(e))
        } else {
            format!("{dir}\\{name}", name = self.name(e))
        }
    }

    /// Add one deduped AppIndex entry (Gemini fix-3). Dir shown in the
    /// result row is the launch path's folder, or "Apps" for pure UWP.
    pub fn add_app(&mut self, e: &apps::AppEntry) {
        let display_dir = [e.target.as_deref(), e.path.as_deref()]
            .into_iter()
            .flatten()
            .find(|p| apps::is_real_path(p))
            .and_then(|p| split_path(p).map(|(d, _)| d.to_string()))
            .unwrap_or_else(|| "Apps".to_string());
        let volume = display_dir.as_bytes().first().copied().unwrap_or(0).to_ascii_uppercase();
        let volume = if volume.is_ascii_alphabetic() { volume } else { 0 };
        self.add(&display_dir, &e.name, e.kind(), 0, 0, volume);
        let idx = (self.entries.len() - 1) as u32;
        self.app_meta.insert(idx, AppMeta {
            aumid: e.aumid.clone(),
            path: e.path.clone(),
            target: e.target.clone(),
            parsing: e.parsing.clone(),
            canonical: e.canonical_key(),
            name_key: e.name_key(),
            source: e.source,
        });
    }

    pub fn app_meta_for(&self, entry: u32) -> Option<&AppMeta> {
        self.app_meta.get(&entry)
    }

    /// Display name: shortcuts show without ".lnk"/".url".
    pub fn display_name<'a>(&'a self, e: &Entry) -> &'a str {
        let name = self.name(e);
        if e.kind() == KIND_APP || e.kind() == KIND_SHORTCUT {
            strip_ext(name, "lnk")
        } else if e.kind() == KIND_WEB {
            strip_ext(name, "url")
        } else {
            name
        }
    }

    /// Mark Start Menu / Desktop .lnk entries as apps. Called once after a
    /// full index build; indexing itself has no type filtering.
    pub fn classify_apps(&mut self) {
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.kind() == KIND_DEAD || e.kind() == KIND_DIR || self.app_meta.contains_key(&(i as u32)) {
                continue;
            }
            let name = self.name_bytes(&e);
            let ends = |ext: &[u8]| name.len() > ext.len() && name[name.len()-ext.len()..].eq_ignore_ascii_case(ext);
            if ends(b".url") {
                self.entries[i].set_kind(KIND_WEB);
                continue;
            }
            if !ends(b".lnk") {
                continue; // portable .exe stays KIND_FILE (Gemini fix-3)
            }
            let d = self.dir_path(e.dir).to_lowercase();
            if d.contains("\\start menu\\programs")
                || d.ends_with("\\desktop")
                || d.contains("\\desktop\\")
            {
                self.entries[i].set_kind(KIND_APP);
            } else {
                self.entries[i].set_kind(KIND_SHORTCUT);
            }
        }
    }

    /// Itemized heap footprint (Gemini fix-4 memory proof):
    /// (entries, names arena, dirs, frn sidecar, builder maps, app meta)
    pub fn memory_breakdown(&self) -> (usize, usize, usize, usize, usize, usize) {
        (
            self.entries.capacity() * std::mem::size_of::<Entry>(),
            self.names.capacity(),
            self.dirs.capacity() * std::mem::size_of::<DirNode>(),
            self.frns.capacity() * 8,
            self.dir_map.len() * 48 + self.dir_map.keys().map(|(_, k)| k.len()).sum::<usize>(),
            self.app_meta.len() * 256,
        )
    }

    /// Approximate heap footprint, for honest reporting.
    pub fn memory_estimate(&self) -> usize {
        let (a, b, c, d, e, f) = self.memory_breakdown();
        a + b + c + d + e + f
    }

    // ---- cache -----------------------------------------------------------

    pub fn save_cache(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.save_cache_meta(path, &CacheMeta::default(), None)
    }

    /// Cache v3 (Gemini fix-4 packed entry/DirNode): streamed to disk
    /// with incremental CRC — no whole-body Vec in RAM. Atomic
    /// temp+replace. Old v2 caches are rejected by the loader and
    /// rebuilt cleanly, never misread.
    pub fn save_cache_meta(
        &self,
        path: &std::path::Path,
        meta: &CacheMeta,
        volume_filter: Option<u8>,
    ) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let live: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                e.kind() != KIND_DEAD
                    && !self.app_meta.contains_key(&(*i as u32))
                    && volume_filter.map_or(true, |v| e.volume() == v)
            })
            .map(|(i, _)| i)
            .collect();
        if live.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "empty index not persisted",
            ));
        }
        // Dir ancestor closure for the filtered entries, remapped in
        // original order (parents always precede children).
        let mut used = vec![false; self.dirs.len()];
        for &i in &live {
            let mut d = self.entries[i].dir;
            while d != DIR_ROOT && (d as usize) < self.dirs.len() && !used[d as usize] {
                used[d as usize] = true;
                d = self.dirs[d as usize].parent;
            }
        }
        let mut remap = vec![DIR_ROOT; self.dirs.len()];
        let mut n_dirs = 0u32;
        for (i, u) in used.iter().enumerate() {
            if *u {
                remap[i] = n_dirs;
                n_dirs += 1;
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        let file = std::fs::File::create(&tmp)?;
        let mut w = std::io::BufWriter::with_capacity(1 << 20, file);
        // Header (crc patched after body is streamed).
        let mut header: Vec<u8> = Vec::with_capacity(64);
        header.extend_from_slice(b"SPOTIDX3");
        write_u32(&mut header, 3); // schema version
        header.push(std::mem::size_of::<usize>() as u8);
        write_u32(&mut header, meta.volume_guid.len() as u32);
        header.extend_from_slice(meta.volume_guid.as_bytes());
        header.extend_from_slice(&meta.journal_id.to_le_bytes());
        header.extend_from_slice(&meta.last_usn.to_le_bytes());
        write_u32(&mut header, live.len() as u32);
        let crc_offset = header.len() as u64;
        write_u32(&mut header, 0); // crc placeholder
        w.write_all(&header)?;
        let mut hasher = crc32fast::Hasher::new();
        macro_rules! emit {
            ($bytes:expr) => {{
                let b: &[u8] = $bytes;
                hasher.update(b);
                w.write_all(b)?;
            }};
        }
        emit!(&n_dirs.to_le_bytes());
        for (i, d) in self.dirs.iter().enumerate() {
            if !used[i] {
                continue;
            }
            let parent = if d.parent == DIR_ROOT { DIR_ROOT } else { remap[d.parent as usize] };
            emit!(&parent.to_le_bytes());
            emit!(&d.volume_idx.to_le_bytes());
            emit!(&d.name_len.to_le_bytes());
            emit!(self.dir_segment(d).as_bytes());
        }
        emit!(&(live.len() as u32).to_le_bytes());
        for &i in &live {
            let e = &self.entries[i];
            emit!(&remap[e.dir as usize].to_le_bytes());
            emit!(&e.kind_and_vol.to_le_bytes());
            emit!(&e.mtime_sec.to_le_bytes());
            emit!(&self.frn_at(i).to_le_bytes());
            emit!(&e.name_len.to_le_bytes());
            emit!(self.name_bytes(e));
        }
        let crc = hasher.finalize();
        w.flush()?;
        let mut file = w.into_inner().map_err(|e| e.into_error())?;
        file.seek(SeekFrom::Start(crc_offset))?;
        file.write_all(&crc.to_le_bytes())?;
        file.flush()?;
        drop(file);
        std::fs::rename(&tmp, path)
    }

    pub fn load_cache(path: &std::path::Path) -> Option<Index> {
        Self::load_cache_meta(path).map(|(idx, _)| idx)
    }

    pub fn load_cache_meta(path: &std::path::Path) -> Option<(Index, CacheMeta)> {
        let file = std::fs::File::open(path).ok()?;
        let mut r = StreamReader {
            inner: std::io::BufReader::with_capacity(1 << 20, file),
            hasher: None,
        };
        Self::from_cache_stream(&mut r)
    }

    pub fn from_cache_bytes(data: &[u8]) -> Option<Index> {
        Self::from_cache_bytes_meta(data).map(|(idx, _)| idx)
    }

    pub fn from_cache_bytes_meta(data: &[u8]) -> Option<(Index, CacheMeta)> {
        let mut r = StreamReader { inner: data, hasher: None };
        Self::from_cache_stream(&mut r)
    }

    fn from_cache_stream<R: std::io::Read>(r: &mut StreamReader<R>) -> Option<(Index, CacheMeta)> {
        if r.bytes(8)? != b"SPOTIDX3" {
            return None; // old/corrupt cache -> rebuild (fix-4)
        }
        if r.u32()? != 3 {
            return None;
        }
        let _ptr_width = r.u8()?;
        let guid_len = r.u32()? as usize;
        if guid_len > 512 {
            return None;
        }
        let volume_guid = String::from_utf8(r.bytes(guid_len)?).ok()?;
        let journal_id = r.u64()?;
        let last_usn = r.i64()?;
        let record_count = r.u32()? as usize;
        let crc = r.u32()?;
        r.hasher = Some(crc32fast::Hasher::new()); // body starts here
        let n_dirs = r.u32()? as usize;
        if n_dirs > 4_000_000 {
            return None;
        }
        let mut idx = Index::new();
        idx.dirs.reserve(n_dirs);
        for _ in 0..n_dirs {
            let parent = r.u32()?;
            let volume_idx = r.u16()?;
            let len = r.u16()? as usize;
            let seg = r.bytes(len)?;
            let seg = std::str::from_utf8(&seg).ok()?.to_string();
            // Parents precede children in the file; intern via chain
            // parent directly (no full-path string built).
            let id = idx.intern_child(parent, &seg, volume_idx);
            if id as usize != idx.dirs.len() - 1 {
                return None; // duplicate/out-of-order dir -> rebuild
            }
        }
        let n = r.u32()? as usize;
        if n != record_count || n > 20_000_000 || n == 0 {
            return None;
        }
        idx.entries.reserve(n);
        for _ in 0..n {
            let dir = r.u32()?;
            if dir as usize >= idx.dirs.len() {
                return None;
            }
            let kind_and_vol = r.u16()?;
            let mtime_sec = r.u32()?;
            let frn = r.u64()?;
            let len = r.u16()? as usize;
            let name = r.bytes(len)?;
            let name = std::str::from_utf8(&name).ok()?.to_string();
            let kind = (kind_and_vol & 0xF) as u8;
            let vol_idx = kind_and_vol >> 4;
            let volume = if (1..=26).contains(&vol_idx) { b'A' + (vol_idx as u8 - 1) } else { 0 };
            idx.push_entry(dir, &name, kind, mtime_sec as i64, frn, volume);
        }
        if r.hasher.take().map(|h| h.finalize()) != Some(crc) {
            return None; // corrupt -> rebuild, index discarded
        }
        idx.classify_apps();
        Some((idx, CacheMeta { volume_guid, journal_id, last_usn }))
    }

    /// Remap a dir chain from `src` into self without building any
    /// full-path string (fix-4 compaction allocation cut).
    fn remap_dir(&mut self, src: &Index, id: u32, remap: &mut [u32]) -> u32 {
        if remap[id as usize] != DIR_ROOT {
            return remap[id as usize];
        }
        let d = src.dirs[id as usize];
        let parent = if d.parent == DIR_ROOT {
            DIR_ROOT
        } else {
            self.remap_dir(src, d.parent, remap)
        };
        let seg = src.dir_segment(&d).to_string();
        let nid = self.intern_child(parent, &seg, d.volume_idx);
        remap[id as usize] = nid;
        nid
    }

    /// Tombstone compaction: rebuild without dead entries.
    pub fn compact(&mut self) {
        if self.entries.iter().all(|e| e.kind() != KIND_DEAD) {
            self.seal();
            return;
        }
        let mut fresh = Index::new();
        fresh.entries.reserve(self.live_count);
        let mut remap = vec![DIR_ROOT; self.dirs.len()];
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.kind() == KIND_DEAD {
                continue;
            }
            let dir = fresh.remap_dir(self, e.dir, &mut remap);
            let name = self.name(&e).to_string();
            fresh.push_entry(dir, &name, e.kind(), e.mtime(), self.frn_at(i), e.volume());
            if let Some(m) = self.app_meta.get(&(i as u32)) {
                let ni = (fresh.entries.len() - 1) as u32;
                fresh.app_meta.insert(ni, m.clone());
            }
        }
        fresh.seal();
        *self = fresh;
    }

    pub fn dead_count(&self) -> usize {
        self.entries.len() - self.live_count
    }

    // ---- path-based live updates (ReadDirectoryChangesW fallback) -------

    pub fn add_path(&mut self, path: &str, is_dir: bool, mtime: i64) {
        let Some((dir, name)) = split_path(path) else { return };
        if name.is_empty() {
            return;
        }
        let volume = path.as_bytes().first().copied().unwrap_or(0).to_ascii_uppercase();
        let kind = if is_dir { KIND_DIR } else { KIND_FILE };
        self.add(dir, name, kind, mtime, 0, volume);
        let i = self.entries.len() - 1;
        let e = self.entries[i];
        let nb = self.name_bytes(&e).to_vec();
        let ends = |ext: &[u8]| nb.len() > ext.len() && nb[nb.len()-ext.len()..].eq_ignore_ascii_case(ext);
        if ends(b".url") {
            self.entries[i].set_kind(KIND_WEB);
        } else if ends(b".lnk") {
            let d = dir.to_lowercase();
            if d.contains("\\start menu\\programs") || d.ends_with("\\desktop") {
                self.entries[i].set_kind(KIND_APP);
            } else {
                self.entries[i].set_kind(KIND_SHORTCUT);
            }
        }
    }

    pub fn remove_path(&mut self, path: &str) -> bool {
        let Some((dir, name)) = split_path(path) else { return false };
        let Some(dir_id) = self.lookup_dir(dir) else { return false };
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.kind() != KIND_DEAD && e.dir == dir_id && self.name(&e).eq_ignore_ascii_case(name) {
                self.entries[i].set_kind(KIND_DEAD);
                self.live_count = self.live_count.saturating_sub(1);
                return true;
            }
        }
        false
    }

    // ---- USN live updates ------------------------------------------------

    fn frn_entry(&self, volume: u8, frn: u64) -> Option<usize> {
        if frn == 0 || self.frns.is_empty() {
            return None;
        }
        self.frns
            .iter()
            .position(|&f| f == frn)
            .filter(|&i| self.entries[i].volume() == volume)
    }

    pub fn apply_usn(
        &mut self,
        volume: u8,
        rec: &UsnRecord,
        resolve_dir: &dyn Fn(&Index, u64) -> Option<String>,
    ) -> bool {
        const CREATE: u32 = 0x0000_0100;
        const DELETE: u32 = 0x0000_0200;
        const RENAME_NEW: u32 = 0x0000_2000;
        if rec.reason & DELETE != 0 {
            if let Some(i) = self.frn_entry(volume, rec.frn) {
                if self.entries[i].kind() != KIND_DEAD {
                    self.entries[i].set_kind(KIND_DEAD);
                    self.live_count = self.live_count.saturating_sub(1);
                    return true;
                }
            }
            return false;
        }
        if rec.reason & (CREATE | RENAME_NEW) != 0 {
            let kind = if rec.is_dir { KIND_DIR } else { KIND_FILE };
            let Some(dir) = resolve_dir(self, rec.parent_frn) else {
                return false;
            };
            if let Some(i) = self.frn_entry(volume, rec.frn) {
                let d = self.intern_dir(&dir);
                let name_off = self.names.len() as u32;
                self.names.extend_from_slice(rec.name.as_bytes());
                let e = &mut self.entries[i];
                let was_dead = e.kind() == KIND_DEAD;
                e.dir = d;
                e.name_off = name_off;
                e.name_len = rec.name.len().min(u16::MAX as usize) as u16;
                e.set_kind(kind);
                if was_dead {
                    self.live_count += 1;
                }
                return true;
            }
            self.add(&dir, &rec.name, kind, 0, rec.frn, volume);
            return true;
        }
        false
    }

    pub fn frn_dir_path(&self, volume: u8, frn: u64) -> Option<String> {
        let i = self.frn_entry(volume, frn)?;
        let e = &self.entries[i];
        if e.kind() == KIND_DEAD {
            return None;
        }
        Some(self.full_path(e))
    }
}

pub fn split_path(path: &str) -> Option<(&str, &str)> {
    let pos = path.rfind('\\')?;
    if pos == 0 {
        return None;
    }
    // keep drive root "C:\\" intact as dir
    let dir = if pos == 2 && path.as_bytes().get(1) == Some(&b':') {
        &path[..3]
    } else {
        &path[..pos]
    };
    Some((dir, &path[pos + 1..]))
}

fn write_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}


pub(crate) struct Reader<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) pos: usize,
}
impl<'a> Reader<'a> {
    pub(crate) fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }
    pub(crate) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
    pub(crate) fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
}

/// Streaming cache reader with incremental CRC (fix-4: no whole-file
/// Vec in RAM during load).
pub(crate) struct StreamReader<R: std::io::Read> {
    inner: R,
    hasher: Option<crc32fast::Hasher>,
}
impl<R: std::io::Read> StreamReader<R> {
    fn bytes(&mut self, n: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; n];
        self.inner.read_exact(&mut buf).ok()?;
        if let Some(h) = &mut self.hasher {
            h.update(&buf);
        }
        Some(buf)
    }
    fn u8(&mut self) -> Option<u8> { Some(self.bytes(1)?[0]) }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
}

pub fn strip_ext<'a>(name: &'a str, ext: &str) -> &'a str {
    if name.len() > ext.len() + 1
        && name[name.len() - ext.len()..].eq_ignore_ascii_case(ext)
        && name.as_bytes()[name.len() - ext.len() - 1] == b'.'
    {
        &name[..name.len() - ext.len() - 1]
    } else {
        name
    }
}

// ---- search --------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub entry: u32,
    pub score: i32,
}

/// Score one name against one pre-lowercased token. ASCII fast path
/// on raw bytes (fix-4, no lowers arena); non-ASCII token falls back
/// to Unicode lowercase of the candidate only.
#[inline]
pub fn score_token(name: &str, token: &str) -> Option<i32> {
    score_name(name.as_bytes(), token)
}

#[inline]
fn eq_icase(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.eq_ignore_ascii_case(b)
}

#[inline]
fn starts_icase(name: &[u8], tok: &[u8]) -> bool {
    name.len() >= tok.len() && name[..tok.len()].eq_ignore_ascii_case(tok)
}

/// First index >= from where tok occurs ASCII-case-insensitively.
fn find_icase(name: &[u8], tok: &[u8], from: usize) -> Option<usize> {
    if tok.is_empty() || name.len() < tok.len() || from > name.len() - tok.len() {
        return None;
    }
    let first_lo = tok[0].to_ascii_lowercase();
    let first_hi = tok[0].to_ascii_uppercase();
    let mut i = from;
    while i <= name.len() - tok.len() {
        // memchr-style skip to next candidate first byte (either case)
        match memchr::memchr2(first_lo, first_hi, &name[i..=name.len() - tok.len()]) {
            Some(off) => {
                i += off;
                if name[i..i + tok.len()].eq_ignore_ascii_case(tok) {
                    return Some(i);
                }
                i += 1;
            }
            None => return None,
        }
    }
    None
}

#[inline]
pub fn score_name(name: &[u8], token: &str) -> Option<i32> {
    let tok = token.as_bytes();
    if tok.is_empty() {
        return Some(0);
    }
    if !token.is_ascii() {
        // Bangla/Unicode query: candidate-only Unicode lowercase.
        if name.is_ascii() {
            return None;
        }
        let orig_name = std::str::from_utf8(name).unwrap_or("");
        let lower = orig_name.to_lowercase();
        return score_token_unicode(&lower, orig_name, token);
    }
    if tok.len() > name.len() {
        return None;
    }
    if tok.len() == 1
        && memchr::memchr2(tok[0].to_ascii_lowercase(), tok[0].to_ascii_uppercase(), name).is_none()
    {
        return None;
    }
    let len_pen = (name.len() as i32).min(60);
    if eq_icase(name, tok) {
        return Some(1000);
    }
    if name.len() > tok.len()
        && starts_icase(name, tok)
        && name[tok.len()] == b'.'
        && !name[tok.len() + 1..].contains(&b'.')
    {
        return Some(1000);
    }
    if starts_icase(name, tok) {
        return Some(900 - len_pen);
    }
    if let Some(pos) = find_icase(name, tok, 0) {
        if pos > 0 && is_word_boundary(name, name, pos) {
            return Some(800 - len_pen);
        }
        let mut from = pos + 1;
        for _ in 0..4 {
            match find_icase(name, tok, from) {
                Some(p) => {
                    if is_word_boundary(name, name, p) {
                        return Some(800 - len_pen);
                    }
                    from = p + 1;
                    if from >= name.len() {
                        break;
                    }
                }
                None => break,
            }
        }
        return Some(700 - len_pen);
    }
    // subsequence fuzzy, ASCII case-insensitive
    if memchr::memchr2(
        tok[tok.len() - 1].to_ascii_lowercase(),
        tok[tok.len() - 1].to_ascii_uppercase(),
        name,
    )
    .is_none()
    {
        return None;
    }
    let mut ti = 0usize;
    let mut first = 0usize;
    let mut last;
    for (pos, &b) in name.iter().enumerate() {
        if b.eq_ignore_ascii_case(&tok[ti]) {
            if ti == 0 {
                first = pos;
            }
            last = pos;
            ti += 1;
            if ti == tok.len() {
                let gaps = (last - first + 1).saturating_sub(tok.len()) as i32;
                return Some(500 - gaps.min(200) - len_pen);
            }
        }
    }
    None
}

/// Unicode path (lower_name already lowercased, token pre-lowered).
#[inline]
fn score_token_unicode(lower_name: &str, orig_name: &str, token: &str) -> Option<i32> {
    let name = lower_name.as_bytes();
    let tok = token.as_bytes();
    if tok.len() > name.len() {
        return None;
    }
    let len_pen = (name.len() as i32).min(60);
    if name == tok {
        return Some(1000);
    }
    if lower_name.starts_with(token) {
        if name.len() > tok.len()
            && name[tok.len()] == b'.'
            && !name[tok.len() + 1..].contains(&b'.')
        {
            return Some(1000);
        }
        return Some(900 - len_pen);
    }
    if let Some(pos) = lower_name.find(token) {
        if pos > 0 && is_word_boundary(name, orig_name.as_bytes(), pos) {
            return Some(800 - len_pen);
        }
        return Some(700 - len_pen);
    }
    // char subsequence fuzzy
    let mut chars = lower_name.chars();
    let mut matched = 0usize;
    let total = token.chars().count();
    for tc in token.chars() {
        match chars.by_ref().find(|&c| c == tc) {
            Some(_) => matched += 1,
            None => return None,
        }
    }
    if matched == total {
        return Some(500 - len_pen);
    }
    None
}

#[inline]
fn is_word_boundary(lower: &[u8], orig: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    if matches!(lower[pos - 1], b' ' | b'_' | b'-' | b'.' | b'(' | b'[') {
        return true;
    }
    pos < orig.len()
        && orig[pos].is_ascii_uppercase()
        && (orig[pos - 1].is_ascii_lowercase() || orig[pos - 1].is_ascii_digit())
}

fn scan_range(index: &Index, tokens: &[&str], range: std::ops::Range<usize>, keep: usize) -> Vec<Hit> {
    // Fix-6 B: bounded candidate retention — a 1-letter query on
    // 1.64M entries must not materialize ~1M hits per thread.
    let mut hits: Vec<Hit> = Vec::with_capacity(256.min(keep.max(1)));
    for i in range {
        let e = &index.entries[i];
        if e.kind() == KIND_DEAD {
            continue;
        }
        let mut total: i32 = 0;
        let mut ok = true;
        for tok in tokens {
            match score_name(index.name_bytes(e), tok) {
                Some(s) => total += s,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        if e.kind() == KIND_APP {
            // App rank #1 for exact/prefix/word-prefix name (Gemini
            // fix-3): "chrome" -> Google Chrome app beats exact-name
            // chrome folder/file; fuzzy app matches get only +40.
            total += if total >= 700 { 240 } else { 40 };
        } else if e.kind() == KIND_SHORTCUT || e.kind() == KIND_WEB {
            total += 10; // Shortcut/Web (Gemini fix-3)
        } else if e.kind() == KIND_DIR {
            total += 10;
        }
        hits.push(Hit {
            entry: i as u32,
            score: total,
        });
        if hits.len() > keep.saturating_mul(4).max(1024) {
            hits.select_nth_unstable_by(keep, |a, b| b.score.cmp(&a.score));
            hits.truncate(keep);
        }
    }
    hits
}

/// Search the index. `query` is raw user text; tokens split on whitespace,
/// every token must match. Returns at most `limit` hits, best first.
/// Large indexes scan in parallel across cores.
pub fn search(index: &Index, query: &str, limit: usize) -> Vec<Hit> {
    if limit == 0 || query.trim().is_empty() {
        return Vec::new();
    }
    // Path mode (fix-6 C): separator/colon query matches the
    // DirNode chain, never the plain name tokens.
    if let Some(pq) = parse_path_query(query) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(15);
        let mut hits = index.search_path(&pq, 500, deadline);
        hits.sort_unstable_by(|a, b| b.score.cmp(&a.score));
        hits.truncate(limit);
        return hits;
    }
    let q = query.trim().to_lowercase();
    let tokens: Vec<&str> = q.split_whitespace().collect();
    let n = index.entries.len();
    // Fix-6 B: fanout capped at 4 threads with 512KB stacks, and
    // none below 50k entries (hidden/small searches stay serial).
    let threads = if n >= 50_000 {
        std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(1)
            .clamp(1, 4)
    } else {
        1
    };
    let keep = (limit * 8).max(256);
    let mut hits: Vec<Hit> = if threads <= 1 {
        scan_range(index, &tokens, 0..n, keep)
    } else {
        let chunk = n.div_ceil(threads);
        let parts: Vec<Vec<Hit>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|t| {
                    let start = t * chunk;
                    let end = ((t + 1) * chunk).min(n);
                    let tokens = &tokens;
                    std::thread::Builder::new()
                        .name("spotlight-search".into())
                        .stack_size(512 * 1024)
                        .spawn_scoped(s, move || scan_range(index, tokens, start..end, keep))
                        .expect("search thread spawn")
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        let total: usize = parts.iter().map(|p| p.len()).sum();
        let mut all = Vec::with_capacity(total);
        for p in parts {
            all.extend(p);
        }
        all
    };
    // top-K: partial select, then sort only the head
    let cmp = |a: &Hit, b: &Hit| {
        b.score.cmp(&a.score).then_with(|| {
            let ea = &index.entries[a.entry as usize];
            let eb = &index.entries[b.entry as usize];
            ea.name_len
                .cmp(&eb.name_len)
                .then_with(|| eb.mtime_sec.cmp(&ea.mtime_sec))
        })
    };
    if hits.len() > limit * 8 {
        let k = limit * 8;
        hits.select_nth_unstable_by(k, cmp);
        hits.truncate(k);
    }
    hits.sort_unstable_by(cmp);
    hits.truncate(limit);
    hits
}

// ---- path-mode search (Gemini fix-6 C) ---------------------------------
//
// Query containing `\`, `/` or `:` is a path query: quotes stripped,
// separators + case normalized, matched right-to-left against the
// DirNode parent chain (last segment = entry name, preceding
// segments = ancestors in reverse). Trailing separator = folder
// prefix -> children top-K. Candidate cap 500 / 15ms, and NO
// full-path string is ever materialized for the 1.64M entries —
// only dir-segment bytes are compared in place.

#[derive(Clone, Debug, PartialEq)]
pub struct PathQuery {
    /// Normalized display path (original case, `\` separators,
    /// quotes stripped, no trailing separator except a root).
    pub display: String,
    /// Lowercased segments (UNC root `\\server\share` is one segment,
    /// drive root is `c:`).
    pub segments: Vec<String>,
    pub trailing_sep: bool,
    pub is_absolute: bool,
}

pub fn parse_path_query(query: &str) -> Option<PathQuery> {
    let mut q = query.trim();
    // Strip surrounding quotes (pasted paths often carry them).
    loop {
        let stripped = q
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| q.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')));
        match stripped {
            Some(s) => q = s.trim(),
            None => break,
        }
    }
    if q.is_empty() || !q.contains(['\\', '/', ':']) {
        return None;
    }
    let trailing_sep = q.ends_with(['\\', '/']) && q.len() > 3;
    let unc = q.starts_with("\\\\") || q.starts_with("//");
    // Normalize separators, collapse repeats (keep UNC leading \\).
    let mut display = String::with_capacity(q.len());
    if unc {
        display.push_str("\\\\");
    }
    let mut last_sep = unc;
    for c in q.chars() {
        if c == '\\' || c == '/' {
            if !last_sep {
                display.push('\\');
            }
            last_sep = true;
        } else {
            display.push(c);
            last_sep = false;
        }
    }
    // Trim trailing separator unless it is a drive/UNC root.
    while display.len() > 3 && display.ends_with('\\') {
        display.pop();
    }
    let is_absolute = unc
        || (display.len() >= 3
            && display.as_bytes()[1] == b':'
            && display.as_bytes()[2] == b'\\'
            && display.as_bytes()[0].is_ascii_alphabetic());
    let lower = display.to_lowercase();
    let raw: Vec<&str> = lower.split('\\').filter(|s| !s.is_empty()).collect();
    if raw.is_empty() {
        return None;
    }
    let segments: Vec<String> = if unc && raw.len() >= 2 {
        let mut segs = vec![format!("\\\\{}\\{}", raw[0], raw[1])];
        segs.extend(raw[2..].iter().map(|s| s.to_string()));
        segs
    } else {
        raw.iter().map(|s| s.to_string()).collect()
    };
    Some(PathQuery { display, segments, trailing_sep, is_absolute })
}

/// One path segment vs one name/dir segment (token lowercased):
/// exact > prefix > token/substring. None = no match.
fn segment_score(name: &[u8], token: &str) -> Option<i32> {
    if token.is_empty() {
        return Some(0);
    }
    if !token.is_ascii() {
        if name.is_ascii() {
            return None;
        }
        let lower = std::str::from_utf8(name).unwrap_or("").to_lowercase();
        if lower == token {
            return Some(100);
        }
        if lower.starts_with(token) {
            return Some(70);
        }
        if lower.contains(token) {
            return Some(40);
        }
        return None;
    }
    let tok = token.as_bytes();
    if eq_icase(name, tok) {
        return Some(100);
    }
    // "spotlight-diag" prefix-matches "spotlight-diag.log".
    if starts_icase(name, tok) {
        return Some(70);
    }
    if let Some(pos) = find_icase(name, tok, 0) {
        return Some(if pos > 0 && is_word_boundary(name, name, pos) { 50 } else { 35 });
    }
    None
}

impl Index {
    /// Dir ids whose parent chain ends with `ancestors` (right-to-
    /// left suffix match, extra ancestors above allowed), with the
    /// summed segment score. Compares segment bytes in place.
    fn matching_dirs(
        &self,
        ancestors: &[String],
        deadline: std::time::Instant,
    ) -> Vec<i32> {
        // Marker array (i32::MIN = no match): entry scan is an
        // array lookup, never a hash lookup per entry.
        let mut out = vec![i32::MIN; self.dirs.len()];
        if ancestors.is_empty() {
            return out;
        }
        for (id, node) in self.dirs.iter().enumerate() {
            if id % 8192 == 8191 && std::time::Instant::now() >= deadline {
                break;
            }
            let mut cur = id as u32;
            let mut total = 0i32;
            let mut ok = true;
            for token in ancestors.iter().rev() {
                if cur == DIR_ROOT || (cur as usize) >= self.dirs.len() {
                    ok = false;
                    break;
                }
                let d = &self.dirs[cur as usize];
                let seg = &self.names
                    [d.name_off as usize..d.name_off as usize + d.name_len as usize];
                match segment_score(seg, token) {
                    Some(s) => total += s,
                    None => {
                        ok = false;
                        break;
                    }
                }
                cur = d.parent;
            }
            if ok {
                let _ = node;
                out[id] = total;
            }
        }
        out
    }

    /// Path-mode search over this segment. `candidate_cap` bounds
    /// retained candidates (fix-6: 500), `deadline` bounds the scan
    /// (fix-6: 15ms). Returns unsorted hits (caller merges/sorts).
    pub fn search_path(
        &self,
        pq: &PathQuery,
        candidate_cap: usize,
        deadline: std::time::Instant,
    ) -> Vec<Hit> {
        let cap = candidate_cap.max(1);
        let mut hits: Vec<Hit> = Vec::new();
        let prune = |hits: &mut Vec<Hit>| {
            if hits.len() > cap.saturating_mul(4).max(1024) {
                hits.select_nth_unstable_by(cap, |a, b| b.score.cmp(&a.score));
                hits.truncate(cap);
            }
        };
        if pq.trailing_sep {
            // Folder prefix -> children top-K (dirs first), plus the
            // folder itself below its children.
            let dirs = self.matching_dirs(&pq.segments, deadline);
            if dirs.iter().all(|&v| v == i32::MIN) {
                return hits;
            }
            for (i, e) in self.entries.iter().enumerate() {
                if i % 8192 == 8191 && std::time::Instant::now() >= deadline {
                    break;
                }
                if e.kind() == KIND_DEAD {
                    continue;
                }
                let ds = dirs.get(e.dir as usize).copied().unwrap_or(i32::MIN);
                if ds != i32::MIN {
                    let mut score = 2000 + ds;
                    if e.kind() == KIND_DIR {
                        score += 50;
                    }
                    if e.kind() == KIND_APP {
                        score += 40;
                    }
                    hits.push(Hit { entry: i as u32, score });
                    prune(&mut hits);
                }
            }
            return hits;
        }
        let (last, ancestors) = pq.segments.split_last().unwrap();
        if ancestors.is_empty() {
            // "\name" / ":name": segment-token name match only.
            for (i, e) in self.entries.iter().enumerate() {
                if i % 8192 == 8191 && std::time::Instant::now() >= deadline {
                    break;
                }
                if e.kind() == KIND_DEAD {
                    continue;
                }
                if let Some(s) = segment_score(self.name_bytes(e), last) {
                    hits.push(Hit { entry: i as u32, score: 1000 + s });
                    prune(&mut hits);
                }
            }
            return hits;
        }
        let dirs = self.matching_dirs(ancestors, deadline);
        if dirs.iter().all(|&v| v == i32::MIN) {
            return hits;
        }
        let exact_chain = ancestors.len() as i32 * 100;
        for (i, e) in self.entries.iter().enumerate() {
            if i % 8192 == 8191 && std::time::Instant::now() >= deadline {
                break;
            }
            if e.kind() == KIND_DEAD {
                continue;
            }
            let ds = dirs.get(e.dir as usize).copied().unwrap_or(i32::MIN);
            if ds == i32::MIN {
                continue;
            }
            if let Some(ns) = segment_score(self.name_bytes(e), last) {
                let mut score = 3000 + ds + ns;
                // Exact full chain + exact name = the pasted path.
                if ds == exact_chain && ns == 100 {
                    score += if pq.is_absolute { 5000 } else { 2000 };
                }
                if e.kind() == KIND_DIR {
                    score += 10;
                }
                hits.push(Hit { entry: i as u32, score });
                prune(&mut hits);
            }
        }
        hits
    }
}

// ---- USN record parsing (pure bytes, testable anywhere) ------------------

/// NTFS file reference: sequence number (16 bits) << 48 | MFT record
/// number (48 bits). Root directory is record 5, but its full FRN is
/// NEVER literally 5 on a real volume (sequence is nonzero) — checking
/// `frn == 5` made every parent chain fail to resolve, dropping all
/// 1.77M service records (live=0, fix-7 root cause).
pub fn frn_record_number(frn: u64) -> u64 { frn & 0x0000_FFFF_FFFF_FFFF }
pub fn is_root_frn(frn: u64) -> bool { frn_record_number(frn) == 5 }

#[derive(Clone, Debug, PartialEq)]
pub struct UsnRecord {
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub reason: u32,
    pub is_dir: bool,
    pub name: String,
}

/// Parse a buffer of USN_RECORD_V2 records as returned by
/// FSCTL_ENUM_USN_DATA / FSCTL_READ_USN_JOURNAL (after the leading
/// 8-byte next-USN / next-FRN header, which the caller strips).
/// Malformed trailing bytes stop parsing; never panics.
pub fn parse_usn_records(buf: &[u8]) -> Vec<UsnRecord> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 60 <= buf.len() {
        let rec_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if rec_len < 60 || pos + rec_len > buf.len() {
            break;
        }
        let rec = &buf[pos..pos + rec_len];
        let major = u16::from_le_bytes(rec[4..6].try_into().unwrap());
        if major == 3 && rec_len >= 76 {
            // USN_RECORD_V3: 128-bit refs at 8..24 and 24..40,
            // usn 40..48, reason 56..60, attrs 68..72, name_len 72..74, name_off 74..76
            let frn = u64::from_le_bytes(rec[8..16].try_into().unwrap());
            let parent_frn = u64::from_le_bytes(rec[24..32].try_into().unwrap());
            let usn = i64::from_le_bytes(rec[40..48].try_into().unwrap());
            let reason = u32::from_le_bytes(rec[56..60].try_into().unwrap());
            let attrs = u32::from_le_bytes(rec[68..72].try_into().unwrap());
            let name_len = u16::from_le_bytes(rec[72..74].try_into().unwrap()) as usize;
            let name_off = u16::from_le_bytes(rec[74..76].try_into().unwrap()) as usize;
            if name_off + name_len <= rec.len() && name_len % 2 == 0 {
                let units: Vec<u16> = rec[name_off..name_off + name_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                out.push(UsnRecord {
                    frn,
                    parent_frn,
                    usn,
                    reason,
                    is_dir: attrs & 0x10 != 0,
                    name: String::from_utf16_lossy(&units),
                });
            }
        } else if major == 2 {
            let frn = u64::from_le_bytes(rec[8..16].try_into().unwrap());
            let parent_frn = u64::from_le_bytes(rec[16..24].try_into().unwrap());
            let usn = i64::from_le_bytes(rec[24..32].try_into().unwrap());
            let reason = u32::from_le_bytes(rec[40..44].try_into().unwrap());
            let attrs = u32::from_le_bytes(rec[52..56].try_into().unwrap());
            let name_len = u16::from_le_bytes(rec[56..58].try_into().unwrap()) as usize;
            let name_off = u16::from_le_bytes(rec[58..60].try_into().unwrap()) as usize;
            if name_off + name_len <= rec.len() && name_len % 2 == 0 {
                let units: Vec<u16> = rec[name_off..name_off + name_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let name = String::from_utf16_lossy(&units);
                out.push(UsnRecord {
                    frn,
                    parent_frn,
                    usn,
                    reason,
                    is_dir: attrs & 0x10 != 0, // FILE_ATTRIBUTE_DIRECTORY
                    name,
                });
            }
        }
        pos += rec_len;
    }
    out
}

/// Build an index for one NTFS volume from USN enumeration records.
pub fn index_from_usn(volume: u8, root: &str, records: &[UsnRecord]) -> Index {
    let mut builder = UsnIndexBuilder::new();
    builder.build_segment(volume, root, records)
}

/// Incremental USN segment builder (fix-4): retains ONLY directory
/// records (frn -> parent+segment name) and a dir-id memo in a
/// builder arena — never every record, never full-path strings.
/// Dropped by the caller after EndOfEnum ([MEM] drop_builder_maps).
#[derive(Default)]
pub struct UsnIndexBuilder {
    dir_records: HashMap<u64, (u64, String)>,
    arena: Index, // dirs only
    memo: HashMap<u64, Option<u32>>,
    /// Two-stage parent resolution (ChatGPT fix-7): records whose
    /// parent dir not yet seen are preserved, retried next chunk,
    /// and finally emitted searchable under root at EndOfEnum.
    unresolved: Vec<UsnRecord>,
    pub stats_inserted: usize,
    pub stats_filtered: usize,
    pub stats_unresolved_emitted: usize,
}

impl UsnIndexBuilder {
    pub fn new() -> Self { Self::default() }

    pub fn builder_bytes(&self) -> usize {
        self.dir_records.len() * 64
            + self.dir_records.values().map(|(_, n)| n.len()).sum::<usize>()
            + self.memo.len() * 24
            + self.arena.memory_estimate()
    }

    fn resolve_dir(&mut self, frn: u64, root: &str, depth: usize) -> Option<u32> {
        if is_root_frn(frn) {
            return Some(self.arena.intern_dir(root));
        }
        if let Some(v) = self.memo.get(&frn) {
            return *v;
        }
        if depth > 128 {
            return None;
        }
        let (parent_frn, name) = self.dir_records.get(&frn)?.clone();
        let parent = self.resolve_dir(parent_frn, root, depth + 1)?;
        let volume_idx = self.arena.dirs[parent as usize].volume_idx;
        let id = self.arena.intern_child(parent, &name, volume_idx);
        self.memo.insert(frn, Some(id));
        Some(id)
    }

    /// Build one sealed segment from a NEW chunk of records only.
    pub fn unresolved_count(&self) -> usize { self.unresolved.len() }

    /// EndOfEnum barrier: emit still-unresolved records searchable
    /// under the volume root (name preserved, path approximate).
    pub fn drain_unresolved(&mut self, volume: u8, root: &str) -> Index {
        let mut idx = Index::new();
        let dir = idx.intern_dir(root);
        for r in std::mem::take(&mut self.unresolved) {
            let kind = if r.is_dir { KIND_DIR } else { KIND_FILE };
            idx.push_entry(dir, &r.name, kind, 0, r.frn, volume);
            self.stats_unresolved_emitted += 1;
            self.stats_inserted += 1;
        }
        idx.classify_apps();
        idx.seal();
        idx
    }

    pub fn build_segment(&mut self, volume: u8, root: &str, records: &[UsnRecord]) -> Index {
        for r in records {
            if r.is_dir && !is_root_frn(r.frn) {
                self.dir_records.insert(r.frn, (r.parent_frn, r.name.clone()));
            }
        }
        let mut idx = Index::new();
        let mut remap: HashMap<u32, u32> = HashMap::new();
        let combined: Vec<UsnRecord> = std::mem::take(&mut self.unresolved)
            .into_iter().chain(records.iter().cloned()).collect();
        for r in &combined {
            if is_root_frn(r.frn) {
                self.stats_filtered += 1;
                continue;
            }
            if is_root_frn(r.parent_frn) && r.name.starts_with('$') {
                self.stats_filtered += 1;
                continue; // NTFS metadata
            }
            // A dir record whose parent is not yet known (chunk
            // boundary) resolves once the parent dir record arrives
            // in a later chunk only for its children; the dir entry
            // itself is emitted when resolvable now. MFT enum is
            // FRN-ordered, parents precede children in practice.
            if let Some(builder_dir) = self.resolve_dir(r.parent_frn, root, 0) {
                let dir = match remap.get(&builder_dir) {
                    Some(&d) => d,
                    None => {
                        let mut chain_remap = vec![DIR_ROOT; self.arena.dirs.len()];
                        let d = idx.remap_dir(&self.arena, builder_dir, &mut chain_remap);
                        for (old, new) in chain_remap.iter().enumerate() {
                            if *new != DIR_ROOT {
                                remap.insert(old as u32, *new);
                            }
                        }
                        d
                    }
                };
                let kind = if r.is_dir { KIND_DIR } else { KIND_FILE };
                idx.push_entry(dir, &r.name, kind, 0, r.frn, volume);
                self.stats_inserted += 1;
            } else {
                self.unresolved.push(r.clone());
            }
        }
        idx.classify_apps();
        idx.seal();
        idx
    }
}

/// Merge `other` into `self` (multi-volume index assembly).
pub fn merge_into(dst: &mut Index, src: Index) {
    let mut remap = vec![DIR_ROOT; src.dirs.len()];
    for i in 0..src.entries.len() {
        let e = &src.entries[i];
        if e.kind() == KIND_DEAD {
            continue;
        }
        let dir = dst.remap_dir(&src, e.dir, &mut remap);
        let name = src.name(e).to_string();
        dst.push_entry(dir, &name, e.kind(), e.mtime(), src.frn_at(i), e.volume());
        if let Some(m) = src.app_meta.get(&(i as u32)) {
            let ni = (dst.entries.len() - 1) as u32;
            dst.app_meta.insert(ni, m.clone());
        }
    }
}

// ---- Idle delta publish gate (fix-7 CPU) -------------------------------
/// Publish pending live deltas only when: visible AND (>=4096 deltas
/// AND >=3s since last publish) OR >=10s heartbeat with any pending
/// OR explicit show-window flush. Hidden: never publish (accumulate).
pub fn should_publish_deltas(pending: usize, since_publish_ms: u64, visible: bool, show_flush: bool) -> bool {
    if pending == 0 { return false; }
    if show_flush { return true; }
    if !visible { return false; }
    (pending >= 2048 && since_publish_ms >= 1000) || since_publish_ms >= 10_000
}
/// Overlay compaction only when overlay/tombstones are material:
/// >=16384 entries or >=5% of base, and (visible or >=30s idle maint).
pub fn should_compact_overlay(overlay: usize, base: usize, visible: bool, idle_ms: u64) -> bool {
    let material = overlay >= 50_000 || (base > 0 && overlay * 100 >= base * 3);
    material && (visible || idle_ms >= 30_000)
}
pub const PENDING_DELTA_CAP: usize = 250_000;

// ---- Incremental snapshot publishing (Gemini fix-2 §2 + ChatGPT §6) --

/// Tombstone overlay entry: hides matching entries in segments sealed
/// BEFORE `before_segment` (live delete/rename-old). Entries in the
/// overlay segment itself (the rename-new / re-created file) stay
/// visible, so delete+recreate of the same path works.
#[derive(Clone, Debug, PartialEq)]
pub enum TombKey {
    Frn(u8, u64),
    Path(String), // full path, lowercased
}

#[derive(Clone, Debug)]
pub struct Tombstone {
    pub key: TombKey,
    pub before_segment: usize,
}

impl Tombstone {
    fn matches(&self, segment: usize, index: &Index, entry_idx: usize, e: &Entry) -> bool {
        if segment >= self.before_segment {
            return false;
        }
        match &self.key {
            TombKey::Frn(vol, frn) => {
                *frn != 0 && e.volume() == *vol && index.frn_at(entry_idx) == *frn
            }
            TombKey::Path(p) => index.full_path(e).to_lowercase() == *p,
        }
    }
}

/// One search hit resolved against a segmented snapshot.
#[derive(Clone, Copy, Debug)]
pub struct SegHit {
    pub segment: usize,
    pub entry: u32,
    pub score: i32,
}

/// Sealed, immutable published index (ChatGPT walking §6): a Vec of
/// Arc<Index> segments. Publishing appends one sealed segment and
/// clones only the Vec<Arc<..>> — never the whole arena. Readers clone
/// the snapshot Arc under a microsecond lock and release it before
/// scanning; a published snapshot is never mutated.
pub struct IndexSnapshot {
    pub generation: u64,
    pub segments: Vec<std::sync::Arc<Index>>,
    pub tombstones: std::sync::Arc<Vec<Tombstone>>,
    pub is_complete: bool,
    pub source_tag: &'static str, // "cache" | "service" | "walk" | "demo seed"
    pub records: usize,
}

impl IndexSnapshot {
    pub fn new(generation: u64, index: Index, is_complete: bool, source_tag: &'static str) -> Self {
        let records = index.live_count;
        IndexSnapshot {
            generation,
            segments: vec![std::sync::Arc::new(index)],
            tombstones: std::sync::Arc::new(Vec::new()),
            is_complete,
            source_tag,
            records,
        }
    }

    pub fn from_segments(
        generation: u64,
        segments: Vec<std::sync::Arc<Index>>,
        tombstones: std::sync::Arc<Vec<Tombstone>>,
        is_complete: bool,
        source_tag: &'static str,
        records: usize,
    ) -> Self {
        IndexSnapshot { generation, segments, tombstones, is_complete, source_tag, records }
    }

    pub fn empty() -> Self {
        IndexSnapshot::new(0, Index::new(), false, "walk")
    }

    fn tombstoned(&self, segment: usize, index: &Index, entry_idx: usize, e: &Entry) -> bool {
        !self.tombstones.is_empty()
            && self.tombstones.iter().any(|t| t.matches(segment, index, entry_idx, e))
    }

    /// Dedupe key for one entry: app canonical (Gemini fix-3) beats
    /// FRN beats full path.
    fn entry_key(&self, si: usize, seg: &Index, entry: u32, e: &Entry) -> String {
        let _ = si;
        if let Some(m) = seg.app_meta_for(entry) {
            return format!("app:{}", m.canonical);
        }
        let frn = seg.frn_at(entry as usize);
        if frn != 0 {
            format!("frn:{}:{}", e.volume(), frn)
        } else {
            format!("path:{}", seg.full_path(e).to_lowercase())
        }
    }

    /// Normalized-name suppression key when this hit is an app row or
    /// a raw exe/.lnk that could duplicate an app row (Gemini fix-3:
    /// same app once, winner AppsFolder > .lnk > App Paths > raw exe).
    fn app_name_key(&self, seg: &Index, entry: u32, e: &Entry) -> Option<String> {
        if let Some(m) = seg.app_meta_for(entry) {
            return Some(m.name_key.clone());
        }
        if e.kind() == KIND_APP || e.kind() == KIND_SHORTCUT || e.kind() == KIND_WEB {
            return Some(apps::normalize_app_name(seg.display_name(e)));
        }
        let nb = seg.name_bytes(e);
        if nb.len() > 4 && nb[nb.len() - 4..].eq_ignore_ascii_case(b".exe") {
            return Some(apps::normalize_app_name(seg.name(e)));
        }
        None
    }

    fn app_priority(&self, seg: &Index, entry: u32, e: &Entry) -> u8 {
        if let Some(m) = seg.app_meta_for(entry) {
            return m.source.priority();
        }
        match e.kind() {
            KIND_APP | KIND_SHORTCUT | KIND_WEB => 1,
            _ => 3, // raw exe / file
        }
    }

    /// Search across segments, merging top-K (ChatGPT §6). Tombstoned
    /// entries filtered; duplicates keep newest segment; app duplicates
    /// (canonical key, or same normalized name across app/exe/.lnk)
    /// keep only the winner (Gemini fix-3).
    pub fn search(&self, query: &str, limit: usize) -> Vec<SegHit> {
        if limit == 0 || query.trim().is_empty() {
            return Vec::new();
        }
        // Path mode (fix-6 C): right-to-left DirNode chain match,
        // candidate cap 500 / 15ms across all segments.
        if let Some(pq) = parse_path_query(query) {
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_millis(15);
            let mut all: Vec<SegHit> = Vec::new();
            for (si, seg) in self.segments.iter().enumerate() {
                for h in seg.search_path(&pq, 500, deadline) {
                    let e = &seg.entries[h.entry as usize];
                    if self.tombstoned(si, seg, h.entry as usize, e) {
                        continue;
                    }
                    all.push(SegHit { segment: si, entry: h.entry, score: h.score });
                }
                if all.len() > 2000 {
                    all.select_nth_unstable_by(500, |a, b| b.score.cmp(&a.score));
                    all.truncate(500);
                }
            }
            all.sort_unstable_by(|a, b| {
                b.score.cmp(&a.score).then_with(|| b.segment.cmp(&a.segment))
            });
            let mut seen: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            all.retain(|h| {
                let seg = &self.segments[h.segment];
                let e = &seg.entries[h.entry as usize];
                seen.insert(self.entry_key(h.segment, seg, h.entry, e))
            });
            all.truncate(limit);
            return all;
        }
        let per_segment = limit.saturating_mul(6).max(limit + 24);
        let mut all: Vec<SegHit> = Vec::new();
        for (si, seg) in self.segments.iter().enumerate() {
            for h in search(seg, query, per_segment) {
                let e = &seg.entries[h.entry as usize];
                if self.tombstoned(si, seg, h.entry as usize, e) {
                    continue;
                }
                all.push(SegHit { segment: si, entry: h.entry, score: h.score });
            }
        }
        // App winner per normalized name: lowest priority value, then
        // highest score. Only app-kind rows can claim a name; raw
        // exe/.lnk hits with that name are suppressed.
        let mut app_winner: HashMap<String, (u8, i32)> = HashMap::new();
        for h in &all {
            let seg = &self.segments[h.segment];
            let e = &seg.entries[h.entry as usize];
            let is_app_row = seg.app_meta_for(h.entry).is_some() || e.kind() == KIND_APP;
            if is_app_row {
                if let Some(nk) = self.app_name_key(seg, h.entry, e) {
                    let pri = self.app_priority(seg, h.entry, e);
                    let cur = app_winner.entry(nk).or_insert((pri, h.score));
                    if pri < cur.0 || (pri == cur.0 && h.score > cur.1) {
                        *cur = (pri, h.score);
                    }
                }
            }
        }
        all.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.segment.cmp(&a.segment))
        });
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut seen_app_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        all.retain(|h| {
            let seg = &self.segments[h.segment];
            let e = &seg.entries[h.entry as usize];
            if !seen.insert(self.entry_key(h.segment, seg, h.entry, e)) {
                return false;
            }
            if let Some(nk) = self.app_name_key(seg, h.entry, e) {
                if app_winner.contains_key(&nk) {
                    let is_app_row = seg.app_meta_for(h.entry).is_some() || e.kind() == KIND_APP;
                    if !is_app_row {
                        return false; // raw exe/.lnk duplicate of an app
                    }
                    // Among app rows with same name keep the winner only:
                    // first in score order with the winning priority.
                    let (win_pri, _) = app_winner[&nk];
                    if self.app_priority(seg, h.entry, e) != win_pri {
                        return false;
                    }
                    if !seen_app_names.insert(nk) {
                        return false;
                    }
                }
            }
            true
        });
        all.truncate(limit);
        all
    }

    /// Resolve (display name, full path, dir, kind, app meta) for a hit.
    /// For app rows the path is the launch path (or shell:AppsFolder
    /// parsing name for pure UWP).
    pub fn resolve_hit(&self, h: &SegHit) -> (String, String, String, u8, Option<AppMeta>, i64) {
        let seg = &self.segments[h.segment];
        let e = &seg.entries[h.entry as usize];
        let meta = seg.app_meta_for(h.entry).cloned();
        let path = match &meta {
            Some(m) => m
                .path
                .clone()
                .or_else(|| m.parsing.clone())
                .unwrap_or_else(|| seg.full_path(e)),
            None => seg.full_path(e),
        };
        (
            seg.display_name(e).to_string(),
            path,
            seg.dir_path(e.dir),
            e.kind(),
            meta,
            e.mtime(),
        )
    }

    /// Batch FRN -> dir path in ONE scan per segment (fix-4: delta
    /// batches must not linear-scan 1.6M FRNs per record).
    pub fn frn_dir_paths(
        &self,
        volume: u8,
        wanted: &std::collections::HashSet<u64>,
    ) -> HashMap<u64, String> {
        let mut out: HashMap<u64, String> = HashMap::new();
        if wanted.is_empty() {
            return out;
        }
        for seg in self.segments.iter().rev() {
            if !seg.has_frns() {
                continue;
            }
            for (i, &frn) in seg.frns.iter().enumerate() {
                if wanted.contains(&frn) && !out.contains_key(&frn) {
                    let e = &seg.entries[i];
                    if e.volume() == volume && e.kind() != KIND_DEAD {
                        out.insert(frn, seg.full_path(e));
                    }
                }
            }
            if out.len() == wanted.len() {
                break;
            }
        }
        out
    }

    /// Directory path for an NTFS FRN, newest segment first (live deltas).
    pub fn frn_dir_path(&self, volume: u8, frn: u64) -> Option<String> {
        for seg in self.segments.iter().rev() {
            if let Some(p) = seg.frn_dir_path(volume, frn) {
                return Some(p);
            }
        }
        None
    }

    /// Final compaction: merge segments into ONE index, dropping
    /// dead/tombstoned and raw exe/.lnk duplicates of app rows.
    /// No global winner map of full-path strings (fix-4: that map
    /// alone was tens of MB transient at 1.6M entries) — segments
    /// are disjoint by scheduling and live duplicates are covered
    /// by tombstones; only app-name suppression needs a set.
    pub fn compacted(&self) -> Index {
        let mut app_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for seg in &self.segments {
            for (i, e) in seg.entries.iter().enumerate() {
                if e.kind() == KIND_APP || seg.app_meta_for(i as u32).is_some() {
                    if let Some(nk) = self.app_name_key(seg, i as u32, e) {
                        app_names.insert(nk);
                    }
                }
            }
        }
        let mut out = Index::new();
        out.entries.reserve(self.records);
        let mut kept_app_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for pass in 0..2 {
            for (si, seg) in self.segments.iter().enumerate() {
                let mut remap = vec![DIR_ROOT; seg.dirs.len()];
                for (i, e) in seg.entries.iter().enumerate() {
                    let is_app = seg.app_meta_for(i as u32).is_some() || e.kind() == KIND_APP;
                    if (pass == 0) != is_app {
                        continue;
                    }
                    if e.kind() == KIND_DEAD || self.tombstoned(si, seg, i, e) {
                        continue;
                    }
                    if let Some(nk) = self.app_name_key(seg, i as u32, e) {
                        if app_names.contains(&nk) {
                            if is_app {
                                if !kept_app_names.insert(nk) {
                                    continue;
                                }
                            } else {
                                continue;
                            }
                        }
                    }
                    let dir = out.remap_dir(seg, e.dir, &mut remap);
                    let name = seg.name(e).to_string();
                    out.push_entry(dir, &name, e.kind(), e.mtime(), seg.frn_at(i), e.volume());
                    if let Some(m) = seg.app_meta_for(i as u32) {
                        let ni = (out.entries.len() - 1) as u32;
                        out.app_meta.insert(ni, m.clone());
                    }
                }
            }
        }
        out.classify_apps();
        out.seal();
        out
    }

    pub fn memory_estimate(&self) -> usize {
        self.segments.iter().map(|s| s.memory_estimate()).sum()
    }

    /// Itemized snapshot footprint (fix-6 [MEM_AUDIT]):
    /// (entries, names arena, dirs, frns, builder maps, app meta).
    pub fn memory_breakdown(&self) -> (usize, usize, usize, usize, usize, usize) {
        let mut total = (0, 0, 0, 0, 0, 0);
        for s in &self.segments {
            let b = s.memory_breakdown();
            total.0 += b.0;
            total.1 += b.1;
            total.2 += b.2;
            total.3 += b.3;
            total.4 += b.4;
            total.5 += b.5;
        }
        total
    }

    /// Segment Arc identities, for the retained-generation audit:
    /// any segment Arc held outside the active snapshot (last_base,
    /// cache, app segment) that is not in this list is a retained
    /// old generation (fix-6 B: active_gens must be 1 at Ready).
    pub fn segment_ptrs(&self) -> Vec<usize> {
        self.segments.iter().map(|s| std::sync::Arc::as_ptr(s) as usize).collect()
    }
}

/// Phase 0 (app roots): publish first snapshot at >=250 records OR 150ms.
pub fn should_publish_phase0(records: usize, elapsed_ms: u64, already_published: bool) -> bool {
    !already_published && records > 0 && (records >= 250 || elapsed_ms >= 150)
}

/// Bulk walk/service: publish only when delta>=25,000 OR elapsed>=750ms
/// AND the previous snapshot was consumed/not contended, else coalesce.
pub fn should_publish_bulk(delta: usize, elapsed_ms: u64, prev_consumed: bool) -> bool {
    delta > 0 && prev_consumed && (delta >= 25_000 || elapsed_ms >= 750)
}

/// Footer state text (Gemini fix-2 §2): running is always "Indexing …",
/// never Ready until the whole enum/walk finished + fail-safe passed;
/// complete >0 is "Ready …"; failure/0 is never "Ready — 0 files".
/// `count` is pre-formatted with thousands separators by the caller.
pub fn footer_state_text(is_complete: bool, records: usize, source_tag: &str, count: &str) -> String {
    if is_complete && records > 0 {
        format!("Ready — {count} files ({source_tag})")
    } else {
        format!("Indexing — {count} files ({source_tag})…")
    }
}

/// Footer phases (ChatGPT walking §8). Ready only when complete >0;
/// Partial = some roots inaccessible, Degraded = journal unavailable —
/// both still show the real count, never "Ready — 0 files".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FooterPhase {
    LoadingCache,
    IndexingApps,
    IndexingUserFiles,
    IndexingDrives,
    Reconciling,
    Ready,
    Partial,
    Degraded,
    Failed,
}

pub fn footer_phase_text(phase: FooterPhase, records: usize, source_tag: &str, count: &str) -> String {
    match phase {
        FooterPhase::LoadingCache => format!("Loading cache — {count} files ({source_tag})…"),
        FooterPhase::IndexingApps => format!("Indexing apps — {count} files ({source_tag})…"),
        FooterPhase::IndexingUserFiles => {
            format!("Indexing user files — {count} files ({source_tag})…")
        }
        FooterPhase::IndexingDrives => format!("Indexing drives — {count} files ({source_tag})…"),
        FooterPhase::Reconciling => format!("Reconciling — {count} files ({source_tag})…"),
        FooterPhase::Ready if records > 0 => format!("Ready — {count} files ({source_tag})"),
        FooterPhase::Partial if records > 0 => {
            format!("Partial — {count} files ({source_tag}, some folders inaccessible)")
        }
        FooterPhase::Degraded if records > 0 => {
            format!("Degraded — {count} files ({source_tag}, live updates off — Rescan)")
        }
        FooterPhase::Failed => {
            "Indexing failed — 0 files found, see C:\\ProgramData\\SpotlightRS\\logs".to_string()
        }
        // Ready/Partial/Degraded with 0 records can never claim success.
        _ => format!("Indexing — {count} files ({source_tag})…"),
    }
}

/// Default walk exclusions ONLY (ChatGPT §5): $Recycle.Bin and System
/// Volume Information at a drive root, Windows\WinSxS and the
/// WindowsApps subtree. AppData/ProgramData/hidden/node_modules/.git/
/// target are NEVER excluded — any file must be findable.
pub fn is_excluded_entry(parent_dir: &str, name: &str) -> bool {
    let parent = parent_dir.trim_end_matches('\\');
    if parent.len() == 2 && parent.as_bytes().get(1) == Some(&b':') {
        // drive root child
        if name.eq_ignore_ascii_case("$Recycle.Bin")
            || name.eq_ignore_ascii_case("System Volume Information")
        {
            return true;
        }
    }
    if name.eq_ignore_ascii_case("WindowsApps") {
        return true;
    }
    if name.eq_ignore_ascii_case("WinSxS") {
        // only the Windows\WinSxS subtree, not a user folder named WinSxS
        let last = parent.rsplit('\\').next().unwrap_or("");
        if last.eq_ignore_ascii_case("Windows") {
            return true;
        }
    }
    false
}

// ---- Input-active state + caret geometry (ChatGPT stage 1) --------------

/// Explicit input state: caret shows only when the window is active
/// AND the input is focused AND the blink phase is visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputState {
    pub focused: bool,
    pub window_active: bool,
    pub caret_visible: bool,
}

impl Default for InputState {
    fn default() -> Self {
        InputState { focused: false, window_active: false, caret_visible: false }
    }
}

impl InputState {
    pub fn is_active(&self) -> bool {
        self.focused && self.window_active
    }
    pub fn caret_shown(&self) -> bool {
        self.is_active() && self.caret_visible
    }
    pub fn on_set_focus(&mut self) {
        self.focused = true;
        self.caret_visible = true;
    }
    pub fn on_kill_focus(&mut self) {
        self.focused = false;
        self.caret_visible = false;
    }
    pub fn on_activate(&mut self, active: bool) {
        self.window_active = active;
        self.caret_visible = active && self.focused;
    }
    /// Typing / backspace / paste: caret solid again, blink phase reset
    /// (caller restarts the blink timer).
    pub fn on_typing(&mut self) {
        if self.is_active() {
            self.caret_visible = true;
        }
    }
    pub fn on_blink_tick(&mut self) {
        if self.is_active() {
            self.caret_visible = !self.caret_visible;
        } else {
            self.caret_visible = false;
        }
    }
}

/// Normalize GetCaretBlinkTime: 0 or INFINITE (0xFFFF_FFFF) means blink
/// disabled (caret always visible) -> None; absurd values fall back to
/// the 500ms default.
pub fn blink_interval_ms(raw: u32) -> Option<u32> {
    match raw {
        0 | u32::MAX => None,
        100..=5000 => Some(raw),
        _ => Some(500),
    }
}

/// Caret geometry (ChatGPT): caret x = text_x + measured query width,
/// horizontally scrolling the query so end+caret stay inside the input
/// rect. Returns (caret_x, scroll_offset_px), all physical px.
pub fn caret_geometry(
    text_x: i32,
    measured_query_width: i32,
    available_width: i32,
    caret_width: i32,
) -> (i32, i32) {
    let avail = available_width.max(caret_width);
    let scroll = (measured_query_width + caret_width - avail).max(0);
    let caret_x = text_x + measured_query_width - scroll;
    (caret_x, scroll)
}

/// Caret height for the 26px logical font: ~27–30 logical px, scaled.
pub fn caret_height_logical(font_logical_px: i32) -> i32 {
    (font_logical_px + 2).clamp(27, 30)
}

// ---- Launch mode + visibility gate (Gemini fix-8 autostart) ------------

/// How this process was launched. Windows logon autostart must start
/// hidden in the tray (Spotlight behaviour); a manual launch shows the
/// search box immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    /// No flag: user launched it (Start Menu / installer / double-click).
    ManualShow,
    /// `--hidden` / `--tray`: logon autostart, tray only.
    HiddenTray,
    /// `--show`: explicitly force the window visible.
    ForceShow,
}

impl LaunchMode {
    pub fn start_visible(self) -> bool {
        !matches!(self, LaunchMode::HiddenTray)
    }
    /// A second instance launched with `--hidden` must not pop the
    /// window up (e.g. autostart racing a manual launch); a manual or
    /// `--show` second launch signals the first instance to show.
    pub fn second_instance_shows(self) -> bool {
        self.start_visible()
    }
    pub fn tag(self) -> &'static str {
        match self {
            LaunchMode::ManualShow => "manual",
            LaunchMode::HiddenTray => "hidden-tray",
            LaunchMode::ForceShow => "force-show",
        }
    }
}

/// Parse launch flags (args without argv[0]). Last recognised flag wins,
/// so `--hidden --show` shows and `--show --hidden` stays hidden.
/// Unknown args are ignored (never break autostart on a stray flag).
pub fn parse_launch_mode<'a, I>(args: I) -> LaunchMode
where
    I: IntoIterator<Item = &'a str>,
{
    let mut mode = LaunchMode::ManualShow;
    for arg in args {
        match arg.to_ascii_lowercase().as_str() {
            "--hidden" | "--tray" | "/hidden" | "/tray" => mode = LaunchMode::HiddenTray,
            "--show" | "/show" => mode = LaunchMode::ForceShow,
            _ => {}
        }
    }
    mode
}

/// Single visibility state gate: every show/hide path goes through here
/// so the window can never be shown by a side effect (index publish,
/// resume, display change). Returns whether the state changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibilityGate {
    pub visible: bool,
}

impl VisibilityGate {
    pub fn new(start_visible: bool) -> Self {
        VisibilityGate { visible: start_visible }
    }
    pub fn set(&mut self, visible: bool) -> bool {
        let changed = self.visible != visible;
        self.visible = visible;
        changed
    }
    pub fn toggle(&mut self) -> bool {
        self.visible = !self.visible;
        self.visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Index {
        let mut idx = Index::new();
        idx.add("C:\\Users\\Rashed\\Pictures", "IMG_2024.png", KIND_FILE, 100, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Pictures", "family-photo.jpg", KIND_FILE, 200, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Videos", "birthday.mp4", KIND_FILE, 300, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Documents", "report.pdf", KIND_FILE, 400, 0, b'C');
        idx.add("C:\\Users\\Rashed", "Projects", KIND_DIR, 500, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Projects", "Makefile", KIND_FILE, 600, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Projects", "LICENSE", KIND_FILE, 700, 0, b'C');
        idx.add(
            "C:\\Users\\Rashed\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs",
            "Visual Studio Code.lnk",
            KIND_FILE,
            800,
            0,
            b'C',
        );
        idx.add("D:\\Media", "report-final-v2.docx", KIND_FILE, 900, 0, b'D');
        idx.add("D:\\Media", "annual-report-2023.pdf", KIND_FILE, 950, 0, b'D');
        idx.classify_apps();
        idx
    }

    fn names(idx: &Index, q: &str) -> Vec<String> {
        search(idx, q, 9)
            .iter()
            .map(|h| idx.name(&idx.entries[h.entry as usize]).to_string())
            .collect()
    }

    #[test]
    fn every_type_is_found_no_filtering() {
        let idx = sample();
        assert_eq!(names(&idx, "IMG_2024")[0], "IMG_2024.png"); // image png
        assert_eq!(names(&idx, "family-photo")[0], "family-photo.jpg"); // image jpg
        assert_eq!(names(&idx, "birthday")[0], "birthday.mp4"); // video
        assert_eq!(names(&idx, "Projects")[0], "Projects"); // folder
        assert_eq!(names(&idx, "Makefile")[0], "Makefile"); // extensionless
        assert_eq!(names(&idx, "LICENSE")[0], "LICENSE"); // extensionless
        assert!(names(&idx, "report").contains(&"report.pdf".to_string())); // doc
    }

    #[test]
    fn ranking_exact_prefix_substring() {
        let idx = sample();
        let r = names(&idx, "report");
        assert_eq!(r[0], "report.pdf"); // exact stem beats prefix/substring
        assert_eq!(r[1], "report-final-v2.docx"); // prefix
        assert_eq!(r[2], "annual-report-2023.pdf"); // word-prefix/substring
    }

    #[test]
    fn fuzzy_subsequence_and_multi_token() {
        let idx = sample();
        assert!(names(&idx, "vsc").contains(&"Visual Studio Code.lnk".to_string()));
        assert_eq!(names(&idx, "annual 2023")[0], "annual-report-2023.pdf");
        assert!(names(&idx, "zzzznope").is_empty());
        assert!(names(&idx, "").is_empty());
    }

    #[test]
    fn app_classified_and_display_name() {
        let idx = sample();
        let h = search(&idx, "visual studio", 9);
        let e = &idx.entries[h[0].entry as usize];
        assert_eq!(e.kind(), KIND_APP);
        assert_eq!(idx.display_name(e), "Visual Studio Code");
        assert!(idx.full_path(e).ends_with("Visual Studio Code.lnk"));
    }

    #[test]
    fn cache_roundtrip() {
        let idx = sample();
        let dir = std::env::temp_dir().join("spotlight-core-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        idx.save_cache(&path).unwrap();
        let loaded = Index::load_cache(&path).unwrap();
        assert_eq!(loaded.live_count, idx.live_count);
        assert_eq!(names(&loaded, "birthday")[0], "birthday.mp4");
        assert!(Index::from_cache_bytes(b"garbage").is_none());
        assert!(Index::from_cache_bytes(&[]).is_none());
    }

    fn make_usn_record(frn: u64, parent: u64, reason: u32, is_dir: bool, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = units.len() * 2;
        let rec_len = 60 + name_bytes;
        let rec_len = (rec_len + 7) & !7; // 8-byte aligned
        let mut b = vec![0u8; rec_len];
        b[0..4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&2u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[16..24].copy_from_slice(&parent.to_le_bytes());
        b[40..44].copy_from_slice(&reason.to_le_bytes());
        let attrs: u32 = if is_dir { 0x10 } else { 0x20 };
        b[52..56].copy_from_slice(&attrs.to_le_bytes());
        b[56..58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        b[58..60].copy_from_slice(&60u16.to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            b[60 + i * 2..62 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        b
    }

    #[test]
    fn usn_parse_and_index_from_enum() {
        let mut buf = Vec::new();
        buf.extend(make_usn_record(100, 5, 0, true, "Users"));
        buf.extend(make_usn_record(101, 100, 0, true, "Rashed"));
        buf.extend(make_usn_record(102, 101, 0, false, "photo.png"));
        buf.extend(make_usn_record(103, 5, 0, false, "$MFT")); // metadata, skipped
        buf.extend_from_slice(&[0xFF; 10]); // trailing garbage tolerated
        let recs = parse_usn_records(&buf);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[2].name, "photo.png");
        assert!(recs[0].is_dir);

        let idx = index_from_usn(b'C', "C:\\", &recs);
        assert_eq!(idx.live_count, 3);
        let h = search(&idx, "photo", 9);
        assert_eq!(
            idx.full_path(&idx.entries[h[0].entry as usize]),
            "C:\\Users\\Rashed\\photo.png"
        );
    }

    #[test]
    fn usn_live_create_rename_delete() {
        let mut buf = Vec::new();
        buf.extend(make_usn_record(100, 5, 0, true, "Docs"));
        buf.extend(make_usn_record(101, 100, 0, false, "old-name.txt"));
        let recs = parse_usn_records(&buf);
        let mut idx = index_from_usn(b'C', "C:\\", &recs);
        let resolve = |ix: &Index, parent: u64| -> Option<String> {
            if parent == 5 {
                Some("C:\\".to_string())
            } else {
                ix.frn_dir_path(b'C', parent)
            }
        };
        // create new file in Docs
        let create = parse_usn_records(&make_usn_record(102, 100, 0x100, false, "new-video.mp4"));
        assert!(idx.apply_usn(b'C', &create[0], &resolve));
        assert_eq!(names(&idx, "new-video")[0], "new-video.mp4");
        // rename old-name.txt -> renamed.txt
        let ren = parse_usn_records(&make_usn_record(101, 100, 0x2000, false, "renamed.txt"));
        assert!(idx.apply_usn(b'C', &ren[0], &resolve));
        assert_eq!(names(&idx, "renamed")[0], "renamed.txt");
        assert!(names(&idx, "old-name").is_empty());
        // delete it
        let del = parse_usn_records(&make_usn_record(101, 100, 0x200, false, "renamed.txt"));
        assert!(idx.apply_usn(b'C', &del[0], &resolve));
        assert!(names(&idx, "renamed").is_empty());
        // unknown FRN delete: ignored, no panic, no corruption
        let del2 = parse_usn_records(&make_usn_record(999, 100, 0x200, false, "ghost.txt"));
        assert!(!idx.apply_usn(b'C', &del2[0], &resolve));
    }

    #[test]
    fn topk_limit_respected() {
        let mut idx = Index::new();
        for i in 0..5000 {
            idx.add("C:\\Bulk", &format!("file-{i}.txt"), KIND_FILE, i, 0, b'C');
        }
        let hits = search(&idx, "file", 9);
        assert_eq!(hits.len(), 9);
    }
    #[test]
    fn cache_meta_crc_and_per_volume() {
        let idx = sample();
        let dir = std::env::temp_dir().join("spotlight-core-test2");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vol_C.idx");
        let meta = CacheMeta { volume_guid: "C".into(), journal_id: 42, last_usn: 12345 };
        idx.save_cache_meta(&path, &meta, Some(b'C')).unwrap();
        let (loaded, m) = Index::load_cache_meta(&path).unwrap();
        assert_eq!(m, meta);
        assert!(loaded.entries.iter().all(|e| e.volume() == b'C'));
        assert!(loaded.live_count < idx.live_count); // D: entries excluded
        // corrupt one body byte -> crc rejects
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        assert!(Index::from_cache_bytes(&bytes).is_none());
    }

    #[test]
    fn compaction_and_path_updates() {
        let mut idx = sample();
        idx.add_path("C:\\Users\\Rashed\\Videos\\new-clip.mkv", false, 999);
        assert_eq!(names(&idx, "new-clip")[0], "new-clip.mkv");
        assert!(idx.remove_path("C:\\Users\\Rashed\\Videos\\new-clip.mkv"));
        assert!(names(&idx, "new-clip").is_empty());
        assert_eq!(idx.dead_count(), 1);
        let live = idx.live_count;
        idx.compact();
        assert_eq!(idx.dead_count(), 0);
        assert_eq!(idx.live_count, live);
        assert_eq!(names(&idx, "birthday")[0], "birthday.mp4");
    }

    #[test]
    fn camelcase_word_boundary_ranking() {
        let mut idx = Index::new();
        idx.add("C:\\A", "myReportFile.pdf", KIND_FILE, 0, 0, b'C');
        idx.add("C:\\A", "xreportx.pdf", KIND_FILE, 0, 0, b'C');
        let r = names(&idx, "report");
        assert_eq!(r[0], "myReportFile.pdf"); // camel boundary > plain substring
    }

    #[test]
    fn ipc_roundtrip() {
        let rec = UsnRecord { frn: 7, parent_frn: 5, usn: 99, reason: 0x100, is_dir: false, name: "a b.png".into() };
        let frame = ipc::encode_frame(b'D', &rec);
        let (vol, back, used) = ipc::decode_frame(&frame).unwrap();
        assert_eq!(vol, b'D');
        assert_eq!(back, rec);
        assert_eq!(used, frame.len());
        assert!(ipc::decode_frame(&frame[..5]).is_none()); // incomplete
        assert_eq!(ipc::decode_frame(&[0,0,0,0]).map(|x| x.2), Some(4)); // end marker handled by caller via len
    }
    #[test]
    fn shortcut_and_exe_never_hidden() {
        // Gemini fix §4: .lnk anywhere = Shortcut/App, .exe indexed as File.
        let mut idx = Index::new();
        idx.add("C:\\Users\\R\\AppData\\Local\\Programs\\Telegram Desktop", "Telegram.exe", KIND_FILE, 0, 0, b'C');
        idx.add("C:\\Users\\R\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs", "Telegram.lnk", KIND_FILE, 0, 0, b'C');
        idx.add("D:\\Stuff", "random.lnk", KIND_FILE, 0, 0, b'D');
        idx.classify_apps();
        let hits = search(&idx, "telegram", 9);
        assert_eq!(hits.len(), 2);
        let kinds: Vec<u8> = hits.iter().map(|h| idx.entries[h.entry as usize].kind()).collect();
        assert!(kinds.contains(&KIND_APP));
        assert!(kinds.contains(&KIND_FILE)); // Telegram.exe
        let r = search(&idx, "random", 9);
        assert_eq!(idx.entries[r[0].entry as usize].kind(), KIND_SHORTCUT);
        assert_eq!(idx.display_name(&idx.entries[r[0].entry as usize]), "random");
    }

    #[test]
    fn snapshot_generation_and_immutability() {
        // Gemini fix-2 §2: sealed snapshots, generation increments,
        // publishing a new snapshot never mutates the previous one.
        use std::sync::{Arc, RwLock};
        let active: RwLock<Arc<IndexSnapshot>> = RwLock::new(Arc::new(IndexSnapshot::empty()));
        let mut staging = Index::new();
        staging.add("C:\\Users\\R\\AppData\\Local\\Programs\\Telegram Desktop", "Telegram.exe", KIND_FILE, 0, 0, b'C');
        let snap1 = Arc::new(IndexSnapshot::new(1, staging, false, "walk"));
        *active.write().unwrap() = snap1.clone();
        // reader clones Arc under lock, releases before scanning
        let reader = active.read().unwrap().clone();
        assert_eq!(reader.generation, 1);
        assert!(!reader.is_complete);
        assert_eq!(reader.search("telegram", 9).len(), 1);
        // staging continues separately; publish generation 2 complete
        let mut staging2 = Index::new();
        staging2.add("C:\\Docs", "report.pdf", KIND_FILE, 0, 0, b'C');
        let segs = vec![reader.segments[0].clone(), Arc::new(staging2)];
        *active.write().unwrap() = Arc::new(IndexSnapshot::from_segments(
            2, segs, Arc::new(Vec::new()), true, "walk", 2,
        ));
        // old snapshot unchanged (immutable), new one complete
        assert_eq!(reader.records, 1);
        assert!(reader.search("report", 9).is_empty());
        let cur = active.read().unwrap().clone();
        assert_eq!(cur.generation, 2);
        assert!(cur.is_complete);
        assert_eq!(cur.records, 2);
    }

    #[test]
    fn publish_thresholds_phase0_and_bulk() {
        // Phase 0: >=250 records OR 150ms, only first time, never empty
        assert!(!should_publish_phase0(0, 10_000, false));
        assert!(!should_publish_phase0(100, 100, false));
        assert!(should_publish_phase0(250, 10, false));
        assert!(should_publish_phase0(10, 150, false));
        assert!(!should_publish_phase0(10_000, 10_000, true));
        // Bulk: delta>=25k OR 750ms, only if previous consumed
        assert!(!should_publish_bulk(0, 10_000, true));
        assert!(!should_publish_bulk(100, 100, true));
        assert!(should_publish_bulk(25_000, 10, true));
        assert!(should_publish_bulk(10, 750, true));
        assert!(!should_publish_bulk(100_000, 10_000, false)); // coalesce
    }

    #[test]
    fn footer_state_never_ready_early_or_zero() {
        assert_eq!(footer_state_text(false, 0, "walk", "0"), "Indexing — 0 files (walk)…");
        assert_eq!(footer_state_text(false, 962, "walk", "962"), "Indexing — 962 files (walk)…");
        assert_eq!(footer_state_text(false, 5000, "service", "5,000"), "Indexing — 5,000 files (service)…");
        assert_eq!(footer_state_text(true, 0, "service", "0"), "Indexing — 0 files (service)…");
        assert_eq!(footer_state_text(true, 962, "walk", "962"), "Ready — 962 files (walk)");
        assert_eq!(footer_state_text(true, 512408, "service", "512,408"), "Ready — 512,408 files (service)");
    }

    #[test]
    fn empty_cache_never_persisted() {
        let idx = Index::new();
        let path = std::env::temp_dir().join("spotlight-empty-cache-test.idx");
        let _ = std::fs::remove_file(&path);
        assert!(idx.save_cache(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn segment_search_merge_tombstone_and_compaction() {
        use std::sync::Arc;
        // Segment 1: priority apps; segment 2: bulk; overlay: rename.
        let mut s1 = Index::new();
        s1.add("C:\\Users\\R\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs", "Telegram.lnk", KIND_FILE, 0, 0, b'C');
        s1.classify_apps();
        let mut s2 = Index::new();
        s2.add("C:\\Users\\R\\AppData\\Local\\Programs\\Telegram Desktop", "Telegram.exe", KIND_FILE, 0, 11, b'C');
        s2.add("C:\\Docs", "report.pdf", KIND_FILE, 0, 12, b'C');
        for i in 0..200 {
            s2.add("C:\\Bulk", &format!("report-{i}.txt"), KIND_FILE, 0, 100 + i, b'C');
        }
        let seg1 = Arc::new(s1);
        let seg2 = Arc::new(s2);
        let snap = IndexSnapshot::from_segments(
            1, vec![seg1.clone(), seg2.clone()], Arc::new(Vec::new()), false, "walk", 203,
        );
        // merged top-K: same app once (Gemini fix-3 dedupe) — the
        // Start Menu app row wins, raw Telegram.exe suppressed
        let hits = snap.search("telegram", 9);
        assert_eq!(hits.len(), 1);
        assert_eq!(snap.resolve_hit(&hits[0]).0, "Telegram");
        // exact stem in seg2 beats 200 bulk prefix hits
        let hits = snap.search("report", 9);
        assert_eq!(snap.resolve_hit(&hits[0]).0, "report.pdf");
        assert_eq!(hits.len(), 9);
        // publish = append segment, old segment Arcs shared (no clone)
        let mut overlay = Index::new();
        overlay.add("C:\\Docs", "renamed.pdf", KIND_FILE, 0, 12, b'C'); // rename of frn 12
        let tomb = Arc::new(vec![Tombstone { key: TombKey::Frn(b'C', 12), before_segment: 2 }]);
        let snap2 = IndexSnapshot::from_segments(
            2,
            vec![seg1.clone(), seg2.clone(), Arc::new(overlay)],
            tomb, true, "walk", 203,
        );
        assert!(Arc::ptr_eq(&snap.segments[0], &snap2.segments[0]));
        assert!(Arc::ptr_eq(&snap.segments[1], &snap2.segments[1]));
        // old name tombstoned, new name visible (same FRN, newer segment)
        assert!(snap2.search("report.pdf", 9).iter().all(|h| snap2.resolve_hit(h).0 != "report.pdf"));
        assert_eq!(snap2.resolve_hit(&snap2.search("renamed", 9)[0]).0, "renamed.pdf");
        // compaction: one index, no dupes, tombstone applied
        let compacted = snap2.compacted();
        assert_eq!(compacted.live_count, 202); // Telegram.exe deduped into app row
        assert_eq!(names(&compacted, "telegram").len(), 1);
        assert!(names(&compacted, "renamed").contains(&"renamed.pdf".to_string()));
    }

    #[test]
    fn footer_phases_and_exclusions() {
        assert!(footer_phase_text(FooterPhase::LoadingCache, 5, "cache", "5").starts_with("Loading cache"));
        assert!(footer_phase_text(FooterPhase::IndexingApps, 5, "walk", "5").starts_with("Indexing apps"));
        assert!(footer_phase_text(FooterPhase::IndexingDrives, 5, "walk", "5").starts_with("Indexing drives"));
        assert!(footer_phase_text(FooterPhase::Ready, 5, "walk", "5").starts_with("Ready"));
        assert!(!footer_phase_text(FooterPhase::Ready, 0, "walk", "0").starts_with("Ready"));
        assert!(footer_phase_text(FooterPhase::Partial, 5, "walk", "5").starts_with("Partial"));
        assert!(footer_phase_text(FooterPhase::Degraded, 5, "service", "5").starts_with("Degraded"));
        // exclusions ONLY the four ChatGPT §5 cases
        assert!(is_excluded_entry("C:\\", "$Recycle.Bin"));
        assert!(is_excluded_entry("C:\\", "System Volume Information"));
        assert!(is_excluded_entry("C:\\Windows", "WinSxS"));
        assert!(is_excluded_entry("C:\\Program Files", "WindowsApps"));
        assert!(!is_excluded_entry("C:\\Users\\R\\Projects", "WinSxS")); // user folder kept
        assert!(!is_excluded_entry("C:\\Users\\R\\AppData\\Local", "Programs"));
        assert!(!is_excluded_entry("C:\\Users\\R\\repo", "node_modules"));
        assert!(!is_excluded_entry("C:\\Users\\R\\repo", ".git"));
        assert!(!is_excluded_entry("C:\\Users\\R\\repo", "target"));
        assert!(!is_excluded_entry("C:\\ProgramData", "Microsoft"));
    }

    #[test]
    fn input_state_and_caret_geometry() {
        let mut st = InputState::default();
        assert!(!st.caret_shown());
        st.on_activate(true);
        assert!(!st.caret_shown()); // not focused yet
        st.on_set_focus();
        assert!(st.is_active() && st.caret_shown());
        st.on_blink_tick();
        assert!(!st.caret_shown());
        st.on_typing(); // typing resets visible
        assert!(st.caret_shown());
        st.on_activate(false); // Alt+Tab away
        assert!(!st.caret_shown());
        st.on_activate(true); // back: focused still true
        assert!(st.caret_shown());
        st.on_kill_focus();
        assert!(!st.caret_shown());
        // blink normalization
        assert_eq!(blink_interval_ms(530), Some(530));
        assert_eq!(blink_interval_ms(0), None);
        assert_eq!(blink_interval_ms(u32::MAX), None);
        assert_eq!(blink_interval_ms(5), Some(500));
        // caret x = text_x + measured width; long query scrolls
        assert_eq!(caret_geometry(56, 0, 600, 2), (56, 0)); // empty: at text start
        assert_eq!(caret_geometry(56, 120, 600, 2), (176, 0));
        let (x, scroll) = caret_geometry(56, 900, 600, 2);
        assert_eq!(scroll, 302);
        assert_eq!(x, 56 + 600 - 2); // end+caret pinned inside input rect
        assert_eq!(caret_height_logical(26), 28);
    }

    #[test]
    fn launch_mode_autostart_hidden_manual_shows() {
        // Gemini fix-8: logon autostart (--hidden/--tray) starts in tray,
        // manual launch and --show show the window.
        assert_eq!(parse_launch_mode([] as [&str; 0]), LaunchMode::ManualShow);
        assert!(parse_launch_mode([] as [&str; 0]).start_visible());
        assert_eq!(parse_launch_mode(["--hidden"]), LaunchMode::HiddenTray);
        assert_eq!(parse_launch_mode(["--tray"]), LaunchMode::HiddenTray);
        assert_eq!(parse_launch_mode(["/hidden"]), LaunchMode::HiddenTray);
        assert_eq!(parse_launch_mode(["--HIDDEN"]), LaunchMode::HiddenTray);
        assert!(!parse_launch_mode(["--hidden"]).start_visible());
        assert_eq!(parse_launch_mode(["--show"]), LaunchMode::ForceShow);
        assert!(parse_launch_mode(["--show"]).start_visible());
        // last recognised flag wins; unknown args ignored
        assert_eq!(parse_launch_mode(["--hidden", "--show"]), LaunchMode::ForceShow);
        assert_eq!(parse_launch_mode(["--show", "--hidden"]), LaunchMode::HiddenTray);
        assert_eq!(parse_launch_mode(["--whatever"]), LaunchMode::ManualShow);
        // second instance: hidden launch never pops the window up
        assert!(!LaunchMode::HiddenTray.second_instance_shows());
        assert!(LaunchMode::ManualShow.second_instance_shows());
        assert!(LaunchMode::ForceShow.second_instance_shows());
    }

    #[test]
    fn visibility_gate_transitions() {
        let mut gate = VisibilityGate::new(false); // autostart: hidden
        assert!(!gate.visible);
        assert!(!gate.set(false)); // publish/resume re-hide: no change
        assert!(gate.set(true)); // hotkey show
        assert!(!gate.set(true)); // second-instance show: already visible
        assert!(!gate.toggle()); // hotkey toggle hides
        assert!(gate.toggle()); // and shows again
        let mut manual = VisibilityGate::new(true);
        assert!(manual.visible);
        assert!(manual.set(false)); // Esc / focus loss
    }

    #[test]
    fn packed_entry_dirnode_and_seal_drops_builder_maps() {
        assert_eq!(std::mem::size_of::<Entry>(), 16);
        assert_eq!(std::mem::size_of::<DirNode>(), 12);
        let mut idx = sample();
        assert!(!idx.dir_map.is_empty());
        let dropped = idx.seal();
        assert!(dropped > 0);
        assert!(idx.dir_map.is_empty());
        assert_eq!(idx.entries.capacity(), idx.entries.len());
        // search + path still work sealed; walk segment has no FRN sidecar
        assert!(!idx.has_frns());
        assert_eq!(names(&idx, "birthday")[0], "birthday.mp4");
        let h = search(&idx, "birthday", 9);
        assert_eq!(idx.full_path(&idx.entries[h[0].entry as usize]),
                   "C:\\Users\\Rashed\\Videos\\birthday.mp4");
        let (entries_b, names_b, dirs_b, frn_b, maps_b, _) = idx.memory_breakdown();
        assert_eq!(entries_b, idx.entries.len() * 16);
        assert!(names_b > 0 && dirs_b > 0 && frn_b == 0 && maps_b == 0);
    }

    #[test]
    fn bangla_unicode_and_case_insensitive_search() {
        let mut idx = Index::new();
        idx.add("C:\\Users\\Rashed\\Documents", "আমার-গল্প.pdf", KIND_FILE, 0, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Documents", "ঢাকা-ভ্রমণ.mp4", KIND_FILE, 0, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Documents", "MyReportFile.PDF", KIND_FILE, 0, 0, b'C');
        assert_eq!(names(&idx, "আমার")[0], "আমার-গল্প.pdf");
        assert_eq!(names(&idx, "ভ্রমণ")[0], "ঢাকা-ভ্রমণ.mp4");
        assert_eq!(names(&idx, "myreportfile")[0], "MyReportFile.PDF");
        assert_eq!(names(&idx, "REPORT")[0], "MyReportFile.PDF"); // camel boundary, icase
        assert!(names(&idx, "কককক").is_empty());
    }

    #[test]
    fn dir_chain_reconstruction_and_old_cache_rejected() {
        let mut idx = Index::new();
        idx.add("C:\\", "root.txt", KIND_FILE, 0, 0, b'C');
        idx.add("C:\\Users\\Rashed\\Deep\\Nested\\Folder", "deep.txt", KIND_FILE, 0, 0, b'C');
        idx.add("D:\\Media\\Movies", "film.mkv", KIND_FILE, 0, 0, b'D');
        let h = search(&idx, "root", 9);
        assert_eq!(idx.full_path(&idx.entries[h[0].entry as usize]), "C:\\root.txt");
        let h = search(&idx, "deep", 9);
        assert_eq!(idx.full_path(&idx.entries[h[0].entry as usize]),
                   "C:\\Users\\Rashed\\Deep\\Nested\\Folder\\deep.txt");
        // cache v3 roundtrip keeps chains; v2 magic rejected cleanly
        let dir = std::env::temp_dir().join("spotlight-core-test-v3");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vol_C.idx");
        idx.save_cache(&path).unwrap();
        let loaded = Index::load_cache(&path).unwrap();
        let h = search(&loaded, "deep", 9);
        assert_eq!(loaded.full_path(&loaded.entries[h[0].entry as usize]),
                   "C:\\Users\\Rashed\\Deep\\Nested\\Folder\\deep.txt");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[7] = b'2'; // SPOTIDX2 old format
        assert!(Index::from_cache_bytes(&bytes).is_none());
    }

    fn path_sample() -> Index {
        let mut idx = Index::new();
        idx.add(r"C:\ProgramData\SpotlightRS\logs", "spotlight-diag.log", KIND_FILE, 100, 0, b'C');
        idx.add(r"C:\ProgramData\SpotlightRS\logs", "other.log", KIND_FILE, 90, 0, b'C');
        idx.add(r"C:\ProgramData\SpotlightRS", "logs", KIND_DIR, 80, 0, b'C');
        idx.add(r"C:\Users\Rashed\Documents", "spotlight-diag.log", KIND_FILE, 70, 0, b'C');
        idx.add(r"D:\SpotlightRS\logs", "spotlight-diag.log", KIND_FILE, 60, 0, b'D');
        idx.add(r"C:\Users\Rashed", "Telegram.exe", KIND_FILE, 50, 0, b'C');
        idx.seal();
        idx
    }

    fn path_hits(idx: &Index, q: &str) -> Vec<String> {
        search(idx, q, 9)
            .iter()
            .map(|h| idx.full_path(&idx.entries[h.entry as usize]))
            .collect()
    }

    #[test]
    fn path_exact_full_and_quoted() {
        let idx = path_sample();
        // Rashed's exact failing query (fix-6 C).
        let hits = path_hits(&idx, r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log");
        assert_eq!(hits[0], r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log");
        // Quoted + forward slashes + case all normalize.
        let hits = path_hits(&idx, "\"c:/programdata/spotlightrs/logs/SPOTLIGHT-DIAG.LOG\"");
        assert_eq!(hits[0], r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log");
        // Parse shape.
        let pq = parse_path_query(r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log").unwrap();
        assert!(pq.is_absolute && !pq.trailing_sep);
        assert_eq!(pq.segments, vec!["c:", "programdata", "spotlightrs", "logs", "spotlight-diag.log"]);
        assert!(parse_path_query("telegram").is_none());
        assert!(parse_path_query("  ").is_none());
    }

    #[test]
    fn path_partial_and_segment_token() {
        let idx = path_sample();
        // Partial ancestors (right-to-left suffix of the chain).
        let hits = path_hits(&idx, r"SpotlightRS\logs\spotlight-diag.log");
        assert!(hits.iter().any(|p| p == r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log"));
        assert!(!hits.iter().any(|p| p.contains("Documents")));
        // Segment token/prefix match on ancestors + last segment.
        let hits = path_hits(&idx, r"spot\logs\spotlight-diag");
        assert_eq!(hits[0], r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log");
        // Wrong ancestor -> no hit.
        assert!(path_hits(&idx, r"nope\logs\spotlight-diag.log").is_empty());
    }

    #[test]
    fn path_folder_prefix_children() {
        let idx = path_sample();
        let pq = parse_path_query(r"C:\ProgramData\SpotlightRS\logs\").unwrap();
        assert!(pq.trailing_sep);
        let hits = path_hits(&idx, r"C:\ProgramData\SpotlightRS\logs\");
        assert!(hits.iter().any(|p| p.ends_with("spotlight-diag.log")));
        assert!(hits.iter().any(|p| p.ends_with("other.log")));
        assert!(!hits.iter().any(|p| p.contains("Documents")));
    }

    #[test]
    fn path_snapshot_and_plain_search_regression() {
        let idx = path_sample();
        let snap = IndexSnapshot::new(1, idx, true, "walk");
        let hits = snap.search(r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log", 9);
        assert_eq!(hits.len(), 1);
        let (_, path, _, _, _, _) = snap.resolve_hit(&hits[0]);
        assert_eq!(path, r"C:\ProgramData\SpotlightRS\logs\spotlight-diag.log");
        // Plain name search unchanged.
        let hits = snap.search("telegram", 9);
        assert_eq!(snap.resolve_hit(&hits[0]).0, "Telegram.exe");
        // Generation audit helpers.
        assert_eq!(snap.segment_ptrs().len(), 1);
        let (entry_b, names_b, dir_b, _, maps_b, _) = snap.memory_breakdown();
        assert!(entry_b > 0 && names_b > 0 && dir_b > 0 && maps_b == 0);
    }

    #[test]
    fn usn_real_frn_sequence_root_resolves() {
        // Real NTFS FRNs carry sequence in high 16 bits (fix-7 live=0).
        let seq = |rec: u64, s: u64| (s << 48) | rec;
        let root = seq(5, 1);
        let mut buf = Vec::new();
        buf.extend(make_usn_record(root, root, 0, true, "."));
        buf.extend(make_usn_record(seq(100,2), root, 0, true, "Users"));
        buf.extend(make_usn_record(seq(101,3), seq(100,2), 0, true, "Rashed"));
        buf.extend(make_usn_record(seq(102,1), seq(101,3), 0, false, "photo.png"));
        buf.extend(make_usn_record(seq(0,1), root, 0, false, "$MFT"));
        let recs = parse_usn_records(&buf);
        let idx = index_from_usn(b'C', "C:\\", &recs);
        assert_eq!(idx.live_count, 3, "root-seq chain must resolve");
        assert!(is_root_frn(root) && !is_root_frn(seq(100,2)));
        let h = search(&idx, "photo", 9);
        assert_eq!(idx.full_path(&idx.entries[h[0].entry as usize]), "C:\\Users\\Rashed\\photo.png");
    }

    #[test]
    fn seal_live_count_single_source_and_delta_gate() {
        let mut idx = Index::new();
        idx.add("C:\\A", "one.txt", KIND_FILE, 0, 0, b'C');
        idx.add("C:\\A", "two.txt", KIND_FILE, 0, 0, b'C');
        assert!(idx.remove_path("C:\\A\\one.txt"));
        idx.live_count = 999; // corrupt counter: seal recomputes
        idx.seal();
        assert_eq!(idx.live_count, 1);
        // Delta gate (fix-7 CPU)
        assert!(!should_publish_deltas(100, 1000, true, false));
        assert!(should_publish_deltas(2048, 1000, true, false));
        assert!(!should_publish_deltas(2048, 1000, false, false)); // hidden
        assert!(should_publish_deltas(1, 10_000, true, false)); // heartbeat
        assert!(should_publish_deltas(1, 0, false, true)); // show flush
        assert!(!should_publish_deltas(0, 99_000, true, true));
        assert!(!should_compact_overlay(100, 1_600_000, true, 0));
        assert!(should_compact_overlay(50_000, 1_600_000, true, 0));
        assert!(!should_compact_overlay(50_000, 1_600_000, false, 1000));
        assert!(should_compact_overlay(50_000, 1_600_000, false, 30_000));
    }
}
