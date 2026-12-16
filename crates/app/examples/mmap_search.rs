//! Experimental posting-only mmap comparison. Always owns a private snapshot
//! copy so no normal index writer can invalidate its mappings.
//! Usage: mmap_search SNAPSHOT heap|private|mmap [ITERATIONS] [--control]
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fastfind_core::{search_page, snapshot, Query, Snapshot};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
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

struct PrivateCopy(PathBuf);
impl Drop for PrivateCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn private_copy(source: &str) -> (PrivateCopy, PathBuf) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ff-mmap-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join("snapshot.bin");
    std::fs::copy(source, &path).unwrap();
    (PrivateCopy(dir), path)
}

#[cfg(unix)]
fn faults() -> (i64, i64) {
    let mut value = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: value is writable storage and only read after successful getrusage.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, value.as_mut_ptr()) },
        0
    );
    let value = unsafe { value.assume_init() };
    (value.ru_minflt as i64, value.ru_majflt as i64)
}
#[cfg(not(unix))]
fn faults() -> (i64, i64) {
    (0, 0)
}

fn checkpoint(snap: &Snapshot, phase: &str, control: bool) {
    println!(
        "stage\t{phase}\t{}\t{}\t{}",
        LIVE.load(Ordering::Relaxed),
        PEAK.load(Ordering::Relaxed),
        snap.index.mapped_postings().map(|v| v.len()).sum::<usize>()
    );
    std::io::stdout().flush().unwrap();
    if control {
        let mut line = String::new();
        assert_ne!(std::io::stdin().read_line(&mut line).unwrap(), 0);
    }
}

fn queries(snap: &mut Snapshot, phase: &str, n: usize, remap: bool) {
    for raw in [
        "chrome",
        "name:=chrome.exe",
        "chrome*",
        "*.png",
        "ext:rs",
        "path:project",
        "size:>1MB",
        "modified:<7d",
        "a",
        "ab",
        "co",
        "src",
        "rs",
        ".js",
        "report",
        "aa",
        "in",
        "node",
        "文件",
        "目录",
        "zzzz-no-such-file",
    ] {
        let q = Query::parse(raw, 1_797_350_400);
        let mut expected = None;
        let mut samples = Vec::with_capacity(n);
        let start_faults = faults();
        for _ in 0..n {
            if remap {
                snap.index.remap_postings().unwrap();
            }
            let t = Instant::now();
            let (hits, stats) = search_page(snap, &q, 200, 0);
            let elapsed = t.elapsed().as_secs_f64() * 1000.0;
            let digest = hits.iter().fold(stats.candidates as u64, |h, v| {
                h.wrapping_mul(31)
                    .wrapping_add(v.node as u64)
                    .wrapping_add(v.score as u64)
            });
            assert_eq!(*expected.get_or_insert(digest), black_box(digest));
            samples.push(elapsed);
        }
        let end_faults = faults();
        samples.sort_by(f64::total_cmp);
        let p = |percent| samples[(n - 1) * percent / 100];
        println!(
            "query\t{phase}\t{raw}\t{:.4}\t{:.4}\t{:.4}\t{}\t{}\t{}",
            p(50),
            p(95),
            samples[n - 1],
            expected.unwrap(),
            end_faults.0 - start_faults.0,
            end_faults.1 - start_faults.1
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n = args
        .get(3)
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
        .max(1);
    let control = args.iter().any(|v| v == "--control");
    let (_owner, path) = private_copy(&args[1]);
    let t = Instant::now();
    let mut snap = match args[2].as_str() {
        "heap" => snapshot::load(&path).unwrap(),
        // SAFETY: this process owns the private directory and never modifies
        // the copied inode. The owner is dropped only after the snapshot.
        "mmap" => unsafe { snapshot::load_mapped(&path).unwrap() },
        "private" => {
            let mut snap = snapshot::load(&path).unwrap();
            snap.index.map_postings_in(path.parent().unwrap()).unwrap();
            snap
        }
        _ => panic!("mode must be heap, private or mmap"),
    };
    println!("load_ms\t{:.3}", t.elapsed().as_secs_f64() * 1000.0);
    checkpoint(&snap, "loaded", control);
    queries(&mut snap, "first", 1, false);
    queries(&mut snap, "warm", n, false);
    checkpoint(&snap, "warm", control);
    for bytes in snap.index.mapped_postings() {
        for page in bytes.chunks(4096) {
            black_box(page[0]);
        }
    }
    checkpoint(&snap, "all_postings_touched", control);
    snap.index.remap_postings().unwrap();
    checkpoint(&snap, "remapped", control);
    queries(&mut snap, "refault", n.min(30), true);
    checkpoint(&snap, "after_refault", control);
    drop(snap);
}
