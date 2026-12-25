//! Indexing threads (Gemini A/B/D/G + fix-2 + ChatGPT walking):
//! cache load -> Tier 1 svc pipe (USN enum + journal deltas) -> Tier 2
//! no-admin parallel walk + ReadDirectoryChangesW live deltas.
//! Publishing seals immutable segments (ChatGPT §6): snapshot =
//! Vec<Arc<Index>> segments, publish clones only that Vec, never the
//! whole arena. UI thread never blocks on indexing.

use spotlight_common::diag;
use spotlight_common::ipc::{decode_frame2, service_index_acceptable, Frame, PIPE_NAME};
use spotlight_common::{
    footer_phase_text, footer_state_text, is_excluded_entry, is_root_frn, should_compact_overlay,
    should_publish_bulk, should_publish_deltas, should_publish_phase0, CacheMeta, FooterPhase,
    Index, IndexSnapshot, TombKey, Tombstone, UsnIndexBuilder, UsnRecord, KIND_APP, KIND_DIR,
    KIND_FILE, KIND_SHORTCUT, PENDING_DELTA_CAP,
};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HWND};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, GetDriveTypeW, GetLogicalDrives, ReadDirectoryChangesW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_NOTIFY_CHANGE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_SEARCH_DONE: u32 = WM_APP + 1;
pub const WM_APP_STATUS: u32 = WM_APP + 2;
pub const WM_APP_SHOW: u32 = WM_APP + 3;

static NEEDS_RESYNC: AtomicBool = AtomicBool::new(false);
static PENDING_DELTAS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());
static LAST_DELTA_FLUSH: Mutex<Option<std::time::Instant>> = Mutex::new(None);

pub struct Shared {
    /// Active published snapshot: readers clone the Arc under a
    /// microsecond lock, release before scanning. Never mutated.
    pub snapshot: RwLock<Arc<IndexSnapshot>>,
    generation: AtomicU64,
    consumed_generation: AtomicU64,
    /// Index-build epoch: a rescan bumps it, cancelling stale walk /
    /// pipe work between batches (ChatGPT §1 cancellation).
    epoch: AtomicU64,
    pub status: Mutex<String>,
    pub hwnd: AtomicUsize,
    pub rescanning: AtomicBool,
    pub window_visible: AtomicBool,
    publish_count: AtomicU64,
    last_idle_stats: Mutex<Option<std::time::Instant>>,
    watchers_started: AtomicBool,
    /// Cache segments kept searchable during reconcile (ChatGPT §7):
    /// incomplete walk/service publishes prepend these so second-launch
    /// search never regresses to a partial count; cleared at Ready.
    cache_segments: RwLock<Vec<Arc<Index>>>,
    cache_records: AtomicUsize,
    /// Dedicated AppIndex segment (Gemini fix-3): published FIRST,
    /// prepended to every snapshot so apps are searchable <1s and
    /// never disappear during walk/service reconcile.
    app_segment: RwLock<Option<Arc<Index>>>,
    app_count: AtomicUsize,
    /// Last base publish (segments before app/cache prepend) so an
    /// app-segment refresh can republish without losing walk state.
    last_base: Mutex<Option<(Vec<Arc<Index>>, Arc<Vec<Tombstone>>, bool, &'static str, usize, Option<FooterPhase>, Option<u64>)>>,
    /// Retire thread (fix-4): old generations drop here, never on
    /// UI/search threads; HeapCompact after major drops.
    drop_tx: crossbeam_channel::Sender<Retire>,
    /// [MEM_AUDIT] throttle (fix-6 B).
    last_audit: Mutex<Option<std::time::Instant>>,
    last_delayed_audit: Mutex<Option<std::time::Instant>>,
    started: std::time::Instant,
    timing_logged: Mutex<HashSet<&'static str>>,
}

enum Retire {
    Snapshot(Arc<IndexSnapshot>),
    Segments(Vec<Arc<Index>>, &'static str),
}

/// (working set MB, private MB) via GetProcessMemoryInfo (fix-6 B).
fn process_memory_mb() -> (f64, f64) {
    unsafe {
        let mut counters =
            windows::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS_EX::default();
        counters.cb = std::mem::size_of_val(&counters) as u32;
        let ok = windows::Win32::System::ProcessStatus::K32GetProcessMemoryInfo(
            windows::Win32::System::Threading::GetCurrentProcess(),
            &mut counters as *mut _ as *mut _,
            counters.cb,
        );
        if ok.0 == 0 {
            return (0.0, 0.0);
        }
        (
            counters.WorkingSetSize as f64 / 1_048_576.0,
            counters.PrivateUsage as f64 / 1_048_576.0,
        )
    }
}

fn heap_compact() {
    unsafe {
        if let Ok(heap) = windows::Win32::System::Memory::GetProcessHeap() {
            let _ = windows::Win32::System::Memory::HeapCompact(heap, windows::Win32::System::Memory::HEAP_FLAGS(0));
        }
    }
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        let (drop_tx, drop_rx) = crossbeam_channel::unbounded::<Retire>();
        std::thread::spawn(move || {
            while let Ok(item) = drop_rx.recv() {
                match item {
                    Retire::Snapshot(snap) => {
                        let bytes = snap.memory_estimate();
                        let gen = snap.generation;
                        let records = snap.records;
                        drop(snap);
                        diag::log_line(
                            "SEG",
                            &format!("retire gen={gen} records={records} bytes={bytes}"),
                        );
                    }
                    Retire::Segments(segs, why) => {
                        let bytes: usize = segs.iter().map(|x| x.memory_estimate()).sum();
                        let n = segs.len();
                        drop(segs);
                        diag::log_line(
                            "SEG",
                            &format!("retire {why} segments={n} bytes={bytes}"),
                        );
                    }
                }
                heap_compact();
            }
        });
        Arc::new(Shared {
            drop_tx,
            snapshot: RwLock::new(Arc::new(IndexSnapshot::empty())),
            generation: AtomicU64::new(0),
            consumed_generation: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            status: Mutex::new(footer_phase_text(FooterPhase::IndexingApps, 0, "walk", "0")),
            hwnd: AtomicUsize::new(0),
            rescanning: AtomicBool::new(false),
            window_visible: AtomicBool::new(false),
            publish_count: AtomicU64::new(0),
            last_idle_stats: Mutex::new(None),
            watchers_started: AtomicBool::new(false),
            cache_segments: RwLock::new(Vec::new()),
            cache_records: AtomicUsize::new(0),
            app_segment: RwLock::new(None),
            app_count: AtomicUsize::new(0),
            last_base: Mutex::new(None),
            last_audit: Mutex::new(None),
            last_delayed_audit: Mutex::new(None),
            started: std::time::Instant::now(),
            timing_logged: Mutex::new(HashSet::new()),
        })
    }

    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        self.snapshot.read().unwrap().clone()
    }

    pub fn next_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn epoch_current(&self, epoch: u64) -> bool {
        self.epoch.load(Ordering::SeqCst) == epoch
    }

    /// T0..T7 timing line, once per label, real measured ms (ChatGPT §8).
    pub fn log_timing(&self, label: &'static str) {
        if self.timing_logged.lock().unwrap().insert(label) {
            diag::log_line(
                "UI",
                &format!(
                    "TIMING {label} elapsed_ms={}",
                    self.started.elapsed().as_millis()
                ),
            );
        }
    }

