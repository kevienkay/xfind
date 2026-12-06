//! Build a synthetic index of `N` nodes, for measuring the engine without a
//! filesystem.
//!
//! Why this exists: every number in `docs/CROSS-PLATFORM.md` came from one
//! machine's real disk, so "the query path is platform-independent" was an
//! argument from the source rather than a measurement. Generating the *snapshot*
//! instead of the files makes the corpus byte-identical on macOS, Linux and
//! Windows — different codegen, different allocator, different CPU, same input —
//! which is the only way to isolate the platform from the data.
//!
//! It is also the large-corpus fixture `ROADMAP.md` kept asking for. Creating a
//! million files to measure a million nodes took minutes and left the numbers
//! hostage to the filesystem; this takes a second and is reproducible.
//!
//! ```text
//! cargo run --release -p fastfind-app --example synth -- /tmp/ff-synth 200000
//! fastfind bench --db /tmp/ff-synth -n 300
//! ```
//!
//! The root is deliberately a path that does not exist, so `bench`'s catch-up
//! section reports "unavailable" instead of walking a real disk.

use std::path::Path;

use fastfind_core::model::ATTR_DIRECTORY;
use fastfind_core::{snapshot, IndexBuilder};

const STEMS: &[&str] = &[
    "readme", "index", "main", "util", "chrome", "config", "report", "notes", "setup", "data",
    "render", "socket", "parse", "cache", "route", "store",
];
const EXTS: &[&str] = &[
    "txt", "md", "rs", "js", "json", "png", "exe", "log", "so", "h",
];
const DIRS: &[&str] = &[
    "src",
    "lib",
    "include",
    "bin",
    "share",
    "cache",
    "project",
    "node_modules",
    "Documents",
    "Library",
];

/// Deterministic, so two runs produce the same snapshot and the same numbers.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let db = args.next().unwrap_or_else(|| "/tmp/ff-synth".into());
    let nodes: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(100_000);

    // Not a real path on purpose: `bench` will try to resume from it.
    let root = Path::new("/ff-synth");

    let mut b = IndexBuilder::new(nodes, 1, b'/');
    let mut rng = Lcg(0x5eed);
    let now = fastfind_core::model::now_unix();

    b.upsert(1, 1, "/ff-synth", 0, now, now, ATTR_DIRECTORY);
    let mut dirs: Vec<u64> = vec![1];
    let mut name = String::with_capacity(96);

    for i in 1..nodes as u64 {
        // One in nine nodes is a directory, so the tree has the shape of a real
        // one: a few thousand directories, a long tail of files under them.
        let is_dir = i % 9 == 0;
        // Pseudo-random parent drawn from every directory so far. Depth then
        // grows like log(n) rather than in a single flat fan-out, which is what
        // makes `depth` and subtree ranges realistic.
        let parent = dirs[(i.wrapping_mul(2_654_435_761) % dirs.len() as u64) as usize];

        name.clear();
        if is_dir {
            let d = DIRS[(i as usize) % DIRS.len()];
            name.push_str(d);
            name.push('_');
            name.push_str(&i.to_string());
            b.upsert(i, parent, &name, 0, now, now, ATTR_DIRECTORY);
            dirs.push(i);
        } else {
            let stem = STEMS[(i as usize * 7) % STEMS.len()];
            let ext = EXTS[(i as usize) % EXTS.len()];
            name.push_str(stem);
            name.push('_');
            name.push_str(&i.to_string());
            // A long tail of longer names, because trigram counts scale with
            // name length and a corpus of only short names flatters the index.
            if i % 5 == 0 {
                name.push_str("_component");
                name.push_str(&format!("{:08x}", rng.next() & 0xffff_ffff));
            }
            name.push('.');
            name.push_str(ext);

            let size = rng.next() % 4_000_000;
            let mtime = now - (rng.next() % (400 * 86_400)) as i64;
            b.upsert(i, parent, &name, size, mtime, now, 0);
        }
    }

    let snap = b.finish();
    let dir = fastfind_app::paths::volume_dir(Path::new(&db), root);
    let native = fastfind_app::paths::native_dir(&dir);
    fastfind_app::paths::write_root(&dir, root);
    match snapshot::save(&snap, &native.join("snapshot.bin")) {
        Ok(()) => {
            let s = snap.stats();
            println!(
                "synth {} nodes · {} names · arena {} KiB · {} postings",
                s.nodes,
                s.names,
                s.name_arena_bytes / 1024,
                s.postings
            );
            println!("  {}", native.join("snapshot.bin").display());
            // Said out loud because `stats` follows this line and its memory
            // numbers look plausible: every name here is unique, where a real
            // tree has about 43% unique names. That makes this a good query
            // benchmark and a bad memory model. The memory model is in
            // `docs/CROSS-PLATFORM.md` and comes from two real disks.
            println!("  (every name unique — a query benchmark, not a memory model)");
        }
        Err(e) => {
            eprintln!("could not write the snapshot: {e}");
            std::process::exit(1);
        }
    }
}
