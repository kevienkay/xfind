//! Real-snapshot load/query/remap/drop soak. Uses only an owned private copy.
//! Usage: mmap_lifecycle SNAPSHOT [CYCLES] [--control] [--fd-pressure] [--private-backing]
//! --control pauses at stage lines for an external vmmap/FD inspection.
use fastfind_core::{search, snapshot, Query, Snapshot};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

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

struct Owner(PathBuf);
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn descriptors() -> usize {
    #[cfg(unix)]
    {
        std::fs::read_dir("/dev/fd").unwrap().count()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

#[cfg(unix)]
fn descriptor_exhaustion(path: &std::path::Path, private: bool) {
    let mut owned = private.then(|| snapshot::load(path).unwrap());
    let mut previous = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: initialized only after success. The limit is changed solely in
    // this standalone probe process, never in the app or test runner.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, previous.as_mut_ptr()) },
        0
    );
    let previous = unsafe { previous.assume_init() };
    let limit = libc::rlimit {
        rlim_cur: previous.rlim_cur.min(64),
        rlim_max: previous.rlim_max,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut held = Vec::new();
    loop {
        match std::fs::File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(e) => {
                assert_eq!(e.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
    }
    // Two available descriptors: open source + first arena clone succeed,
    // second clone fails, exercising cleanup of partially-created mappings.
    assert!(held.len() >= 2);
    held.pop();
    held.pop();
    if let Some(owned) = owned.as_mut() {
        let failed = owned.index.map_postings_in(path.parent().unwrap());
        assert!(matches!(failed, Err(ref e) if e.raw_os_error() == Some(libc::EMFILE)));
        assert_eq!(owned.index.mapped_postings_bytes(), 0);
    } else {
        let failed = unsafe { snapshot::load_mapped(path) };
        assert!(
            matches!(failed, Err(fastfind_core::Error::Io(ref e)) if e.raw_os_error() == Some(libc::EMFILE))
        );
    }
    drop(held);
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &previous) },
        0
    );
}
fn stage(phase: &str, mapped: usize, control: bool) {
    println!(
        "stage\t{phase}\t{}\t{}\t{mapped}",
        LIVE.load(Ordering::Relaxed),
        descriptors()
    );
    std::io::stdout().flush().unwrap();
    if control {
        let mut line = String::new();
        assert_ne!(std::io::stdin().read_line(&mut line).unwrap(), 0);
    }
}
fn digest(snap: &Snapshot, raw: &str) -> u64 {
    let q = Query::parse(raw, 1_797_350_400);
    let (hits, stats) = search(snap, &q, 200);
    hits.iter().fold(stats.candidates as u64, |mut h, hit| {
        h = h
            .wrapping_mul(31)
            .wrapping_add(snap.table.frn[hit.node as usize]);
        h = h
            .wrapping_mul(31)
            .wrapping_add(snap.table.size.get(hit.node as usize));
        h = h.wrapping_mul(31).wrapping_add(hit.score as u64);
        for b in snap.path_of(hit.node).bytes() {
            h = h.wrapping_mul(31).wrapping_add(b as u64);
        }
        h
    })
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cycles = args
        .get(2)
        .and_then(|v| v.parse().ok())
        .unwrap_or(100usize)
        .max(1);
    let control = args.iter().any(|a| a == "--control");
    let private = args.iter().any(|a| a == "--private-backing");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ff-mmap-soak-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let owner = Owner(dir);
    let path = owner.0.join("snapshot.bin");
    std::fs::copy(&args[1], &path).unwrap();
    let baseline = snapshot::load(&path).unwrap();
    let queries = [
        "chrome",
        "ab",
        "co",
        "a",
        "path:project",
        "文件",
        "zzzz-no-such-file",
    ];
    let expected = queries.map(|q| digest(&baseline, q));
    println!("cycle\theap_after_drop\topen_descriptors");
    let base_fds = descriptors();
    let base_heap = LIVE.load(Ordering::Relaxed);
    stage("before", 0, control);
    #[cfg(unix)]
    if args.iter().any(|a| a == "--fd-pressure") {
        descriptor_exhaustion(&path, private);
        assert_eq!(descriptors(), base_fds);
        stage("after_fd_pressure", 0, control);
    }
    let mut after_min = usize::MAX;
    let mut after_max = 0usize;
    for cycle in 0..cycles {
        // SAFETY: the owned private inode is unchanged until all maps are gone.
        let mut mapped = if private {
            let mut snap = snapshot::load(&path).unwrap();
            snap.index.map_postings_in(path.parent().unwrap()).unwrap();
            snap
        } else {
            unsafe { snapshot::load_mapped(&path).unwrap() }
        };
        let n: usize = mapped.index.mapped_postings().map(|v| v.len()).sum();
        assert!(n > 0);
        if cycle == 0 {
            stage("mapped", n, control);
        }
        for remap in 0..2 {
            if remap > 0 {
                mapped.index.remap_postings().unwrap();
            }
            for (i, q) in queries.iter().enumerate() {
                assert_eq!(digest(&mapped, q), expected[i]);
            }
        }
        drop(mapped);
        let after = LIVE.load(Ordering::Relaxed);
        let fds = descriptors();
        assert_eq!(fds, base_fds, "descriptor leak at cycle {cycle}");
        assert!(
            after <= base_heap + 64 * 1024,
            "live heap grew at cycle {cycle}: {base_heap} -> {after}"
        );
        after_min = after_min.min(after);
        after_max = after_max.max(after);
        println!("{cycle}\t{after}\t{fds}");
        if cycle == 0 {
            stage("first_drop", 0, control);
        }
    }
    println!(
        "result\t{cycles}\t{after_min}\t{after_max}\t{}",
        cycles * 2 * queries.len()
    );
    stage("finished", 0, control);
    drop(baseline);
}