    /// Seal + swap a segmented snapshot. Clones only Vec<Arc<Index>>.
    /// Returns 0 when `epoch` is stale (superseded by a rescan).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_segments(
        &self,
        segments: Vec<Arc<Index>>,
        tombstones: Arc<Vec<Tombstone>>,
        is_complete: bool,
        source_tag: &'static str,
        records: usize,
        phase: Option<FooterPhase>,
        epoch: Option<u64>,
    ) -> u64 {
        if let Some(e) = epoch {
            if !self.epoch_current(e) {
                return 0;
            }
        }
        *self.last_base.lock().unwrap() = Some((
            segments.clone(),
            tombstones.clone(),
            is_complete,
            source_tag,
            records,
            phase,
            epoch,
        ));
        let app_seg = self.app_segment.read().unwrap().clone();
        let apps_n = self.app_count.load(Ordering::SeqCst);
        let (segments, records) = if !is_complete && source_tag != "cache" {
            // Fix-4 lifecycle: once staging reaches the cached count,
            // retire gen0 cache immediately — never hold cache +
            // staging + compacted (three generations) at once.
            if records >= self.cache_records.load(Ordering::SeqCst)
                && self.cache_records.load(Ordering::SeqCst) > 0
            {
                let old_cache = std::mem::take(&mut *self.cache_segments.write().unwrap());
                if !old_cache.is_empty() {
                    let _ = self.drop_tx.send(Retire::Segments(old_cache, "cache-gen0"));
                }
                self.cache_records.store(0, Ordering::SeqCst);
                (segments, records)
            } else if self.cache_segments.read().unwrap().is_empty() {
                (segments, records)
            } else {
                let cache = self.cache_segments.read().unwrap();
                // Cache stays searchable while reconcile builds; search
                // dedupes by path/FRN, newest segment wins. Footer
                // count never regresses below the cached total.
                let mut merged = cache.clone();
                merged.extend(segments);
                let records = records.max(self.cache_records.load(Ordering::SeqCst));
                (merged, records)
            }
        } else {
            if is_complete {
                let old_cache = std::mem::take(&mut *self.cache_segments.write().unwrap());
                if !old_cache.is_empty() {
                    let _ = self.drop_tx.send(Retire::Segments(old_cache, "cache-complete"));
                }
                self.cache_records.store(0, Ordering::SeqCst);
            }
            (segments, records)
        };
        // AppIndex segment always first (Gemini fix-3).
        let (segments, records) = match &app_seg {
            Some(app) if !segments.iter().any(|x| Arc::ptr_eq(x, app)) => {
                let mut merged = vec![app.clone()];
                merged.extend(segments);
                (merged, records + apps_n)
            }
            _ => (segments, records),
        };
        self.publish_count.fetch_add(1, Ordering::SeqCst);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let snap = Arc::new(IndexSnapshot::from_segments(
            generation,
            segments,
            tombstones,
            is_complete,
            source_tag,
            records,
        ));
        let n_segments = snap.segments.len();
        let old_snap = std::mem::replace(&mut *self.snapshot.write().unwrap(), snap);
        if old_snap.generation != 0 || old_snap.records > 0 {
            let _ = self.drop_tx.send(Retire::Snapshot(old_snap));
        }
        diag::log_line(
            "UI",
            &format!(
                "PUBLISH generation={generation} records={records} segments={n_segments} complete={is_complete} source={source_tag}"
            ),
        );
        let mut text = match phase {
            Some(p) => footer_phase_text(p, records, source_tag, &fmt_count(records)),
            None => footer_state_text(is_complete, records, source_tag, &fmt_count(records)),
        };
        if apps_n > 0 {
            text.push_str(&format!(" • apps={apps_n}"));
        }
        self.set_status(text);
        if is_complete {
            self.log_mem_audit("ready", false);
        }
        generation
    }

    pub fn log_idle_stats(&self, pending: usize, overlay: usize, force: bool) {
        {
            let mut last = self.last_idle_stats.lock().unwrap();
            if !force {
                if let Some(t) = *last {
                    if t.elapsed() < std::time::Duration::from_secs(60) { return; }
                }
            }
            *last = Some(std::time::Instant::now());
        }
        let snap = self.snapshot();
        diag::log_line("IDLE_STATS", &format!(
            "visible={} publishes_total={} pending={pending} overlay={overlay} segments={} records={} needs_resync={}",
            self.window_visible.load(Ordering::SeqCst),
            self.publish_count.load(Ordering::SeqCst),
            snap.segments.len(), snap.records,
            NEEDS_RESYNC.load(Ordering::SeqCst)));
    }

    pub fn mark_consumed(&self, generation: u64) {
        self.consumed_generation.fetch_max(generation, Ordering::SeqCst);
    }

    pub fn prev_consumed(&self, generation: u64) -> bool {
        generation == 0
            || self.hwnd.load(Ordering::SeqCst) == 0
            || self.consumed_generation.load(Ordering::SeqCst) >= generation
    }

    pub fn set_status(&self, text: String) {
        *self.status.lock().unwrap() = text;
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd as *mut _),
                    WM_APP_STATUS,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
    }

    pub fn set_phase(&self, phase: FooterPhase, source_tag: &str) {
        let n = self.live_count();
        self.set_status(footer_phase_text(phase, n, source_tag, &fmt_count(n)));
    }

    pub fn live_count(&self) -> usize {
        self.snapshot.read().unwrap().records
    }

    /// [MEM_AUDIT] (fix-6 B): working set + private bytes from
    /// GetProcessMemoryInfo, itemized index bytes, icon bytes, and
    /// retained-generation proof. active_gens=1 means no segment
    /// Arc is held outside the active snapshot (last_base / cache /
    /// app segment all point at snapshot segments). Throttled to
    /// 30s unless forced (after compaction / ready+10s).
    pub fn log_mem_audit(&self, tag: &str, force: bool) {
        {
            let mut last = self.last_audit.lock().unwrap();
            if !force {
                if let Some(t) = *last {
                    if t.elapsed() < std::time::Duration::from_secs(30) {
                        return;
                    }
                }
            }
            *last = Some(std::time::Instant::now());
        }
        let snap = self.snapshot();
        let (entry_b, names_b, dir_b, _frn_b, _maps_b, _app_b) = snap.memory_breakdown();
        let active: std::collections::HashSet<usize> =
            snap.segment_ptrs().into_iter().collect();
        let mut extra = 0usize;
        if let Some((segs, _, _, _, _, _, _)) = self.last_base.lock().unwrap().as_ref() {
            extra += segs
                .iter()
                .filter(|x| !active.contains(&(Arc::as_ptr(x) as usize)))
                .count();
        }
        extra += self
            .cache_segments
            .read()
            .unwrap()
            .iter()
            .filter(|x| !active.contains(&(Arc::as_ptr(x) as usize)))
            .count();
        if let Some(app) = self.app_segment.read().unwrap().as_ref() {
            if !active.contains(&(Arc::as_ptr(app) as usize)) {
                extra += 1;
            }
        }
        let active_gens = 1 + usize::from(extra > 0);
        let (ws_mb, priv_mb) = process_memory_mb();
        diag::log_line(
            "MEM_AUDIT",
            &format!(
                "tag={tag} ws_mb={ws_mb:.1} priv_mb={priv_mb:.1} entry={entry_b} names={names_b} dir={dir_b} icon={} active_gens={active_gens} extra_segments={extra} segments={} records={}",
                crate::apps_win::icon_cache_bytes(),
                snap.segments.len(),
                snap.records
            ),
        );
    }

    /// Schedule the ready+10s audit (fix-6 B cap check after idle
    /// settle), at most once per 60s.
    fn schedule_delayed_audit(self: &Arc<Self>) {
        {
            let mut last = self.last_delayed_audit.lock().unwrap();
            if let Some(t) = *last {
                if t.elapsed() < std::time::Duration::from_secs(60) {
                    return;
                }
            }
            *last = Some(std::time::Instant::now());
        }
        let shared = self.clone();
        let _ = std::thread::Builder::new()
            .name("spotlight-mem-audit".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(10));
                heap_compact();
                shared.log_mem_audit("ready+10s", true);
            });
    }

    /// Swap in a fresh AppIndex segment and republish the current
    /// base snapshot with it prepended (Gemini fix-3 refresh).
    pub fn publish_app_segment(&self, segment: Arc<Index>, count: usize) {
        let old = self.app_segment.write().unwrap().replace(segment);
        self.app_count.store(count, Ordering::SeqCst);
        let base = self.last_base.lock().unwrap().clone();
        match base {
            Some((segments, tombstones, is_complete, source_tag, records, phase, epoch)) => {
                // Drop the previous app segment if a watcher publish
                // had baked it into the base; new one is prepended.
                let segments: Vec<Arc<Index>> = match &old {
                    Some(old) => segments
                        .into_iter()
                        .filter(|x| !Arc::ptr_eq(x, old))
                        .collect(),
                    None => segments,
                };
                self.publish_segments(
                    segments, tombstones, is_complete, source_tag, records, phase, epoch,
                );
            }
            None => {
                // Apps before anything else: searchable immediately,
                // footer Indexing apps (never Ready early).
                self.publish_segments(
                    Vec::new(),
                    Arc::new(Vec::new()),
                    false,
                    "walk",
                    0,
                    Some(FooterPhase::IndexingApps),
                    None,
                );
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn fixed_drives() -> Vec<u8> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u8 {
        if mask & (1u32 << i) == 0 {
            continue;
        }
        let root = wide(&format!("{}:\\", (b'A' + i) as char));
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == 3 {
            out.push(b'A' + i); // DRIVE_FIXED; network/removable excluded (Gemini H)
        }
    }
    out
}

fn cache_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("SpotlightRS")
}

/// Load per-volume caches (Gemini D / ChatGPT §7) so second launch
/// searches instantly while reconcile builds in the background.
/// Corrupt / schema-mismatched / empty caches are rejected by the
/// loader (CRC + header validation) and rebuilt.
fn load_caches(shared: &Arc<Shared>) -> bool {
    shared.set_phase(FooterPhase::LoadingCache, "cache");
    let dir = cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    let mut segments: Vec<Arc<Index>> = Vec::new();
    let mut records = 0usize;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with("vol_") && name.ends_with(".idx") {
            if let Some((idx, meta)) = Index::load_cache_meta(&e.path()) {
                diag::log_line(
                    "UI",
                    &format!(
                        "CACHE file={name} records={} volume_guid={} journal_id={} last_usn={}",
                        idx.live_count, meta.volume_guid, meta.journal_id, meta.last_usn
                    ),
                );
                records += idx.live_count;
                let mut idx = idx;
                idx.seal();
                segments.push(Arc::new(idx));
            } else {
                diag::log_line("UI", &format!("CACHE file={name} invalid/corrupt -> rebuild"));
            }
        }
    }
    if records > 0 {
        diag::log_line("UI", &format!("CACHE loaded records={records}"));
        shared.log_timing("T1_cache_loaded");
        *shared.cache_segments.write().unwrap() = segments.clone();
        shared.cache_records.store(records, Ordering::SeqCst);
        // Publish immediately (searchable), background reconcile follows;
        // footer stays non-Ready until the fresh run completes.
        shared.publish_segments(
            segments,
            Arc::new(Vec::new()),
            false,
            "cache",
            records,
            Some(FooterPhase::Reconciling),
            None,
        );
        true
    } else {
        false
    }
}

