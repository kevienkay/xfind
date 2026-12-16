//! Reproducible allocation and warm-search measurements on an unchanged snapshot.
//! Usage: memory_search SNAPSHOT [CONTENT_DIR|-] [ITERATIONS] [OUTPUT_SNAPSHOT]
//! Copy the snapshot first when comparing builds against a live database.
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use fastfind_app::{Engine, SearchMode, SearchRequest};
use fastfind_content::ContentEngine;
use fastfind_core::{search_page, snapshot, Query};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, layout) };
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;

fn measure(mut f: impl FnMut() -> u64, n: usize) -> (f64, f64, u64) {
    let digest = f();
    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        assert_eq!(black_box(f()), digest, "results changed during measurement");
        samples.push(t.elapsed().as_secs_f64() * 1_000.0);
    }
    samples.sort_by(f64::total_cmp);
    (samples[(n - 1) / 2], samples[(n - 1) * 95 / 100], digest)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n = args
        .get(3)
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
        .max(1);
    let before = LIVE.load(Ordering::Relaxed);
    let t = Instant::now();
    let snap = snapshot::load(std::path::Path::new(&args[1])).unwrap();
    let loaded = LIVE.load(Ordering::Relaxed) - before;
    println!(
        "core_bytes\t{loaded}\tload_ms\t{:.3}",
        t.elapsed().as_secs_f64() * 1000.0
    );
    println!("query\toffset\tp50_ms\tp95_ms\tdigest");
    for raw in [
        "chrome",
        "name:=chrome.exe",
        "chrome*",
        "*.png",
        "ext:rs",
        "path:project",
        "size:>1MB",
        "size:<1KB",
        "modified:<7d",
        "a",
        "ab",
        "co",
        "zzzz-no-such-file",
    ] {
        let q = Query::parse(raw, 1_797_350_400);
        for offset in [0, 2000] {
            let (p50, p95, digest) = measure(
                || {
                    let (hits, stats) = search_page(&snap, &q, 200, offset);
                    hits.iter().fold(stats.candidates as u64, |h, v| {
                        h.wrapping_mul(31)
                            .wrapping_add(v.node as u64)
                            .wrapping_add(v.score as u64)
                    })
                },
                n,
            );
            println!("{raw}\t{offset}\t{p50:.3}\t{p95:.3}\t{digest}");
        }
    }
    if let Some(dir) = args.get(2).filter(|v| v.as_str() != "-") {
        let before = LIVE.load(Ordering::Relaxed);
        let content = ContentEngine::open_read_only(dir, snap.volume_id).unwrap();
        let extra = LIVE.load(Ordering::Relaxed) - before;
        println!("content_bytes\t{extra}");
        let engine = Engine::detached();
        for raw in ["chrome", "report"] {
            let req = SearchRequest::new(raw)
                .mode(SearchMode::FullText)
                .limit(200);
            let (p50, p95, digest) = measure(
                || {
                    let response = engine.search_with(&snap, Some(&content), &req);
                    response
                        .results
                        .iter()
                        .fold(0u64, |h, v| h.wrapping_mul(31).wrapping_add(v.file_id))
                },
                n.min(10),
            );
            println!("content:{raw}\t0\t{p50:.3}\t{p95:.3}\t{digest}");
        }
    }
    if let Some(path) = args.get(4) {
        snapshot::save(&snap, std::path::Path::new(path)).unwrap();
    }
}
