//! Synthetic-index latency benchmark. Run:
//!   cargo run --release --example bench
//! Builds a 250k-entry index resembling a real Windows drive and measures
//! keystroke-to-results search latency for typical queries.

use spotlight_common::*;
use std::time::Instant;

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<f64>().ok())
        })
        .map(|kb| kb / 1024.0)
        .unwrap_or(0.0)
}

/// Gemini fix-4 memory proof: synthetic 1,641,648-entry index
/// (Rashed's real count), itemized bytes + process RSS.
fn mem164() {
    let target = 1_641_648usize;
    let words = [
        "report", "photo", "video", "project", "backup", "invoice", "design",
        "final", "draft", "family", "birthday", "screenshot", "document",
        "music", "movie", "code", "notes", "budget", "travel", "school",
    ];
    let exts = ["png", "jpg", "mp4", "pdf", "docx", "txt", "rs", "exe", "zip", "mp3"];
    let mut idx = Index::new();
    let t0 = Instant::now();
    let mut n = 0usize;
    let mut d = 0usize;
    while n < target {
        let dir = format!(
            "C:\\Users\\Rashed\\Projects\\Folder{}\\Sub{}\\Deep{}",
            d % 5000,
            d % 97,
            d % 13
        );
        for f in 0..8 {
            if n >= target { break; }
            let name = format!(
                "{}-{}-{}.{}",
                words[(d + f) % words.len()],
                words[(d * 7 + f) % words.len()],
                n % 100_000,
                exts[f % exts.len()]
            );
            idx.add(&dir, &name, KIND_FILE, 1_700_000_000, 0, b'C');
            n += 1;
        }
        d += 1;
    }
    idx.add("C:\\Users\\Rashed\\AppData\\Local\\Programs\\Telegram Desktop", "Telegram.exe", KIND_FILE, 0, 0, b'C');
    let dropped = idx.seal();
    let (entries_b, names_b, dirs_b, frn_b, maps_b, app_b) = idx.memory_breakdown();
    let total = entries_b + names_b + dirs_b + frn_b + maps_b + app_b;
    println!("mem164: entries={} dirs={} built={:?} builder_maps_dropped={}B", idx.live_count, idx.dirs.len(), t0.elapsed(), dropped);
    println!("  entries {:>10} B ({:.1} MB) @16B", entries_b, entries_b as f64 / 1048576.0);
    println!("  names   {:>10} B ({:.1} MB) arena (entry+dir segment)", names_b, names_b as f64 / 1048576.0);
    println!("  dirs    {:>10} B ({:.1} MB) @12B DirNode", dirs_b, dirs_b as f64 / 1048576.0);
    println!("  frns    {:>10} B (walk: no sidecar)", frn_b);
    println!("  maps    {:>10} B (sealed: dropped)", maps_b);
    println!("  TOTAL index {:.1} MB, process RSS {:.1} MB (cap 130 MB)", total as f64 / 1048576.0, rss_mb());
    for q in ["telegram", "report", "photo", "zzzznope",
              r"C:\Users\Rashed\Projects\Folder0\Sub0\Deep0\report-report-0.png",
              r"Projects\Folder0\Sub0\Deep0\"] {
        let mut best = std::time::Duration::MAX;
        let mut tot = std::time::Duration::ZERO;
        let mut hits = 0;
        for _ in 0..30 {
            let t = Instant::now();
            let h = search(&idx, q, 9);
            let e = t.elapsed();
            hits = h.len();
            best = best.min(e);
            tot += e;
        }
        println!("query {:<12?} hits={} best={:.2}ms avg={:.2}ms", q, hits, best.as_secs_f64()*1000.0, tot.as_secs_f64()*1000.0/30.0);
    }
}

fn main() {
    if std::env::args().any(|a| a == "mem164") {
        mem164();
        return;
    }
    let mut idx = Index::new();
    let exts = ["png", "jpg", "mp4", "pdf", "docx", "txt", "rs", "exe", "zip", "mp3"];
    let words = [
        "report", "photo", "video", "project", "backup", "invoice", "design",
        "final", "draft", "family", "birthday", "screenshot", "document",
        "music", "movie", "code", "notes", "budget", "travel", "school",
    ];
    let t0 = Instant::now();
    let mut n = 0usize;
    for d in 0..5000 {
        let dir = format!("C:\\Users\\Rashed\\Folder{d}\\Sub{}", d % 50);
        for f in 0..50 {
            let name = format!(
                "{}-{}-{}.{}",
                words[(d + f) % words.len()],
                words[(d * 7 + f) % words.len()],
                f,
                exts[f % exts.len()]
            );
            idx.add(&dir, &name, KIND_FILE, 1_700_000_000 + n as i64, 0, b'C');
            n += 1;
        }
    }
    // some folders + apps + exact targets
    for d in 0..2000 {
        idx.add("C:\\Users\\Rashed", &format!("Projects-{d}"), KIND_DIR, 0, 0, b'C');
    }
    idx.add("C:\\Users\\Rashed\\Pictures", "IMG_2024.png", KIND_FILE, 0, 0, b'C');
    println!(
        "index: {} entries, {} dirs, built in {:?}, memory estimate {:.1} MB",
        idx.live_count,
        idx.dirs.len(),
        t0.elapsed(),
        idx.memory_estimate() as f64 / 1_048_576.0
    );

    // cache save/load timing (second-launch instantness)
    let path = std::env::temp_dir().join("spotlight-bench-index.bin");
    let t = Instant::now();
    idx.save_cache(&path).unwrap();
    let save = t.elapsed();
    let size = std::fs::metadata(&path).unwrap().len();
    let t = Instant::now();
    let loaded = Index::load_cache(&path).unwrap();
    println!(
        "cache: {:.1} MB on disk, save {:?}, load {:?} ({} entries)",
        size as f64 / 1_048_576.0,
        save,
        t.elapsed(),
        loaded.live_count
    );

    let queries = [
        "r", "re", "report", "photo", "IMG_2024", "birthday video", "prjct",
        "final", "screenshot-12", "zzzznope", "budget 2024", "music",
    ];
    for q in queries {
        // warm + measure best/avg of 50 runs (keystroke latency)
        let mut best = std::time::Duration::MAX;
        let mut total = std::time::Duration::ZERO;
        let mut hits = 0;
        for _ in 0..50 {
            let t = Instant::now();
            let h = search(&idx, q, 9);
            let e = t.elapsed();
            hits = h.len();
            best = best.min(e);
            total += e;
        }
        println!(
            "query {:<16?} hits={} best={:.2}ms avg={:.2}ms",
            q,
            hits,
            best.as_secs_f64() * 1000.0,
            total.as_secs_f64() * 1000.0 / 50.0
        );
    }
}