fn save_caches(shared: &Arc<Shared>, index: &Index) {
    let dir = cache_dir();
    let mut volumes: Vec<u8> = Vec::new();
    for e in &index.entries {
        if e.volume() != 0 && !volumes.contains(&e.volume()) {
            volumes.push(e.volume());
        }
    }
    for v in volumes {
        let meta = CacheMeta {
            volume_guid: (v as char).to_string(),
            journal_id: 0,
            last_usn: 0,
        };
        let path = dir.join(format!("vol_{}.idx", v as char));
        // Atomic temp+replace inside save_cache_meta (ChatGPT §7).
        let _ = index.save_cache_meta(&path, &meta, Some(v));
    }
    shared.log_timing("T7_cache_commit");
}

pub fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Entry point: load cache, then build fresh index (svc pipe or walk).
pub fn start(shared: Arc<Shared>) {
    diag::ensure_log_dir();
    diag::log_line("UI", &format!("start version={}", env!("CARGO_PKG_VERSION")));
    shared.log_timing("T0_start");
    // AppIndex segment first (<1s target, Gemini fix-3), then cache
    // + USN/walk build.
    crate::apps_win::start_apps(shared.clone());
    std::thread::spawn(move || {
        let epoch = shared.next_epoch();
        load_caches(&shared);
        seed_demo_if_requested(&shared);
        build_index(&shared, epoch);
    });
}

pub fn rescan(shared: &Arc<Shared>) {
    if shared.rescanning.swap(true, Ordering::SeqCst) {
        // Still bump epoch so the in-flight build cancels; the running
        // rescan thread is superseded by a fresh one below only when
        // the flag clears — simplest correct behaviour: queue by
        // spawning after a short wait.
        shared.next_epoch(); // cancel in-flight build now
        let shared = shared.clone();
        std::thread::spawn(move || {
            while shared.rescanning.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            rescan(&shared);
        });
        return;
    }
    let epoch = shared.next_epoch(); // cancels any in-flight build
    let shared = shared.clone();
    std::thread::spawn(move || {
        build_index(&shared, epoch);
        shared.rescanning.store(false, Ordering::SeqCst);
    });
}

fn build_index(shared: &Arc<Shared>, epoch: u64) {
    // Tier 1: spotlight-svc pipe (USN). Blocks in delta loop on success.
    if try_svc_pipe(shared, epoch) {
        return;
    }
    if !shared.epoch_current(epoch) {
        return;
    }
    // Tier 2: parallel walk fallback.
    walk_all(shared, epoch);
    if shared.epoch_current(epoch) {
        start_watchers(shared);
    }
}

// ---- Tier 1: service pipe (USN enum segments + journal overlay) --------

