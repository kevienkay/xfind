//! How much memory `snapshot::load` needs at its peak.
//!
//! `max RSS` is the number a user sees, but it is the wrong thing to assert on:
//! it counts pages the allocator kept, the binary, and whatever the kernel felt
//! like mapping. What matters is whether loading needs the file in memory *and*
//! the structures built from it, and that is a question about allocations, so
//! this counts them.
//!
//! The answer used to be "yes": `load` read the whole file into a `Vec<u8>` and
//! parsed that, so a 280 MiB index peaked at 710 MB. Reading each section
//! straight into the `Vec` that will hold it removed the file copy; this test is
//! what keeps it removed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn note_alloc(n: usize) {
    let live = LIVE.fetch_add(n, Ordering::Relaxed) + n;
    let mut peak = PEAK.load(Ordering::Relaxed);
    while live > peak {
        match PEAK.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(seen) => peak = seen,
        }
    }
}

// Only `alloc` and `dealloc` are overridden: the default `alloc_zeroed` and
// `realloc` forward to them, so every byte that is handed out is counted once.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            note_alloc(l.size());
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        System.dealloc(p, l);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

use fastfind_core::model::ATTR_DIRECTORY;
use fastfind_core::{snapshot, IndexBuilder};

/// A tree with `n` nodes, one in nine of them a directory, names unique.
fn build(n: usize) -> IndexBuilder {
    let mut b = IndexBuilder::new(n, 1, b'/');
    b.upsert(
        1,
        1,
        "/peak",
        0,
        1_700_000_000,
        1_700_000_000,
        ATTR_DIRECTORY,
    );
    let mut dirs: Vec<u64> = vec![1];
    for i in 1..n as u64 {
        let is_dir = i % 9 == 0;
        let parent = dirs[(i.wrapping_mul(2_654_435_761) % dirs.len() as u64) as usize];
        let name = if is_dir {
            dirs.push(i);
            format!("dir{i}")
        } else {
            format!("file{i}.txt")
        };
        let attrs = if is_dir { ATTR_DIRECTORY } else { 0 };
        b.upsert(
            i,
            parent,
            &name,
            i * 1024,
            1_700_000_000 + i as i64,
            1_700_000_000 + i as i64,
            attrs,
        );
    }
    b
}

/// How many nodes to build.
///
/// Small by default so the test is quick, but the overhead being measured is
/// per node, so the answer is worth checking at a real size too:
/// `FF_PEAK_N=3000000 cargo test --release --test load_peak -- --nocapture`.
fn nodes() -> usize {
    std::env::var("FF_PEAK_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200_000)
}

#[test]
fn loading_does_not_need_the_file_and_the_index_at_once() {
    let dir = std::env::temp_dir().join(format!("ff-load-peak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("snapshot.bin");

    let snap = build(nodes()).finish();
    snapshot::save(&snap, &path).unwrap();
    drop(snap);

    let file_len = std::fs::metadata(&path).unwrap().len() as usize;

    let live_before = LIVE.load(Ordering::Relaxed);
    PEAK.store(live_before, Ordering::Relaxed);
    let loaded = snapshot::load(&path).expect("load");
    let peak = PEAK.load(Ordering::Relaxed);
    // What the snapshot actually holds, by the allocator's own count. The
    // `Stats` figure is what the CLI prints and rounds to whole sections, so it
    // is not the right denominator for a question about bytes.
    let held = LIVE.load(Ordering::Relaxed) - live_before;

    let index = loaded.stats().total_bytes();
    let extra = peak.saturating_sub(live_before);

    println!(
        "file {:.1} MB, index {:.1} MB ({:.1} MB allocated), load peak {:.1} MB \
         above the floor ({:.2}x the index, {:.2}x the file)",
        file_len as f64 / 1e6,
        index as f64 / 1e6,
        held as f64 / 1e6,
        extra as f64 / 1e6,
        extra as f64 / index as f64,
        extra as f64 / file_len as f64
    );

    // The index itself is the floor: every byte of it is allocated during the
    // load and kept. Anything above it is the parser's working set — a section
    // buffer, a placeholder column, a temporary that outlives its purpose.
    assert!(
        extra < held + held / 8,
        "load peaked at {:.1} MB for a {:.1} MB index, which means it is \
         holding something it does not need",
        extra as f64 / 1e6,
        held as f64 / 1e6
    );

    let _ = std::fs::remove_dir_all(&dir);
}