/// Returns true if the svc pipe served a NON-EMPTY index (then stays in
/// the journal-delta loop until the pipe drops). Gemini fix §2
/// fail-safe: pipe failure / EndOfEnum ok:false / total 0 / built-empty
/// -> log, fallback status, return false so Tier-2 walk runs at once.
/// Incremental segments (ChatGPT §6): enum chunks seal into segments
/// and publish during enumeration; deltas go to an overlay segment +
/// tombstones, never cloning the whole index to publish.
fn try_svc_pipe(shared: &Arc<Shared>, epoch: u64) -> bool {
    let name = wide(PIPE_NAME);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            0x8000_0000, // GENERIC_READ
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            let code = (e.code().0 as u32) & 0xFFFF;
            diag::log_line("UI", &format!("PIPE open err={code} -> TRIGGER_TIER2_WALK"));
            shared.set_phase(FooterPhase::IndexingApps, "walk");
            return false;
        }
    };
    let had_cache = shared.live_count() > 0;
    if !had_cache {
        shared.set_phase(FooterPhase::IndexingDrives, "service");
    } else {
        shared.set_phase(FooterPhase::Reconciling, "service");
    }
    let mut file = PipeReader { handle };
    // Per-volume enum state for segment sealing.
    struct VolState {
        records: Vec<UsnRecord>,
        builder: UsnIndexBuilder,
        sealed_upto: usize,
    }
    let mut vols: HashMap<u8, VolState> = HashMap::new();
    let mut segments: Vec<Arc<Index>> = Vec::new();
    let mut segment_records = 0usize;
    let mut buf: Vec<u8> = Vec::with_capacity(1 << 20);
    let mut chunk = [0u8; 65536];
    let mut enum_accepted = false;
    let mut read_error: Option<String> = None;
    let enum_start = std::time::Instant::now();
    let mut total_received: usize = 0;
    let mut received_by_vol: HashMap<u8, usize> = HashMap::new();
    let mut last_publish = std::time::Instant::now();
    let mut last_gen: u64 = 0;
    // Delta overlay state (after enum accepted + compacted).
    let mut base_records = 0usize;
    let mut tombstones: Vec<Tombstone> = Vec::new();
    let mut overlay = Index::new();
    let mut delta_pending: usize = 0;
    let mut parent_cache: HashMap<(u8, u64), String> = HashMap::new();
    let mut last_delta_publish = std::time::Instant::now();

    // Seal every volume's pending records into new segment(s).
    macro_rules! seal_pending {
        () => {{
            let mut sealed_any = false;
            for (vol, st) in vols.iter_mut() {
                if st.sealed_upto < st.records.len() {
                    let root = format!("{}:\\", *vol as char);
                    let seg = st.builder.build_segment(
                        *vol,
                        &root,
                        &st.records[st.sealed_upto..],
                    );
                    // Fix-4: chunk records dropped at seal, never retained.
                    st.records.clear();
                    st.records.shrink_to_fit();
                    st.sealed_upto = 0;
                    if seg.live_count > 0 {
                        segment_records += seg.live_count;
                        segments.push(Arc::new(seg));
                        sealed_any = true;
                    }
                }
            }
            sealed_any
        }};
    }

    'read_loop: loop {
        if !shared.epoch_current(epoch) {
            break 'read_loop;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => {
                read_error = Some(e.to_string());
                break;
            }
        }
        let mut consumed = 0usize;
        while let Some((frame, used)) = decode_frame2(&buf[consumed..]) {
            consumed += used;
            match frame {
                Frame::EndOfEnum { ok, total, error_code } => {
                    seal_pending!();
                    // EndOfEnum barrier (ChatGPT fix-7): drain
                    // unresolved-parent records searchable, then seal.
                    for (vol, st) in vols.iter_mut() {
                        if st.builder.unresolved_count() > 0 {
                            let root = format!("{}:\\", *vol as char);
                            let seg = st.builder.drain_unresolved(*vol, &root);
                            if seg.live_count > 0 {
                                segment_records += seg.live_count;
                                segments.push(Arc::new(seg));
                            }
                        }
                    }
                    let live = segment_records;
                    let (ins, filt, unres): (usize, usize, usize) = vols.values().fold(
                        (0, 0, 0),
                        |(a, b, c), st| (a + st.builder.stats_inserted, b + st.builder.stats_filtered, c + st.builder.stats_unresolved_emitted),
                    );
                    for (v, n) in &received_by_vol {
                        diag::log_line("PIPE_VOL", &format!("vol={}: received={n}", *v as char));
                    }
                    diag::log_line("PIPE_END", &format!(
                        "total={total} received_sum={total_received} inserted={ins} filtered={filt} unresolved_emitted={unres} live={live} source=service outcome={} action={}",
                        if service_index_acceptable(ok, total, live) { "Complete" } else { "Failed" }, if service_index_acceptable(ok, total, live) { "accept" } else { "walk" }));
                    if !service_index_acceptable(ok, total, live) {
                        diag::log_line(
                            "UI",
                            &format!(
                                "PIPE end_of_enum ok={ok} err={error_code} total={total} live={live} -> TRIGGER_TIER2_WALK"
                            ),
                        );
                        shared.set_phase(FooterPhase::IndexingApps, "walk");
                        unsafe {
                            let _ = CloseHandle(handle);
                        }
                        return false;
                    }
                    diag::log_line(
                        "UI",
                        &format!("PIPE end_of_enum ok=true err=0 total={total} live={live} status=OK"),
                    );
                    shared.log_timing("T5_scan_complete");
                    // Final compaction into one index (ChatGPT §6),
                    // cache saved from the compacted index.
                    let snap = IndexSnapshot::from_segments(
                        0,
                        segments.clone(),
                        Arc::new(Vec::new()),
                        true,
                        "service",
                        live,
                    );
                    let compacted = snap.compacted();
                    drop(snap); // fix-6 B: old generation freed pre-publish
                    base_records = compacted.live_count;
                    save_caches(shared, &compacted);
                    segments = vec![Arc::new(compacted)];
                    tombstones.clear();
                    overlay = Index::new();
                    last_gen = shared.publish_segments(
                        segments.clone(),
                        Arc::new(Vec::new()),
                        true,
                        "service",
                        base_records,
                        Some(FooterPhase::Ready),
                        Some(epoch),
                    );
                    enum_accepted = true;
                    // Fix-4: builder maps dropped before delta phase.
                    let builder_bytes: usize =
                        vols.values().map(|st| st.builder.builder_bytes()).sum();
                    vols.clear();
                    vols.shrink_to_fit();
                    diag::log_line(
                        "MEM",
                        &format!("drop_builder_maps bytes={builder_bytes} source=service"),
                    );
                    heap_compact();
                    shared.log_mem_audit("after-compaction", true);
                    shared.schedule_delayed_audit();
                    shared.log_timing("T6_reconcile_complete");
                }
                Frame::Record { volume, rec } => {
                    if !enum_accepted {
                        total_received += 1;
                        *received_by_vol.entry(volume).or_insert(0) += 1;
                        let st = vols.entry(volume).or_insert_with(|| VolState {
                            records: Vec::new(),
                            builder: UsnIndexBuilder::new(),
                            sealed_upto: 0,
                        });
                        st.records.push(rec);
                        // Seal a full 25k chunk for this volume at once.
                        if st.records.len() - st.sealed_upto >= 25_000 {
                            seal_pending!();
                            last_gen = shared.publish_segments(
                                segments.clone(),
                                Arc::new(Vec::new()),
                                false,
                                "service",
                                segment_records,
                                Some(if had_cache {
                                    FooterPhase::Reconciling
                                } else {
                                    FooterPhase::IndexingDrives
                                }),
                                Some(epoch),
                            );
                            last_publish = std::time::Instant::now();
                            shared.log_timing("T4_first_bulk_segment");
                        }
                    } else {
                        // Journal delta -> overlay segment + tombstones.
                        const DELETE: u32 = 0x0000_0200;
                        const CREATE: u32 = 0x0000_0100;
                        const RENAME_NEW: u32 = 0x0000_2000;
                        if rec.reason & DELETE != 0 {
                            tombstones.push(Tombstone {
                                key: TombKey::Frn(volume, rec.frn),
                                before_segment: segments.len(),
                            });
                            delta_pending += 1;
                        } else if rec.reason & (CREATE | RENAME_NEW) != 0 {
                            if rec.reason & RENAME_NEW != 0 {
                                tombstones.push(Tombstone {
                                    key: TombKey::Frn(volume, rec.frn),
                                    before_segment: segments.len(),
                                });
                            }
                            // Resolve parent dir from base segments or
                            // the pending overlay (new folders).
                            let dir = if is_root_frn(rec.parent_frn) {
                                Some(format!("{}:\\", volume as char))
                            } else if let Some(d) = parent_cache.get(&(volume, rec.parent_frn)) {
                                Some(d.clone())
                            } else {
                                let found = overlay.frn_dir_path(volume, rec.parent_frn).or_else(|| {
                                    segments
                                        .iter()
                                        .rev()
                                        .find_map(|s| s.frn_dir_path(volume, rec.parent_frn))
                                });
                                if let Some(d) = &found {
                                    if parent_cache.len() > 100_000 {
                                        parent_cache.clear();
                                    }
                                    parent_cache.insert((volume, rec.parent_frn), d.clone());
                                }
                                found
                            };
                            if let Some(dir) = dir {
                                let kind = if rec.is_dir { KIND_DIR } else { KIND_FILE };
                                // Same FRN already in overlay: update in
                                // place via apply_usn; else append.
                                let dir_clone = dir.clone();
                                let resolve = move |_: &Index, _: u64| Some(dir_clone.clone());
                                if !overlay.apply_usn(volume, &rec, &resolve) {
                                    overlay.add(&dir, &rec.name, kind, 0, rec.frn, volume);
                                }
                                delta_pending += 1;
                            }
                        }
                        if should_publish_deltas(
                            delta_pending,
                            last_delta_publish.elapsed().as_millis() as u64,
                            shared.window_visible.load(Ordering::SeqCst),
                            false,
                        ) || delta_pending >= PENDING_DELTA_CAP
                        {
                            if overlay.live_count > 0 {
                                let mut ov = std::mem::take(&mut overlay);
                                ov.classify_apps();
                                ov.seal();
                                segments.push(Arc::new(ov));
                            }
                            let records = base_records
                                + segments[1..].iter().map(|s| s.live_count).sum::<usize>();
                            // Periodic compaction keeps segment count sane.
                            if should_compact_overlay(
                                segments[1..].iter().map(|x| x.live_count).sum::<usize>() + tombstones.len(),
                                base_records,
                                shared.window_visible.load(Ordering::SeqCst),
                                last_delta_publish.elapsed().as_millis() as u64,
                            ) {
                                let snap = IndexSnapshot::from_segments(
                                    0,
                                    segments.clone(),
                                    Arc::new(tombstones.clone()),
                                    true,
                                    "service",
                                    records,
                                );
                                let compacted = snap.compacted();
                                drop(snap);
                                base_records = compacted.live_count;
                                segments = vec![Arc::new(compacted)];
                                tombstones.clear();
                                last_gen = shared.publish_segments(
                                    segments.clone(),
                                    Arc::new(Vec::new()),
                                    true,
                                    "service",
                                    base_records,
                                    Some(FooterPhase::Ready),
                                    Some(epoch),
                                );
                            } else {
                                last_gen = shared.publish_segments(
                                    segments.clone(),
                                    Arc::new(tombstones.clone()),
                                    true,
                                    "service",
                                    records,
                                    Some(FooterPhase::Ready),
                                    Some(epoch),
                                );
                            }
                            delta_pending = 0;
                            last_delta_publish = std::time::Instant::now();
                        }
                    }
                }
            }
        }
        buf.drain(..consumed);
        // Time-based incremental publish during enum (fix-2 §2).
        if !enum_accepted && total_received > 0 {
            let pending: usize = vols
                .values()
                .map(|st| st.records.len() - st.sealed_upto)
                .sum();
            let first = last_gen == 0
                && should_publish_phase0(
                    total_received,
                    enum_start.elapsed().as_millis() as u64,
                    false,
                );
            let bulk = last_gen != 0
                && pending > 0
                && should_publish_bulk(
                    pending,
                    last_publish.elapsed().as_millis() as u64,
                    shared.prev_consumed(last_gen),
                );
            if (first || bulk) && seal_pending!() && segment_records > 0 {
                last_gen = shared.publish_segments(
                    segments.clone(),
                    Arc::new(Vec::new()),
                    false,
                    "service",
                    segment_records,
                    Some(if had_cache {
                        FooterPhase::Reconciling
                    } else {
                        FooterPhase::IndexingDrives
                    }),
                    Some(epoch),
                );
                last_publish = std::time::Instant::now();
                shared.log_timing("T4_first_bulk_segment");
            }
        }
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    if enum_accepted && shared.live_count() > 0 {
        diag::log_line(
            "UI",
            &format!(
                "PIPE disconnected after enum live={} read_err={:?}",
                shared.live_count(),
                read_error
            ),
        );
        // Journal unavailable now: Degraded, count stays honest (§8).
        shared.set_phase(FooterPhase::Degraded, "service");
        true // non-empty index is valid; do not walk over it
    } else {
        diag::log_line(
            "UI",
            &format!(
                "PIPE disconnect/read error before accepted enum read_err={read_error:?} -> TRIGGER_TIER2_WALK"
            ),
        );
        shared.set_phase(FooterPhase::IndexingApps, "walk");
        false
    }
}

struct PipeReader {
    handle: HANDLE,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut read: u32 = 0;
        let ok = unsafe {
            windows::Win32::Storage::FileSystem::ReadFile(
                self.handle,
                Some(out),
                Some(&mut read),
                None,
            )
        };
        match ok {
            Ok(()) => Ok(read as usize),
            Err(e) => Err(std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF)),
        }
    }
}

// ---- Tier 2: parallel directory walk (ChatGPT walking §1–§5) ----------

struct WalkEntryLite {
    name: String,
    kind: u8,
    mtime: i64,
    volume: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkPhase {
    Apps,
    UserFiles,
    Drives,
}

impl WalkPhase {
    fn footer(self) -> FooterPhase {
        match self {
            WalkPhase::Apps => FooterPhase::IndexingApps,
            WalkPhase::UserFiles => FooterPhase::IndexingUserFiles,
            WalkPhase::Drives => FooterPhase::IndexingDrives,
        }
    }
}

enum WalkMsg {
    Batch { dir: String, entries: Vec<WalkEntryLite> },
    PhaseDone(WalkPhase),
}

/// Priority roots in ChatGPT §2 order: user Start Menu, all-users Start
/// Menu, %LOCALAPPDATA%\Programs, ProgramFiles, ProgramFiles(x86),
/// Desktop, Downloads, Documents. Overlapping roots are pruned so
/// dedupe is by scheduling, not hash (§2/§4).
fn priority_roots() -> Vec<(String, WalkPhase)> {
    let mut roots: Vec<(String, WalkPhase)> = Vec::new();
    let mut push = |path: std::path::PathBuf, phase: WalkPhase| {
        let s = path.to_string_lossy().into_owned();
        if s.is_empty() {
            return;
        }
        let lower = s.to_lowercase();
        // drop if contained in an already-scheduled root
        if roots.iter().any(|(r, _)| {
            let rl = r.to_lowercase();
            lower == rl || lower.starts_with(&format!("{rl}\\"))
        }) {
            return;
        }
        roots.push((s, phase));
    };
    if let Some(ad) = std::env::var_os("APPDATA") {
        push(
            std::path::PathBuf::from(ad).join(r"Microsoft\Windows\Start Menu\Programs"),
            WalkPhase::Apps,
        );
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        push(
            std::path::PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"),
            WalkPhase::Apps,
        );
    }
    if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
        push(std::path::PathBuf::from(lad).join("Programs"), WalkPhase::Apps);
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        push(std::path::PathBuf::from(pf), WalkPhase::Apps);
    }
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        push(std::path::PathBuf::from(pf86), WalkPhase::Apps);
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let home = std::path::PathBuf::from(home);
        push(home.join("Desktop"), WalkPhase::UserFiles);
        push(home.join("Downloads"), WalkPhase::UserFiles);
        push(home.join("Documents"), WalkPhase::UserFiles);
    }
    roots.retain(|(r, _)| std::path::Path::new(r).is_dir());
    roots
}

fn walk_all(shared: &Arc<Shared>, epoch: u64) {
    let t0 = std::time::Instant::now();
    let drives = fixed_drives();
    let priority = priority_roots();
    if drives.is_empty() && priority.is_empty() {
        diag::log_line("UI", "TIER2_WALK complete records=0 apps_lnk=0 elapsed_ms=0 (no drives)");
        shared.set_phase(FooterPhase::Failed, "walk");
        return;
    }
    shared.set_phase(FooterPhase::IndexingApps, "walk");
    // Conservative workers (ChatGPT §3): never all cores, cap 8.
    let cores = std::thread::available_parallelism().map(|v| v.get()).unwrap_or(4);
    let workers = cores.min(8).max(1);
    diag::log_line(
        "UI",
        &format!(
            "TIER2_WALK start drives={:?} priority_roots={} workers={workers} cores={cores}",
            drives.iter().map(|d| *d as char).collect::<Vec<_>>(),
            priority.len()
        ),
    );
    let covered: Arc<HashSet<String>> =
        Arc::new(priority.iter().map(|(r, _)| r.to_lowercase()).collect());
    // Bounded channel = backpressure (ChatGPT §2).
    let (tx, rx) = crossbeam_channel::bounded::<WalkMsg>(128);
    let dir_errors = Arc::new(AtomicUsize::new(0));

    // Single index writer / collector: seals immutable segments and
    // publishes incrementally; search runs on published segments while
    // the walk continues. Publish never clones the arena (§6).
    let collector_shared = shared.clone();
    let collector = std::thread::spawn(move || {
        let mut segments: Vec<Arc<Index>> = Vec::new();
        let mut current = Index::new();
        let mut total_records = 0usize;
        let mut phase = WalkPhase::Apps;
        let start = std::time::Instant::now();
        let mut last_gen: u64 = 0;
        let mut last_publish = std::time::Instant::now();
        let mut last_footer = std::time::Instant::now();

        macro_rules! seal_and_publish {
            () => {{
                if current.live_count > 0 {
                    let mut seg = std::mem::take(&mut current);
                    seg.classify_apps();
                    seg.seal();
                    total_records += seg.live_count;
                    segments.push(Arc::new(seg));
                    last_gen = collector_shared.publish_segments(
                        segments.clone(),
                        Arc::new(Vec::new()),
                        false,
                        "walk",
                        total_records,
                        Some(phase.footer()),
                        Some(epoch),
                    );
                    last_publish = std::time::Instant::now();
                    if phase == WalkPhase::Apps {
                        collector_shared.log_timing("T2_first_app_result");
                    } else {
                        collector_shared.log_timing("T4_first_bulk_segment");
                    }
                }
            }};
        }

        while let Ok(msg) = rx.recv() {
            if !collector_shared.epoch_current(epoch) {
                break; // cancelled by rescan
            }
            match msg {
                WalkMsg::Batch { dir, entries } => {
                    // Intern the parent dir once per batch (§4): no
                    // per-entry full-path String in the hot path.
                    let dir_id = current.intern_dir(&dir);
                    for e in entries {
                        current.push_entry(dir_id, &e.name, e.kind, e.mtime, 0, e.volume);
                    }
                    let pending = current.live_count;
                    let published = total_records;
                    let do_seal = if last_gen == 0 {
                        should_publish_phase0(
                            published + pending,
                            start.elapsed().as_millis() as u64,
                            false,
                        )
                    } else {
                        pending >= 25_000
                            || (pending >= 1_000
                                && should_publish_bulk(
                                    pending,
                                    last_publish.elapsed().as_millis() as u64,
                                    collector_shared.prev_consumed(last_gen),
                                ))
                    };
                    if do_seal {
                        seal_and_publish!();
                    } else if last_footer.elapsed() > std::time::Duration::from_millis(250) {
                        // Footer count advances without a snapshot swap.
                        last_footer = std::time::Instant::now();
                        let n = total_records + pending;
                        collector_shared.set_status(footer_phase_text(
                            phase.footer(),
                            n,
                            "walk",
                            &fmt_count(n),
                        ));
                    }
                }
                WalkMsg::PhaseDone(done) => {
                    diag::log_line(
                        "UI",
                        &format!(
                            "TIER2_WALK phase={} complete records={} elapsed_ms={}",
                            match done {
                                WalkPhase::Apps => "apps",
                                WalkPhase::UserFiles => "user_files",
                                WalkPhase::Drives => "drives",
                            },
                            total_records + current.live_count,
                            start.elapsed().as_millis()
                        ),
                    );
                    // Priority segment seals immediately (§6).
                    seal_and_publish!();
                    phase = match done {
                        WalkPhase::Apps => WalkPhase::UserFiles,
                        WalkPhase::UserFiles => WalkPhase::Drives,
                        WalkPhase::Drives => WalkPhase::Drives,
                    };
                    if done == WalkPhase::UserFiles {
                        collector_shared.log_timing("T3_user_files_done");
                    }
                }
            }
        }
        // Seal whatever remains as the last segment.
        if current.live_count > 0 {
            let mut seg = std::mem::take(&mut current);
            seg.classify_apps();
            seg.seal();
            total_records += seg.live_count;
            segments.push(Arc::new(seg));
        }
        (segments, total_records)
    });

    let run_roots = |roots: &[(String, WalkPhase)], threads: usize, check_covered: bool| {
        if roots.is_empty() {
            return;
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.scope(|scope| {
            for (root, _) in roots {
                let volume = root.as_bytes().first().copied().unwrap_or(b'C').to_ascii_uppercase();
                spawn_walk(
                    scope,
                    root.clone(),
                    volume,
                    tx.clone(),
                    covered.clone(),
                    check_covered,
                    epoch,
                    shared.clone(),
                    dir_errors.clone(),
                );
            }
        });
    };

    // Stage A: apps (2 threads), then user files, in priority order.
    let apps: Vec<_> = priority.iter().filter(|(_, p)| *p == WalkPhase::Apps).cloned().collect();
    let user_files: Vec<_> =
        priority.iter().filter(|(_, p)| *p == WalkPhase::UserFiles).cloned().collect();
    run_roots(&apps, 2, false);
    let _ = tx.send(WalkMsg::PhaseDone(WalkPhase::Apps));
    run_roots(&user_files, 2, false);
    let _ = tx.send(WalkMsg::PhaseDone(WalkPhase::UserFiles));

    // Stage B: remaining fixed drives, bounded pool, covered priority
    // subtrees pruned by scheduling (never rescanned).
    let drive_roots: Vec<(String, WalkPhase)> = drives
        .iter()
        .map(|d| (format!("{}:\\", *d as char), WalkPhase::Drives))
        .collect();
    {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .unwrap();
        pool.scope(|scope| {
            for (root, _) in &drive_roots {
                let volume = root.as_bytes()[0];
                spawn_walk(
                    scope,
                    root.clone(),
                    volume,
                    tx.clone(),
                    covered.clone(),
                    true,
                    epoch,
                    shared.clone(),
                    dir_errors.clone(),
                );
            }
        });
    }
    let _ = tx.send(WalkMsg::PhaseDone(WalkPhase::Drives));
    drop(tx);
    let (segments, total) = collector.join().unwrap_or_default();
    if !shared.epoch_current(epoch) {
        return; // superseded by rescan
    }
    let errors = dir_errors.load(Ordering::Relaxed);
    diag::log_line(
        "UI",
        &format!(
            "TIER2_WALK complete records={total} segments={} dir_errors={errors} elapsed_ms={}",
            segments.len(),
            t0.elapsed().as_millis()
        ),
    );
    shared.log_timing("T5_scan_complete");
    if total == 0 {
        shared.set_phase(FooterPhase::Failed, "walk");
        return;
    }
    // Final compaction into one index; cache from compacted (§6/§7).
    let snap = IndexSnapshot::from_segments(0, segments, Arc::new(Vec::new()), true, "walk", total);
    let compacted = snap.compacted();
    drop(snap); // fix-6 B: pre-compaction generation freed before publish
    let n = compacted.live_count;
    let apps_lnk = compacted
        .entries
        .iter()
        .filter(|e| e.kind() == KIND_APP || e.kind() == KIND_SHORTCUT)
        .count();
    diag::log_line(
        "UI",
        &format!("TIER2_WALK compacted records={n} apps_lnk={apps_lnk} dir_errors={errors}"),
    );
    save_caches(shared, &compacted);
    shared.publish_segments(
        vec![Arc::new(compacted)],
        Arc::new(Vec::new()),
        true,
        "walk",
        n,
        Some(if errors > 0 { FooterPhase::Partial } else { FooterPhase::Ready }),
        Some(epoch),
    );
    diag::log_line(
        "MEM",
        &format!("drop_builder_maps bytes=0 source=walk segments_retired_on_drop=1"),
    );
    heap_compact();
    shared.log_mem_audit("after-compaction", true);
    shared.schedule_delayed_audit();
    shared.log_timing("T6_reconcile_complete");
}

/// Directory-level walk task (ChatGPT §1): FindFirstFileExW +
/// FindExInfoBasic + FIND_FIRST_EX_LARGE_FETCH, metadata only from
/// WIN32_FIND_DATAW, extended-length pattern, reparse indexed but not
/// traversed, per-directory errors counted + logged (never fatal),
/// cancellation between batches, exclusions ONLY the §5 four.
#[allow(clippy::too_many_arguments)]
fn spawn_walk<'scope>(
    scope: &rayon::Scope<'scope>,
    dir: String,
    volume: u8,
    tx: crossbeam_channel::Sender<WalkMsg>,
    covered: Arc<HashSet<String>>,
    check_covered: bool,
    epoch: u64,
    shared: Arc<Shared>,
    dir_errors: Arc<AtomicUsize>,
) {
    scope.spawn(move |scope| {
        if !shared.epoch_current(epoch) {
            return; // cancelled
        }
        if check_covered && covered.contains(&dir.to_lowercase()) {
            return; // priority subtree already walked (scheduling dedupe)
        }
        // Smoke-test hook only (env-gated, off by default): slows the
        // drive stage so mid-walk screenshots can prove live search.
        if check_covered {
            if let Ok(ms) = std::env::var("SPOTLIGHT_SMOKE_WALK_DELAY_MS") {
                if let Ok(ms) = ms.parse::<u64>() {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
            }
        }
        // Extended-length path pattern for long paths (§1); stored dir
        // stays the normal path for display/open.
        let pattern = if dir.starts_with("\\\\?\\") {
            if dir.ends_with('\\') { format!("{dir}*") } else { format!("{dir}\\*") }
        } else if dir.ends_with('\\') {
            format!("\\\\?\\{dir}*")
        } else {
            format!("\\\\?\\{dir}\\*")
        };
        let w = wide(&pattern);
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe {
            FindFirstFileExW(
                PCWSTR(w.as_ptr()),
                FindExInfoBasic,
                &mut data as *mut _ as *mut _,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        let handle = match handle {
            Ok(h) => h,
            Err(e) => {
                let code = (e.code().0 as u32) & 0xFFFF;
                let n = dir_errors.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 5 {
                    diag::log_line(
                        "UI",
                        &format!("TIER2_WALK dir_error dir={dir} err={code} total_errors={n}"),
                    );
                }
                return;
            }
        };
        let mut batch: Vec<WalkEntryLite> = Vec::with_capacity(256);
        loop {
            if !shared.epoch_current(epoch) {
                break; // cancellation between batches
            }
            let name_len = data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cFileName.len());
            let name = String::from_utf16_lossy(&data.cFileName[..name_len]);
            if name != "." && name != ".." && !name.is_empty() {
                let attrs = data.dwFileAttributes;
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                let is_reparse = attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
                if !is_excluded_entry(&dir, &name) {
                    // FILETIME (100ns since 1601) -> unix seconds, from
                    // WIN32_FIND_DATAW only — no per-file stat (§1).
                    let ft = ((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
                        | data.ftLastWriteTime.dwLowDateTime as u64;
                    let mtime = if ft > 116_444_736_000_000_000 {
                        ((ft - 116_444_736_000_000_000) / 10_000_000) as i64
                    } else {
                        0
                    };
                    batch.push(WalkEntryLite {
                        name: name.clone(),
                        kind: if is_dir { KIND_DIR } else { KIND_FILE },
                        mtime,
                        volume,
                    });
                    if batch.len() >= 8192 {
                        let _ = tx.send(WalkMsg::Batch {
                            dir: dir.clone(),
                            entries: std::mem::replace(&mut batch, Vec::with_capacity(256)),
                        });
                    }
                    if is_dir && !is_reparse {
                        let child = if dir.ends_with('\\') {
                            format!("{dir}{name}")
                        } else {
                            format!("{dir}\\{name}")
                        };
                        // Covered priority subtree: entry indexed above,
                        // contents already walked in priority stage.
                        if !(check_covered && covered.contains(&child.to_lowercase())) {
                            spawn_walk(
                                scope,
                                child,
                                volume,
                                tx.clone(),
                                covered.clone(),
                                true,
                                epoch,
                                shared.clone(),
                                dir_errors.clone(),
                            );
                        }
                    }
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
                break;
            }
        }
        unsafe {
            let _ = FindClose(handle);
        }
        if !batch.is_empty() && shared.epoch_current(epoch) {
            let _ = tx.send(WalkMsg::Batch { dir, entries: batch });
        }
    });
}

// ---- Live deltas fallback: ReadDirectoryChangesW (ChatGPT §7) ----------

/// Serializes watcher delta application so per-drive watchers publish
/// overlay segments on top of the LATEST snapshot, never overwriting
/// each other's changes.
static WATCHER_LOCK: Mutex<()> = Mutex::new(());

fn start_watchers(shared: &Arc<Shared>) {
    if shared.watchers_started.swap(true, Ordering::SeqCst) {
        return;
    }
    for drive in fixed_drives() {
        let shared = shared.clone();
        std::thread::spawn(move || watch_drive(shared, drive));
    }
    // Idle maintenance: one wake / 10s for heartbeat flush + stats.
    let shared = shared.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(10));
        flush_pending_deltas(&shared, false);
        let pending = PENDING_DELTAS.lock().unwrap().len();
        shared.log_idle_stats(pending, 0, false);
    });
}

/// Apply queued watcher deltas iff the fix-7 gate allows. Show-window
/// flush forces. Compaction only when overlay material (fix-7).
pub fn flush_pending_deltas(shared: &Arc<Shared>, show_flush: bool) {
    let pending = PENDING_DELTAS.lock().unwrap().len();
    if pending == 0 { return; }
    let elapsed_ms = {
        let last = LAST_DELTA_FLUSH.lock().unwrap();
        let e = last.map(|t| t.elapsed().as_millis() as u64).unwrap_or(60_000);
        e
    };
    let visible = shared.window_visible.load(Ordering::SeqCst);
    if !should_publish_deltas(pending, elapsed_ms, visible, show_flush) {
        shared.log_idle_stats(pending, 0, false);
        return;
    }
    let changes: Vec<(u32, String)> = std::mem::take(&mut *PENDING_DELTAS.lock().unwrap());
    let _guard = WATCHER_LOCK.lock().unwrap();
    let snap = shared.snapshot();
    if !snap.is_complete {
        // Build in progress wins; requeue for after Ready.
        let mut q = PENDING_DELTAS.lock().unwrap();
        let mut merged = changes;
        merged.extend(q.drain(..));
        *q = merged;
        return;
    }
    let mut overlay = Index::new();
    let mut tombstones: Vec<Tombstone> = (*snap.tombstones).clone();
    let before = snap.segments.len();
    let mut delta_records: i64 = 0;
    for (action, path) in changes {
        match action {
            1 | 5 => {
                let meta = std::fs::metadata(&path).ok();
                let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                let mtime = meta.and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64).unwrap_or(0);
                tombstones.push(Tombstone { key: TombKey::Path(path.to_lowercase()), before_segment: before });
                overlay.add_path(&path, is_dir, mtime);
                delta_records += 1;
            }
            2 | 4 => {
                tombstones.push(Tombstone { key: TombKey::Path(path.to_lowercase()), before_segment: before });
                delta_records -= 1;
            }
            _ => {}
        }
    }
    let overlay_n = overlay.live_count + tombstones.len();
    let mut segments = snap.segments.clone();
    if overlay.live_count > 0 {
        overlay.seal();
        segments.push(Arc::new(overlay));
    }
    let records = (snap.records as i64 + delta_records).max(0) as usize;
    if records == 0 { return; }
    *LAST_DELTA_FLUSH.lock().unwrap() = Some(std::time::Instant::now());
    if should_compact_overlay(overlay_n, snap.records, visible, elapsed_ms) || segments.len() >= 16 {
        let tmp = IndexSnapshot::from_segments(0, segments, Arc::new(tombstones), true, "walk", records);
        let compacted = tmp.compacted();
        drop(tmp);
        let n = compacted.live_count;
        shared.publish_segments(vec![Arc::new(compacted)], Arc::new(Vec::new()), true, "walk", n, Some(FooterPhase::Ready), None);
        heap_compact();
        shared.log_mem_audit("after-compaction", true);
    } else {
        shared.publish_segments(segments, Arc::new(tombstones), true, "walk", records, Some(FooterPhase::Ready), None);
    }
    shared.log_idle_stats(0, overlay_n, false);
}

fn watch_drive(shared: Arc<Shared>, drive: u8) {
    let root = format!("{}:\\", drive as char);
    let mut last_overflow_rescan = std::time::Instant::now()
        - std::time::Duration::from_secs(60);
    'reopen: loop {
        let w = wide(&root);
        let handle = unsafe {
            CreateFileW(
                PCWSTR(w.as_ptr()),
                0x0001, // FILE_LIST_DIRECTORY
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0x0200_0000), // FILE_FLAG_BACKUP_SEMANTICS
                None,
            )
        };
        let Ok(handle) = handle else {
            return;
        };
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut returned: u32 = 0;
            let ok = unsafe {
                ReadDirectoryChangesW(
                    handle,
                    buf.as_mut_ptr() as *mut _,
                    buf.len() as u32,
                    true, // watch subtree
                    FILE_NOTIFY_CHANGE(0x0000_0001 | 0x0000_0002), // file name | dir name
                    Some(&mut returned),
                    None,
                    None,
                )
            };
            // Overflow (ChatGPT §7): ERROR_NOTIFY_ENUM_DIR (1022) or a
            // zero-byte return means events were LOST — mark dirty and
            // re-enumerate, never trust the partial stream.
            let err_code = if ok.is_err() {
                unsafe { GetLastError().0 }
            } else {
                0
            };
            if ok.is_err() || returned == 0 {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                if err_code == 1022 || returned == 0 {
                    diag::log_line(
                        "UI",
                        &format!(
                            "WATCH drive={} overflow err={err_code} returned={returned} -> dirty, re-enumerate",
                            drive as char
                        ),
                    );
                    shared.set_phase(FooterPhase::Reconciling, "walk");
                    if last_overflow_rescan.elapsed() > std::time::Duration::from_secs(10) {
                        last_overflow_rescan = std::time::Instant::now();
                        rescan(&shared);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue 'reopen;
                }
                diag::log_line(
                    "UI",
                    &format!("WATCH drive={} read err={err_code}, watcher stops", drive as char),
                );
                return;
            }
            // Parse FILE_NOTIFY_INFORMATION chain.
            let mut offset = 0usize;
            let mut changes: Vec<(u32, String)> = Vec::new();
            while offset + 12 <= returned as usize {
                let next = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
                let action = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
                let name_len =
                    u32::from_le_bytes(buf[offset + 8..offset + 12].try_into().unwrap()) as usize;
                if offset + 12 + name_len > returned as usize {
                    break;
                }
                let units: Vec<u16> = buf[offset + 12..offset + 12 + name_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let rel = String::from_utf16_lossy(&units);
                changes.push((action, format!("{root}{rel}")));
                if next == 0 {
                    break;
                }
                offset += next;
            }
            if changes.is_empty() || shared.rescanning.load(Ordering::SeqCst) {
                continue;
            }
            // Fix-7 CPU: queue deltas, publish only through the gate.
            // Hidden window accumulates; no publish/search churn.
            {
                let mut q = PENDING_DELTAS.lock().unwrap();
                if q.len() + changes.len() > PENDING_DELTA_CAP {
                    NEEDS_RESYNC.store(true, Ordering::SeqCst);
                    diag::log_line("IDLE_STATS", &format!(
                        "pending_overflow cap={PENDING_DELTA_CAP} needs_resync=true"));
                    q.clear();
                } else {
                    // Coalesce by normalized path identity: last op wins.
                    let before_n = q.len();
                    let mut index: HashMap<String, usize> = q.iter().enumerate()
                        .map(|(i, (_, p))| (p.to_lowercase(), i)).collect();
                    for (action, path) in changes {
                        let key = path.to_lowercase();
                        if let Some(&i) = index.get(&key) {
                            q[i].0 = action;
                        } else {
                            index.insert(key, q.len());
                            q.push((action, path));
                        }
                    }
                    diag::log_line("DELTA_COALESCE", &format!("pending_before={before_n} pending_unique={}", q.len()));
                }
            }
            // RDCW coalesce 500ms: burst batches into one gate check;
            // watcher thread parks in ReadDirectoryChangesW otherwise.
            std::thread::sleep(std::time::Duration::from_millis(1000));
            flush_pending_deltas(&shared, false);
        }
    }
}

/// Test hook for screenshot/smoke verification only (env-gated, off by
/// default): seeds sample entries so the UI can be checked on Wine where
/// no real user files exist.
fn seed_demo_if_requested(shared: &Arc<Shared>) {
    if std::env::var_os("SPOTLIGHT_DEMO_SEED").is_none() {
        return;
    }
    let snap = shared.snapshot();
    let mut index = Index::new();
    let samples: &[(&str, &str, u8)] = &[
        ("C:\\Users\\Rashed\\Pictures", "IMG_2024.png", KIND_FILE),
        ("C:\\Users\\Rashed\\Pictures", "family-photo.jpg", KIND_FILE),
        ("C:\\Users\\Rashed\\Videos", "birthday-video.mp4", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "report.pdf", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "annual-report-2023.pdf", KIND_FILE),
        ("C:\\Users\\Rashed", "Projects", KIND_DIR),
        (
            "C:\\Users\\Rashed\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs",
            "Visual Studio Code.lnk",
            KIND_APP,
        ),
        // Gemini fix-5 icon categories (query "icon"): every tile type.
        ("C:\\Users\\Rashed\\Documents", "icon-fee.pdf", KIND_FILE),
        ("C:\\Users\\Rashed\\Pictures", "icon-photo.png", KIND_FILE),
        ("C:\\Users\\Rashed\\Videos", "icon-video.mp4", KIND_FILE),
        ("C:\\Users\\Rashed\\Music", "icon-song.mp3", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "icon-doc.docx", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "icon-sheet.xlsx", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "icon-deck.pptx", KIND_FILE),
        ("C:\\Users\\Rashed\\Downloads", "icon-backup.zip", KIND_FILE),
        ("C:\\Users\\Rashed\\Projects", "icon-main.rs", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "icon-notes.txt", KIND_FILE),
        ("C:\\Users\\Rashed\\Downloads", "icon-setup.exe", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "icon-camera.dcp", KIND_FILE),
        ("C:\\Users\\Rashed\\Documents", "icon-mystery.xyz", KIND_FILE),
        ("C:\\Users\\Rashed", "icon-folder", KIND_DIR),
        // Fix-6 path-mode proof (Rashed's exact failing path).
        ("C:\\ProgramData\\SpotlightRS\\logs", "spotlight-diag.log", KIND_FILE),
        ("C:\\ProgramData\\SpotlightRS\\logs", "other.log", KIND_FILE),
        ("C:\\ProgramData\\SpotlightRS", "logs", KIND_DIR),
    ];
    for (dir, name, kind) in samples {
        index.add(dir, name, *kind, 0, 0, b'C');
    }
    index.seal();
    let records = snap.records + index.live_count;
    let mut segments = snap.segments.clone();
    segments.push(Arc::new(index));
    shared.publish_segments(
        segments,
        snap.tombstones.clone(),
        true,
        "demo seed",
        records,
        Some(FooterPhase::Ready),
        None,
    );
}
