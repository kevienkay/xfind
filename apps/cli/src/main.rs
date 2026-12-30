//! `fastfind` — Phase 0 command line.
//!
//! Deliberately UI-free. Before any Tauri window exists, this is the tool that
//! answers the only question that matters for the project: *is the engine fast
//! and correct enough to be worth building a product around?*
//!
//! ```text
//! fastfind index  <path>|--all [--db DIR]
//! fastfind serve  [path] [--db DIR] [--idle-exit SECS]
//! fastfind search <query> [--db DIR] [--limit N] [--stat] [--json]
//! fastfind stats  [--db DIR]
//! fastfind bench  [--db DIR] [-n ITER] [--limit N]
//! fastfind verify [--db DIR]
//! fastfind watch  [path] [--db DIR] [--once]
//! fastfind volumes [--db DIR]
//! ```

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastfind_app::config::Config;
use fastfind_app::ipc;
use fastfind_app::lock::VolumeLock;
use fastfind_app::paths::{
    content_dir, default_db, find_index_dir, has_native, home, indexed_volumes, native_dir,
    read_root, volume_dir,
};
use fastfind_app::process::background_command;
use fastfind_app::{Engine, MatchedField, SearchFilter, SearchMode, SearchRequest, SearchResponse};
use fastfind_content::extract::ExtractConfig;
use fastfind_content::ContentEngine;
use fastfind_core::checkpoint::Checkpoint;
use fastfind_core::delta::{self, DeltaLog};
use fastfind_core::model::{is_dir, now_unix, SIZE_UNKNOWN, TIME_UNKNOWN};
use fastfind_core::{
    search, snapshot, ApplyStats, Change, IndexBuilder, LiveIndex, Query, Snapshot, Strategy,
};

/// What the content index last did, and whether the follower has stopped.
///
/// Its own module because `doctor` is the reader and `content`/`serve` are the
/// writers, and a status file that three call sites touch is easier to keep
/// honest when the format is in one place.
mod documents;
mod status;

fn main() {
    restore_sigpipe();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        usage();
        std::process::exit(2);
    }
    let code = match argv[0].as_str() {
        "index" => cmd_index(&argv[1..]),
        "volumes" => cmd_volumes(&argv[1..]),
        "search" => cmd_search(&argv[1..]),
        "content" => cmd_content(&argv[1..]),
        "documents" => documents::run(&argv[1..]),
        "document-extract" => documents::extract(&argv[1..]),
        "stats" => cmd_stats(&argv[1..]),
        "bench" => cmd_bench(&argv[1..]),
        "verify" => cmd_verify(&argv[1..]),
        "watch" => cmd_watch(&argv[1..]),
        "serve" => cmd_serve(&argv[1..]),
        "catchup" => cmd_catchup(&argv[1..]),
        "login" => cmd_login(&argv[1..]),
        "doctor" => cmd_doctor(&argv[1..]),
        "config" => cmd_config(&argv[1..]),
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        "-V" | "--version" | "version" => {
            println!("fastfind {}", env!("CARGO_PKG_VERSION"));
            0
        }
        other => {
            eprintln!("unknown command: {other}");
            usage();
            2
        }
    };
    std::process::exit(code);
}

/// Rust ignores `SIGPIPE` at startup, which turns the completely ordinary
/// `fastfind search chrome | head` into a panic:
///
/// ```text
/// thread 'main' panicked at library/std/src/io/stdio.rs: failed printing to
/// stdout: Broken pipe (os error 32)
/// ```
///
/// Every standard Unix tool just dies quietly on a closed pipe; restore that.
#[cfg(unix)]
fn restore_sigpipe() {
    // SAFETY: `signal` with SIG_DFL is async-signal-safe and touches no Rust
    // state. Called once, before any threads exist.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_sigpipe() {}

// The defaults, in one place each. They used to be literals in the help text
// and other literals in the parsers, and the two drifted: `--limit` was printed
// as 2,000 for content after the code had moved to 50,000, and `--save-interval`
// as 10 after the code had moved to 300. A number that appears twice is a number
// that will disagree with itself, so the help is formatted from these.
const DEFAULT_LIMIT: usize = 20;
// No `DEFAULT_CONTENT_LIMIT`: `content` has no default bound any more. "Index
// this subtree" means the subtree; the only thing that needs asking about is a
// pass over the whole index, and that question is asked with the number of
// files and the bytes it would read — which a constant cannot say.
const DEFAULT_MAX_BYTES: u64 = 20 << 20;
const DEFAULT_MAX_TEXT: u64 = 2 << 20;
const DEFAULT_SAVE_INTERVAL: u64 = 300;
const DEFAULT_WATCH_TIMEOUT: u64 = 30;
/// How often `serve` may hand a batch of new text files to `content`.
///
/// Thirty seconds is the gap between "I saved the note" and "the note is
/// searchable", and it is also the floor that keeps a compiler writing a
/// thousand files a second from spawning a process a second. Zero turns the
/// whole thing off, which is what a machine with no content index gets anyway.
const DEFAULT_CONTENT_INTERVAL: u64 = 30;
const DEFAULT_BENCH_ITERATIONS: usize = 200;

fn usage_text() -> String {
    format!(
        "WingFind {} — instant local file search

USAGE
  fastfind index  <path>            build or rebuild the index for <path>
  fastfind index  --all             build one index per mounted disk
  fastfind volumes                  list the disks and whether they are indexed
  fastfind content [path]           extract text and build the content index
  fastfind documents --help        search PDF and Word documents
  fastfind serve  [path]            keep the index warm; answer queries locally
                                    (no path: every indexed disk, one endpoint)
  fastfind search <query>           query the index (via the daemon when one is up)
  fastfind catchup [path]           apply changes made while we were not running
  fastfind stats                    index statistics and memory footprint
                                    (--postings: where the posting lists go)
  fastfind bench                    latency benchmark suite
  fastfind verify                   check index invariants
  fastfind watch [path]             keep the index live, query it interactively
  fastfind login [on|off|status]    start the window at login (default: status)
  fastfind doctor                   check that this install can actually run
  fastfind config [key [value]]     read or write the settings file

OPTIONS
  --db <dir>        index directory (default: ~/.fastfind)
  --progress        index: print `progress files=N dirs=N ms=N` to stderr while
                    scanning (every 250 ms, and immediately on the first entry)
  --progress        content: print `progress considered=N indexed=N total=N ms=N`
                    to stderr while reading (same cadence; `total` is exact)
  --limit <n>       max results (default {limit})
  --sort <order>    name, path, size, modified, ext (append :desc for descending)
  --offset <n>      skip the first n results
  --mode <m>        filename (default) | fulltext | combined
  --filter <k:v>    structured filter, repeatable: ext:rs,py  size:>1mb
                    path:src  modified:<7d  type:image  is:dir|file|hidden
  --max-bytes <n>   content: skip files larger than this (default {max_bytes}MB)
  --max-text <n>    content: keep at most this much text per file (default {max_text}MB)
  --limit <n>       content: stop after n text files (default: no limit; a
                    pass over the whole index asks first, see --yes)
  --yes             content: don't ask before a whole-index pass
  --from <file>     content: index the paths listed in <file>, one per line
                    (a work list; paths that are gone are skipped)
  --snippets        include a text snippet per content hit
  --no-daemon       ignore a running daemon and load the snapshot here
  --stat            fill size/mtime by stat-ing the result files
  --json            machine-readable output

serve options:
  --heap            use heap postings instead of the default memory mapping
  --idle-exit <s>   shut down after s seconds without a query (default: stay up)
  --save-interval <s>  shortest time between snapshot rewrites (default {save_interval})
  --save-min-changes <n>
                    rewrite the snapshot after n changes (default: never —
                    the change log's size decides)
  -n <iterations>   bench iterations (default {bench_iterations})
  --only <query>    bench: run just that one query from the suite (for profiling
                    and for A/B on one code path; must match exactly)
  --skip-catchup    bench: leave out the catch-up walk, which reads every
                    directory on the volume and takes minutes on a full disk
  --once            watch: apply one batch, then exit (used by CI)
  --timings         catchup/serve: print where the startup time went
  --deep            catchup/watch: ignore the fast path and rescan everything
  --no-catchup      watch: start without reconciling downtime first
  --timeout <secs>  watch: exit when idle this long (default {watch_timeout})
  --save-interval <secs>
                    watch: persist the snapshot this often (0 = never, default {save_interval})
  --content-interval <secs>
                    serve: hand new text files to `content` at most this often
                    (default {content_interval}, 0 = never)

QUERY SYNTAX
  chrome                  substring on the file name
  name:=chrome.exe        exact name
  *.png  chrome*  rep?rt  wildcards
  ext:png,mp4             extension set
  path:project            substring on the full path
  size:>1GB  size:<10mb   size comparison
  modified:<7d  created:>2024-01-01
  type:image  is:dir  is:hidden
  a b                     AND      a | b   OR      !a  -a   NOT      (a|b) c",
        env!("CARGO_PKG_VERSION"),
        limit = DEFAULT_LIMIT,
        max_bytes = DEFAULT_MAX_BYTES >> 20,
        max_text = DEFAULT_MAX_TEXT >> 20,
        save_interval = DEFAULT_SAVE_INTERVAL,
        watch_timeout = DEFAULT_WATCH_TIMEOUT,
        content_interval = DEFAULT_CONTENT_INTERVAL,
        bench_iterations = DEFAULT_BENCH_ITERATIONS,
    )
}

fn usage() {
    eprintln!("{}", usage_text());
}

// ------------------------------------------------------------- commands ----

fn cmd_index(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();

    // `--all`: every mounted filesystem worth indexing, one snapshot each.
    //
    // One snapshot per volume rather than one for all of them, because the
    // native score is a function of the file alone (kind of match, name
    // length, depth, mtime) and never of the corpus — so ranking two volumes'
    // result lists by that score is the same ordering one big index would have
    // produced. That is what lets the daemon keep them separate and still
    // answer one query over all of them; see `Ctx::answer`.
    if args.has("all") {
        return index_all(&db, args.has("progress"));
    }

    let target = match args.pos.first() {
        Some(t) => t.clone(),
        None => {
            eprintln!("index: missing <path> (or --all for every disk)");
            return 2;
        }
    };
    let root = std::fs::canonicalize(&target).unwrap_or_else(|_| PathBuf::from(&target));
    let dir = volume_dir(&db, &root);
    let Some(lock) = lock_volume(&dir) else {
        return 1;
    };
    match build_index(&root, &db, false, args.has("progress"), &lock) {
        Some(_) => 0,
        None => 1,
    }
}

/// Index every volume this machine has.
fn index_all(db: &Path, progress: bool) -> i32 {
    let volumes = fastfind_platform::volumes::volumes();
    if volumes.is_empty() {
        eprintln!("index --all: no indexable volumes found");
        return 1;
    }
    println!("{} volume(s)", volumes.len());
    let mut failed = 0;
    for v in &volumes {
        println!("\n{}  ({})", v.label(), v.fs);
        // One claim per volume, released before the next one is taken: two
        // volumes are two snapshots, and holding both would make a daemon on
        // either of them impossible for the length of an 85-second scan.
        let Some(lock) = lock_volume(&volume_dir(db, &v.root)) else {
            failed += 1;
            continue;
        };
        match build_index(&v.root, db, false, progress, &lock) {
            Some(_) => {}
            None => failed += 1,
        }
    }
    if failed > 0 {
        eprintln!("\n{failed} of {} volume(s) failed", volumes.len());
        return 1;
    }
    0
}

fn cmd_volumes(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let volumes = fastfind_platform::volumes::volumes();
    if volumes.is_empty() {
        println!("no indexable volumes");
        return 0;
    }
    // A mount point can be arbitrarily long, so the column is capped and the
    // overflow ellipsised rather than allowed to push the other columns off
    // the terminal.
    const W: usize = 44;
    let row = |label: &str, fs: &str, size: &str, free: &str, index: &str| {
        let mut l: String = label.chars().take(W).collect();
        if label.chars().count() > W {
            l.truncate(W - 1);
            l.push('…');
        }
        println!(
            "{l:<W$}  {fs:<5}  {size:>9}  {free:>9}  {index}",
            W = W,
            fs = fs,
            size = size,
            free = free,
            index = index
        );
    };
    row("volume", "fs", "size", "free", "index");
    for v in &volumes {
        let dir = volume_dir(&db, &v.root);
        let index = if has_native(&dir) {
            match load_snapshot(&dir) {
                Ok((s, _)) => format!("{} nodes", num(s.stats().nodes as u64)),
                Err(_) => "unreadable".to_string(),
            }
        } else {
            "-".to_string()
        };
        row(
            &v.label(),
            &v.fs,
            &v.total_bytes.map(human_bytes).unwrap_or_else(|| "-".into()),
            &v.free_bytes.map(human_bytes).unwrap_or_else(|| "-".into()),
            &format!(
                "{index}{}",
                if v.is_writable_by_people() {
                    ""
                } else {
                    "  (read-only)"
                }
            ),
        );
    }
    0
}

/// Claim a volume's native index for writing, or print who has it.
///
/// Taken here rather than inside the writers on purpose: the lock is passed
/// down as `&VolumeLock`, so a new call path cannot compile without deciding
/// where the claim comes from. That is the whole bug — `fastfind index` used to
/// have no idea it was about to be overwritten.
fn lock_volume(dir: &Path) -> Option<VolumeLock> {
    match VolumeLock::acquire(&native_dir(dir)) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("{e}");
            None
        }
    }
}

/// The snapshot plus every change applied since it was written.
///
/// Every read path goes through here rather than `snapshot::load`, because a
/// baseline on its own is a *stale* index: the daemon has been appending to the
/// change log since the last save, and a query that skips the replay answers
/// from a table that is missing those files. Nothing in the snapshot says how
/// old it is, so this is not something a caller can decide per site.
///
/// Read-only: `delta::replay` never truncates, so this is safe while the daemon
/// is appending (a torn tail is simply the record that has not landed yet).
fn load_snapshot(dir: &Path) -> Result<(Snapshot, delta::Replay), fastfind_core::Error> {
    let (snap, log, _) = load_snapshot_stats(dir)?;
    Ok((snap, log))
}

/// The same load, plus whether replaying the log rebuilt the layout.
///
/// A replay that rebuilt has already paid for the record that caused it, but
/// the record is still on disk: every later start pays it again. Only `serve`
/// cares, because only `serve` can publish the result — hence the wrapper above
/// and this one caller.
fn load_snapshot_stats(
    dir: &Path,
) -> Result<(Snapshot, delta::Replay, bool), fastfind_core::Error> {
    let native = native_dir(dir);
    // The log is read **before** the baseline, and the order is the whole point.
    //
    // A save is three steps: write a new snapshot, rename it into place, then
    // truncate the log. Reading the baseline first puts the rename and the
    // truncate in the middle of this function: load the old snapshot, watch the
    // daemon publish a newer one and clear the log, then replay nothing — a
    // state that never existed, with the newest files simply absent. That is
    // the Windows failure this test chased for three rounds: the content child
    // resolved a path against a snapshot that predated the file and a log that
    // had already forgotten it, and said the file was gone.
    //
    // Read the log first and that interleaving cannot happen. A short log means
    // the truncate already happened, which means the rename did too, so the
    // baseline that follows is at least as new as the log. The reverse — a full
    // log over a newer baseline — is harmless, because a record is an absolute
    // upsert by FRN and replaying in order ends at the state the baseline
    // already holds.
    let log = match delta::replay(&native.join("delta.bin")) {
        Ok(r) => r,
        // A log we cannot read is not a reason to refuse the baseline: the
        // index is still usable, and it says so rather than quietly answering
        // from a table that may be missing changes.
        Err(e) => {
            eprintln!("note: change log unreadable ({e}); the index may be stale");
            delta::Replay::default()
        }
    };
    let mut snap = snapshot::load(&native.join("snapshot.bin"))?;
    let mut rebuilt = false;
    if !log.is_empty() {
        rebuilt = fastfind_core::live::apply_changes(&mut snap, &log.changes).rebuilt;
        // Replay can carry a child whose parent directory is not in the
        // baseline (a full catch-up after downtime used to leave 25 of them on
        // this machine). Those bare roots have no path; drop them as loading a
        // saved snapshot already does.
        snap.drop_orphan_roots();
    }
    Ok((snap, log, rebuilt))
}

/// Open the change log for appending, or say why not.
fn open_log(dir: &Path) -> Option<DeltaLog> {
    match DeltaLog::open(&native_dir(dir).join("delta.bin")) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("cannot open the change log ({e})");
            None
        }
    }
}

/// The exclusion list from `config`, expanded against `$HOME`.
///
/// Read on every call rather than cached: `fastfind config exclude` may run
/// while the daemon is up, and the next reconcile should honour it. The file is
/// a few hundred bytes and this happens once per build, not per file.
fn configured_excludes(db: &Path) -> fastfind_platform::Excludes {
    let paths = Config::load(db).excludes(home().as_deref());
    if !paths.is_empty() {
        // Printed once per build. An exclusion that silently keeps a directory
        // out of the index is indistinguishable from a bug that never saw it.
        for p in &paths {
            eprintln!("excluding {}", p.display());
        }
    }
    fastfind_platform::Excludes::new(paths)
}

/// When to print a `progress` line during a scan.
///
/// Time-based, not count-based: the point is a number that moves on a slow
/// scan, and how many files that takes depends entirely on the disk — 250 ms is
/// ~5,000 entries on a warm APFS cache and a few hundred on a cold spinning
/// disk. A count-based threshold would either flood a fast machine or say
/// nothing for a minute on a slow one.
///
/// Extracted so the decision is testable with an injected clock. The alternative
/// is a test that sleeps, which is a test that fails on a loaded CI machine for
/// a reason that has nothing to do with this code.
struct Progress {
    every: Duration,
    last: Option<Instant>,
    enabled: bool,
}

impl Progress {
    fn new(enabled: bool) -> Self {
        Self {
            every: Duration::from_millis(250),
            // `None`, not `now()`: the first entry prints immediately. A scan of
            // a small tree finishes in under 250 ms, and "started and then said
            // nothing" is exactly the case where a progress line matters.
            last: None,
            enabled,
        }
    }

    fn due(&mut self, now: Instant) -> bool {
        if !self.enabled {
            return false;
        }
        match self.last {
            Some(t) if now.duration_since(t) < self.every => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

/// Scan `root`, build a snapshot and persist it with a matching checkpoint.
///
/// The caller holds the volume lock; `_lock` exists so that it has to.
fn build_index(
    root: &Path,
    db: &Path,
    quiet: bool,
    progress: bool,
    _lock: &VolumeLock,
) -> Option<Snapshot> {
    let volume_id = fnv32(root.to_string_lossy().as_bytes());
    let excludes = configured_excludes(db);
    let mut builder = IndexBuilder::new(1 << 16, volume_id, fastfind_platform::separator());

    if !quiet {
        println!("scanning {}", root.display());
    }
    // Where the journal stood *before* the scan. A change that lands while the
    // scan runs is then replayed on the next start instead of being missed by
    // both — replaying a change the scan already saw costs one `lstat`, while a
    // change that falls between the two is a hole nothing later repairs.
    #[cfg(target_os = "macos")]
    let journal_marker = Some(fastfind_platform::fsevents::current_event_id());
    #[cfg(not(target_os = "macos"))]
    let journal_marker: Option<u64> = None;
    let scan_started = Instant::now();
    let mut progress = Progress::new(progress);
    let mut files = 0u64;
    let mut dirs = 0u64;
    let report = match fastfind_platform::scan(root, &excludes, &mut |e| {
        if e.attrs & fastfind_core::ATTR_DIRECTORY != 0 {
            dirs += 1;
        } else {
            files += 1;
        }
        // stderr, and one `key=value` per field: the window reads this while the
        // index is being built, and stdout is the human report. Counted here
        // rather than taken from `report`, which does not exist yet.
        if progress.due(Instant::now()) {
            eprintln!(
                "progress files={files} dirs={dirs} ms={}",
                scan_started.elapsed().as_millis()
            );
        }
        builder.upsert(
            e.frn,
            e.parent_frn,
            e.name,
            e.size,
            e.mtime,
            e.ctime,
            e.attrs,
        );
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("scan failed: {e}");
            return None;
        }
    };
    if !root.exists() {
        eprintln!("root disappeared during scan: {}", root.display());
        return None;
    }
    let scan_ms = scan_started.elapsed();

    let build_started = Instant::now();
    let snap = builder.finish();
    let build_ms = build_started.elapsed();

    let stats = snap.stats();
    let dir = volume_dir(db, root);
    let snap_path = native_dir(&dir).join("snapshot.bin");
    // Written before the snapshot, so an index that exists is always one that
    // says what it is an index *of*. `native_dir` above is what creates `dir`.
    fastfind_app::paths::write_root(&dir, root);
    // What the scan could not read, written down. `index` prints it once and a
    // terminal scrolls; `doctor` is asked this question days later, when the
    // symptom is "my files are not searchable" and the cause was a directory
    // dropped on the day the index was built.
    status::Scan {
        finished: now_unix(),
        root: root.to_string_lossy().into_owned(),
        files: report.files,
        dirs: report.dirs,
        skipped: report.errors,
        denied: report.denied,
        mounts: report.mounts,
        hardlinks: report.hardlinks,
        attr_list: report.attr_list,
        elapsed_ms: report.elapsed_ms,
    }
    .write(&native_dir(&dir));
    if let Err(e) = snapshot::save(&snap, &snap_path) {
        eprintln!("cannot write snapshot: {e}");
        return None;
    }
    // The scan just saw the whole tree, so the log describes changes the new
    // baseline already contains. Replaying them on top would be wrong, not just
    // redundant: a `Remove` recorded before the scan would delete a file the
    // scan found. Dropping the file is enough — nothing holds it here, and the
    // volume lock keeps a writer from opening it mid-delete.
    let _ = std::fs::remove_file(native_dir(&dir).join("delta.bin"));
    let snap_bytes = std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);

    let mut cp = Checkpoint::new(volume_id);
    cp.generation = snap.generation;
    cp.node_count = stats.nodes as u64;
    cp.index_version = fastfind_core::checkpoint::INDEX_VERSION;
    // macOS reuses `last_usn` for the FSEvents id; the field means "where the
    // journal was", and each platform has exactly one journal.
    if let Some(id) = journal_marker {
        cp.last_usn = marker_to_i64(id);
    }
    #[cfg(windows)]
    if let Some(j) = report.journal {
        cp.journal_id = j.journal_id;
        cp.last_usn = j.next_usn;
        cp.next_usn = j.next_usn;
        cp.lowest_valid_usn = j.lowest_valid_usn;
    }
    if let Err(e) = cp.save(&native_dir(&dir).join("checkpoint.bin")) {
        eprintln!("cannot write checkpoint: {e}");
        return None;
    }

    if !quiet {
        println!(
            "  files      {:>12}\n  dirs       {:>12}\n  scan       {:>12}\n  build      {:>12}",
            num(report.files),
            num(report.dirs),
            ms(scan_ms),
            ms(build_ms)
        );
        if report.errors > 0 {
            println!(
                "  skipped    {:>12} (unreadable{})",
                num(report.errors),
                if report.denied > 0 {
                    format!(", {} permission denied", num(report.denied))
                } else {
                    String::new()
                }
            );
        }
        // MFT records supply metadata during the enumeration pass.
        if report.with_meta > 0 {
            println!("  metadata   {:>12} (from $MFT)", num(report.with_meta));
        }
        if report.hardlinks > 0 {
            println!(
                "  hardlinks  {:>12} ({})",
                num(report.hardlinks),
                if cfg!(windows) {
                    "long names from base records indexed"
                } else {
                    "every name indexed"
                }
            );
        }
        if report.attr_list > 0 {
            println!(
                "  attr list  {:>12} (names in extension records, not read)",
                num(report.attr_list)
            );
        }
        println!(
            "  nodes      {:>12}\n  names      {:>12}  arena {}\n  index      {:>12}  {} trigrams / {} postings, {} bigrams / {} postings\n  total RAM  {:>12}",
            num(stats.nodes as u64),
            num(stats.names as u64),
            human_bytes(stats.name_arena_bytes as u64),
            human_bytes(stats.index_bytes as u64),
            num(stats.trigrams as u64),
            num(stats.postings as u64),
            num(stats.bigrams as u64),
            num(stats.bigram_postings as u64),
            human_bytes(stats.total_bytes() as u64)
        );
        println!(
            "  snapshot   {:>12}  {}\n  checkpoint {:>12}  generation {}",
            human_bytes(snap_bytes),
            snap_path.display(),
            "written",
            snap.generation
        );
    }
    Some(snap)
}

// --------------------------------------------------------------- resume ----

/// How this session got its index up to date with the filesystem.
struct Resumed {
    live: Arc<LiveIndex>,
    /// The change log this session appends to. Handed to the writer thread, so
    /// there is exactly one append handle per volume — two would each write at
    /// their own offset and interleave records.
    delta: DeltaLog,
    strategy: Strategy,
    changes: usize,
    upserts: usize,
    removes: usize,
    pruned_dirs: usize,
    visited_dirs: usize,
    took: Duration,
    rebuilt: bool,
    /// The log replay rebuilt the layout, so the baseline on disk no longer
    /// describes what this process holds and the log's records are expensive to
    /// replay again. `serve` publishes the baseline once when this is set.
    replay_rebuilt: bool,
    /// Files the catch-up found changed while nothing was watching.
    ///
    /// The content index has no journal of its own: it learns about a change
    /// only when the live watcher hands it a batch, and nothing was watching
    /// while the daemon was down. So these paths are the difference between
    /// "the name index caught up" and "the content index did too" — without
    /// them the file is findable by name and invisible to full text until it
    /// happens to change again.
    ///
    /// Resolved *after* the batch is applied, because a rebuild renumbers nodes
    /// and the ids a change carries are only meaningful before it.
    touched: Vec<PathBuf>,
    /// Where the time went, in the order it was spent. Measured always — four
    /// `Instant` reads against a 15-second operation — and printed only when
    /// asked for, because the summary line is what people read.
    phases: [(&'static str, Duration); 4],
}

impl Resumed {
    fn timings(&self) -> String {
        let mut out = String::from("  ");
        for (name, d) in self.phases {
            out.push_str(&format!("{name} {} · ", ms(d)));
        }
        out.push_str(&format!("total {}", ms(self.took)));
        out
    }
}

impl Resumed {
    fn describe(&self) -> String {
        if self.rebuilt {
            return format!(
                "{} · {} nodes · {}",
                self.strategy.explain(),
                num(self.live.node_count() as u64),
                ms(self.took)
            );
        }
        format!(
            "{} · +{} -{} · {} dir(s) probed ({} readdir, {} skipped) · {} nodes · {}",
            self.strategy.explain(),
            self.upserts,
            self.removes,
            num((self.visited_dirs + self.pruned_dirs) as u64),
            num(self.visited_dirs as u64),
            num(self.pruned_dirs as u64),
            num(self.live.node_count() as u64),
            ms(self.took)
        )
    }
}

/// Load the index and bring it up to date — the difference between "open the app
/// and wait for a full scan" and "open the app".
///
/// Three strategies, best first: replay the journal (Windows), probe directory
/// mtimes (POSIX), rescan everything. If the drift is large enough that replaying
/// it would cost more than rebuilding, rebuild.
fn resume_index(root: &Path, db: &Path, deep: bool, lock: &VolumeLock) -> Option<Resumed> {
    let dir = volume_dir(db, root);
    let snap_path = native_dir(&dir).join("snapshot.bin");
    let root_bytes = root.to_string_lossy().into_owned();
    let started = Instant::now();

    let delta_path = native_dir(&dir).join("delta.bin");
    let fresh_build = |rebuilt: bool, strategy: Strategy| -> Option<Resumed> {
        build_index(root, db, true, false, lock)?;
        // Each of these used to be `.ok()?`, and the three of them together
        // turned "the index cannot be read back" into a process that exited 1
        // with an empty screen. A Windows-only bug in `DeltaLog::open` hid
        // behind exactly that for a whole round: `serve` returned before binding
        // an endpoint, and the only evidence was a test timing out.
        let snap = match snapshot::load(&snap_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "the index was just written to {} but will not load back ({e})",
                    snap_path.display()
                );
                return None;
            }
        };
        let log = match DeltaLog::open(&delta_path) {
            Ok(l) => l,
            Err(e) => {
                eprintln!(
                    "cannot open the change log at {} ({e})",
                    delta_path.display()
                );
                return None;
            }
        };
        Some(Resumed {
            live: Arc::new(LiveIndex::new(snap)),
            delta: log,
            strategy,
            changes: 0,
            upserts: 0,
            removes: 0,
            pruned_dirs: 0,
            visited_dirs: 0,
            took: started.elapsed(),
            rebuilt,
            replay_rebuilt: false,
            // A full scan re-read every file, so nothing is "changed but not
            // yet indexed": the content pass that follows will find whatever
            // is new on its own.
            touched: Vec::new(),
            phases: [("load", Duration::ZERO); 4],
        })
    };

    let t = Instant::now();
    let (snap, replayed, replay_rebuilt) = match load_snapshot_stats(&dir) {
        Ok((s, r, rebuilt)) if s.describes(root_bytes.as_bytes()) => (s, r, rebuilt),
        Ok((s, _, _)) => {
            // Which of the two it was matters: a snapshot that will not load is a
            // different problem from one that loads and belongs to another root.
            eprintln!(
                "the index here describes {:?}, not {root_bytes:?}; rebuilding",
                s.root_path()
                    .map(|r| String::from_utf8_lossy(r).into_owned())
            );
            return fresh_build(true, Strategy::FullScan);
        }
        Err(e) => {
            eprintln!("cannot read the index here ({e}); rebuilding");
            return fresh_build(true, Strategy::FullScan);
        }
    };
    if !replayed.is_empty() {
        // Worth one line: it is the difference between "the snapshot on disk is
        // current" and "the snapshot is old and these records made it current",
        // and only the second one explains a startup that is slower than usual.
        eprintln!(
            "  replayed {} change(s) from {} KB of change log",
            num(replayed.records as u64),
            num(replayed.bytes.div_ceil(1024))
        );
    }
    if deep {
        eprintln!("--deep: rescanning instead of reconciling");
        return fresh_build(true, Strategy::FullScan);
    }
    let nodes = snap.table.len();
    let load = t.elapsed();

    let mut changes: Vec<Change> = Vec::new();
    #[allow(unused_mut)]
    let mut strategy = Strategy::PrunedWalk;
    let mut pruned_dirs = 0usize;
    let mut visited_dirs = 0usize;
    let t = Instant::now();

    // The best strategy on macOS: FSEvents in place of the USN journal. A
    // replay hands back *paths*, so catching up costs one `lstat` per change
    // instead of one per directory in the tree — 204 probes instead of 444,642.
    // `marker` is what the next start replays from. It is set even when the
    // replay is refused, because the walk that follows covers the same ground
    // and the marker still has to advance.
    #[cfg(target_os = "macos")]
    let (replayed, marker) = {
        let r = fsevents_catch_up(root, &dir, &snap, &configured_excludes(db));
        let replayed = match r.changes {
            Some(c) => {
                changes = c;
                strategy = Strategy::Journal;
                true
            }
            None => false,
        };
        (replayed, Some(r.marker))
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let marker: Option<u64> = None;
    #[cfg(windows)]
    let (replayed, marker) = if is_mft_snapshot(root, &snap) {
        // A walk uses path IDs. Mixing it into an FRN snapshot would
        // duplicate entries and orphan children, so rebuild on journal gaps.
        let Some((updates, cursor)) = usn_catch_up(root, &dir, &snap, &configured_excludes(db))
        else {
            return fresh_build(true, Strategy::FullScan);
        };
        changes = updates;
        strategy = Strategy::Journal;
        (true, Some(cursor))
    } else {
        (false, None)
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let replayed = false;

    if !replayed {
        // Trust a recorded mtime only if we looked at that directory after it
        // was last written. `saved_at` is the last successful reconciliation —
        // using the *build* time instead would re-read, forever, every directory
        // that changed at any point since the index was created.
        let last_seen = Checkpoint::load(&native_dir(&dir).join("checkpoint.bin"))
            .map(|c| c.saved_at)
            .unwrap_or(0)
            .max(snap.built_at);
        let fence = last_seen.saturating_sub(2);
        let excludes = configured_excludes(db);
        match fastfind_platform::catch_up(root, &snap, fence, &excludes, &mut changes) {
            Ok(r) => {
                pruned_dirs = r.dirs_pruned;
                visited_dirs = r.dirs_visited;
            }
            Err(e) => {
                eprintln!("catch-up failed ({e}); rescanning");
                return fresh_build(true, Strategy::FullScan);
            }
        }
    }

    // Past a certain amount of drift the replay is more expensive than a scan,
    // and much harder to be sure about.
    let walk = t.elapsed();
    let budget = (nodes / 8).max(8192);
    if changes.len() > budget {
        // Say why. Without this the report is "full rescan", which is
        // indistinguishable from a corrupt snapshot, a missing checkpoint and a
        // disk that genuinely changed a lot — three very different problems.
        eprintln!(
            "catch-up found {} change(s), over the {budget} budget for {nodes} \
             nodes; rebuilding instead of replaying",
            changes.len()
        );
        return fresh_build(true, Strategy::FullScan);
    }

    let upserts = changes
        .iter()
        .filter(|c| matches!(c, Change::Upsert { .. }))
        .count();
    let removes = changes.len() - upserts;
    // Opened before the batch is applied, not after: if the log cannot be
    // written the changes must go into the snapshot instead, and that decision
    // has to be made while they are still in hand.
    let mut log = match DeltaLog::open(&delta_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot open the change log ({e})");
            return None;
        }
    };
    let live = Arc::new(LiveIndex::new(snap));
    let t = Instant::now();
    if !changes.is_empty() {
        live.apply(&changes);
        // The same orphan cleanup after a full catch-up: a child whose parent
        // the baseline does not contain must not survive as a bare-name root.
        live.write(|s| {
            s.drop_orphan_roots();
        });
    }
    let apply = t.elapsed();
    // What the catch-up changed, as paths. Taken from the table rather than
    // from the journal's own path list so that every strategy yields the same
    // thing: a replay, a pruned walk and a USN journal all end up as `Change`s,
    // and only the applied table knows where a node lives.
    let touched: Vec<PathBuf> = if changes.is_empty() {
        Vec::new()
    } else {
        live.read(|s| {
            changes
                .iter()
                .filter_map(|c| match c {
                    Change::Upsert { frn, .. } => s
                        .table
                        .node_for_frn(*frn)
                        .map(|n| PathBuf::from(s.path_of(n))),
                    Change::Remove { .. } => None,
                })
                .collect()
        })
    };
    let t = Instant::now();
    if !changes.is_empty() {
        match log.append(&changes).and_then(|_| log.sync()) {
            // The checkpoint below is written only after this, so a crash
            // between the two replays the same changes — which is why records
            // are absolute rather than relative.
            Ok(_) => {}
            Err(e) => {
                eprintln!("cannot append to the change log ({e}); writing the snapshot");
                if let Err(e) = live.save(&snap_path) {
                    eprintln!("cannot persist catch-up: {e}");
                    return None;
                }
                if let Err(e) = log.clear() {
                    eprintln!("cannot clear change log: {e}");
                    return None;
                }
            }
        }
    }
    let save = t.elapsed();
    // Written even when nothing changed: `saved_at` is what lets the *next*
    // start skip these directories instead of re-reading them.
    write_checkpoint(&dir, &live, marker);
    Some(Resumed {
        live,
        delta: log,
        strategy,
        changes: changes.len(),
        upserts,
        removes,
        pruned_dirs,
        visited_dirs,
        took: started.elapsed(),
        rebuilt: false,
        replay_rebuilt,
        touched,
        phases: [
            ("load", load),
            ("walk", walk),
            ("apply", apply),
            ("save", save),
        ],
    })
}

fn write_checkpoint(dir: &Path, live: &LiveIndex, journal_marker: Option<u64>) {
    let cp_path = native_dir(dir).join("checkpoint.bin");
    let mut cp = Checkpoint::load(&cp_path).unwrap_or_else(|_| Checkpoint::new(0));
    cp.generation = live.generation();
    cp.node_count = live.node_count() as u64;
    cp.index_version = fastfind_core::checkpoint::INDEX_VERSION;
    cp.saved_at = now_unix();
    // Only a platform with a persistent journal has a marker to record. Leaving
    // it alone elsewhere keeps the field meaning one thing: "where the journal
    // was when this index was last known good".
    if let Some(id) = journal_marker {
        cp.last_usn = marker_to_i64(id);
        #[cfg(windows)]
        {
            cp.next_usn = cp.last_usn;
        }
    }
    if let Err(e) = cp.save(&cp_path) {
        eprintln!("cannot write checkpoint: {e}");
    }
}

/// NTFS reserves record 5 for the volume root. Only whole-volume MFT
/// snapshots use these IDs. A normal walk hashes the root path instead.
#[cfg(windows)]
fn is_mft_snapshot(root: &Path, snap: &Snapshot) -> bool {
    fastfind_platform::ntfs::drive_root(root).is_some()
        && snap
            .roots
            .iter()
            .any(|&r| snap.table.frn[r as usize] & 0xffff_ffff_ffff == 5)
}

#[cfg(windows)]
fn usn_catch_up(
    root: &Path,
    dir: &Path,
    snap: &Snapshot,
    excludes: &fastfind_platform::Excludes,
) -> Option<(Vec<Change>, u64)> {
    use fastfind_platform::windows::{mft_drive, usn, MftRecords, Volume};
    let letter = mft_drive(root, excludes)?;
    let cp = Checkpoint::load(&native_dir(dir).join("checkpoint.bin")).ok()?;
    let (plan, info) = usn::resume_plan(letter, Some(&cp)).ok()?;
    let fastfind_core::checkpoint::Recovery::Incremental { from_usn } = plan else {
        return None;
    };
    if from_usn < info.first_usn {
        return None;
    }
    let vol = Volume::open(letter).ok()?;
    let mut changed = std::collections::BTreeMap::new();
    let budget = (snap.table.len() / 8).clamp(8192, 60000);
    let next = usn::read_changes(&vol, from_usn, info.journal_id, &mut |c| {
        if c.frn & 0xffff_ffff_ffff == 5 {
            return;
        }
        if changed.len() <= budget {
            // A final CLOSE must not mask a deletion. Reuse of the
            // record slot gives the new file a different sequence/FRN.
            let deleted = changed.entry(c.frn).or_insert(false);
            *deleted |= c.kind == usn::ChangeKind::Delete;
        }
    })
    .ok()?;
    if changed.len() > budget || next < info.next_usn {
        return None;
    }
    let cursor = u64::try_from(next).ok()?;
    if changed.is_empty() {
        return Some((Vec::new(), cursor));
    }
    let reader = MftRecords::open_volume(vol).ok()?;
    let mut updates = Vec::with_capacity(changed.len());
    for (frn, deleted) in changed {
        if deleted {
            updates.push(Change::Remove { frn });
            remove_old_aliases(snap, frn, 0, &mut updates);
        } else {
            refresh_mft_record(&reader, snap, frn, &mut updates)?;
        }
    }
    Some((updates, cursor))
}

#[cfg(windows)]
fn remove_old_aliases(snap: &Snapshot, frn: u64, mut count: usize, out: &mut Vec<Change>) {
    while let Some(id) = fastfind_platform::mft_record::link_key(frn, count) {
        if snap.table.node_for_frn(id).is_none() {
            break;
        }
        out.push(Change::Remove { frn: id });
        count += 1;
    }
}

/// USN and path notifications both describe a single event. Reconcile
/// all names against the same final record, including a promoted alias
/// when the previous primary name has been removed.
#[cfg(windows)]
fn refresh_mft_record(
    reader: &fastfind_platform::windows::MftRecords,
    snap: &Snapshot,
    frn: u64,
    out: &mut Vec<Change>,
) -> Option<()> {
    use fastfind_platform::mft_record::{additional_links, link_key, parse_full};
    let mut bytes = reader.record_at(frn).ok()??;
    let mut name = String::new();
    let record = parse_full(&mut bytes, &mut name)?;
    if !record.meta.in_use || u64::from(record.sequence) != frn >> 48 {
        out.push(Change::Remove { frn });
        remove_old_aliases(snap, frn, 0, out);
        return Some(());
    }
    let meta = record.meta;
    let links = additional_links(&bytes, &record, &name);
    remove_old_aliases(snap, frn, links.len(), out);
    for (idx, (parent_frn, alias)) in links.into_iter().enumerate() {
        out.push(Change::Upsert {
            frn: link_key(frn, idx)?,
            parent_frn,
            name: alias,
            size: meta.size,
            mtime: meta.mtime,
            ctime: meta.ctime,
            attrs: meta.attrs,
        });
    }
    out.push(Change::Upsert {
        frn,
        parent_frn: record.parent_frn,
        name,
        size: if meta.is_dir { SIZE_UNKNOWN } else { meta.size },
        mtime: meta.mtime,
        ctime: meta.ctime,
        attrs: meta.attrs,
    });
    Some(())
}

/// How long a replay may take before we give up and walk.
///
/// A full walk of this tree is ~16 s; five seconds of replay is a clear win and
/// anything longer is a backlog the walk would have handled. Timing out costs
/// one slow start, not a permanent one: the checkpoint still advances (see
/// `Replayed::marker`), so the next start replays from "now" and finds nothing.
#[cfg(target_os = "macos")]
const REPLAY_BUDGET: Duration = Duration::from_secs(5);

/// The checkpoint keeps the journal position in an `i64` (the USN is signed);
/// FSEvents ids are `u64`. Clamp instead of wrapping: a wrapped id would turn a
/// huge marker into a tiny one and replay the entire journal.
fn marker_to_i64(id: u64) -> i64 {
    i64::try_from(id).unwrap_or(i64::MAX)
}

#[cfg(target_os = "macos")]
fn marker_from_i64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// What a FSEvents replay came back with.
#[cfg(target_os = "macos")]
struct Replayed {
    /// `Some` when the journal answered the question, `None` when the caller
    /// has to walk instead.
    changes: Option<Vec<Change>>,
    /// Where the next replay starts. Always set — see `fsevents_catch_up`.
    marker: u64,
}

/// Replay FSEvents from the last checkpoint.
///
/// The contract matches `usn_catch_up`: `changes: None` means "no answer", not
/// "nothing changed". FSEvents can say a replay is incomplete
/// (`MustScanSubDirs` and friends), and when it does the honest reading is that
/// we know nothing about that window — so the caller walks.
#[cfg(target_os = "macos")]
fn fsevents_catch_up(
    root: &Path,
    dir: &Path,
    snap: &Snapshot,
    excludes: &fastfind_platform::Excludes,
) -> Replayed {
    use fastfind_platform::fsevents;

    // Taken before anything else, and kept whatever happens next. If the replay
    // turns out to be unusable we walk, and the walk covers everything up to
    // *now* — so the id to save is this one, from before the walk. Saving a
    // later id would skip whatever changed while the walk ran; saving none
    // would make a machine that cannot finish a big backlog inside the budget
    // replay that same backlog on every single start.
    let marker = fsevents::current_event_id();

    let cp = match Checkpoint::load(&native_dir(dir).join("checkpoint.bin")) {
        Ok(cp) => cp,
        Err(e) => {
            eprintln!("no checkpoint to replay from ({e}); walking instead");
            return Replayed {
                changes: None,
                marker,
            };
        }
    };

    let since = marker_from_i64(cp.last_usn);
    let started = Instant::now();
    let replay = fsevents::replay(root, since, REPLAY_BUDGET);
    if let Some(why) = replay.untrusted {
        // Say why. "full rescan" on its own is indistinguishable from a corrupt
        // snapshot, a missing volume and a genuinely busy disk.
        eprintln!(
            "the change journal cannot be replayed from id {since} ({why}); \
             walking the tree instead, after {:.1?}",
            started.elapsed()
        );
        return Replayed {
            changes: None,
            marker,
        };
    }

    let changes = reconcile_against(snap, root, &replay.paths, excludes);
    if std::env::var_os("FF_DEBUG_RESUME").is_some() {
        // `events` is before de-duplication and `paths` after: reporting only
        // the change count would make "the journal had nothing to say" and "the
        // journal had plenty to say, all of it about files we already knew"
        // look identical.
        eprintln!(
            "  replayed ids {since}..{} · {} event(s), {} path(s), {} change(s), {:.1?}",
            replay.last_event_id,
            replay.events,
            replay.paths.len(),
            changes.len(),
            started.elapsed()
        );
    }
    Replayed {
        changes: Some(changes),
        // The highest id actually delivered. `FSEventStreamGetLatestEventId`
        // would be later — it has already seen events this replay has not
        // handed over — and saving that would skip them forever.
        marker: replay.last_event_id,
    }
}

fn cmd_catchup(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let target = args.pos.first().cloned().unwrap_or_else(|| ".".to_string());
    let root = std::fs::canonicalize(&target).unwrap_or_else(|_| PathBuf::from(&target));
    let db = args.db_dir();
    let Some(lock) = lock_volume(&volume_dir(&db, &root)) else {
        return 1;
    };
    match resume_index(&root, &db, args.has("deep"), &lock) {
        Some(r) => {
            println!("{}", r.describe());
            if args.has("timings") {
                println!("{}", r.timings());
            }
            if r.changes > 0 && !r.rebuilt {
                println!(
                    "  applied {} change(s): {} insert/update, {} removal",
                    num(r.changes as u64),
                    num(r.upserts as u64),
                    num(r.removes as u64)
                );
            }
            0
        }
        None => 1,
    }
}

fn cmd_search(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    if args.pos.is_empty() {
        eprintln!("search: missing <query>");
        return 2;
    }
    let query = args.pos.join(" ");
    let limit: usize = args
        .flag("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_LIMIT);
    let offset: usize = args
        .flag("offset")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mode = match args.flag("mode") {
        Some(m) => match SearchMode::parse(m) {
            Some(m) => m,
            None => {
                eprintln!("search: unknown mode {m:?} (filename|fulltext|combined)");
                return 2;
            }
        },
        None => SearchMode::Filename,
    };
    let sort = match args.flag("sort") {
        Some(s) => {
            match fastfind_app::Sort::parse(s) {
                Some(sort) if mode == SearchMode::Filename => Some(sort),
                _ => {
                    eprintln!("search: --sort requires filename mode and name|path|ext|size|modified[:desc]");
                    return 2;
                }
            }
        }
        None => None,
    };
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));

    // Kept as strings as well as parsed: the daemon parses them itself, so the
    // filter syntax has exactly one implementation and one meaning.
    let raw_filters: Vec<String> = args
        .flags
        .iter()
        .filter(|(k, _)| k == "filter")
        .map(|(_, v)| v.clone())
        .collect();

    // A warm index answers in ~60 us; loading one costs ~17 ms. Try the daemon
    // first, and fall back to a one-shot load so the tool still works when
    // nothing is serving.
    //
    // The daemon's endpoint is the *database*: it serves every volume indexed
    // under it, and `--volume` therefore only selects which index the one-shot
    // fallback loads.
    if !args.has("no-daemon") {
        let ireq = ipc::Request {
            query: query.clone(),
            mode,
            limit,
            offset,
            filters: raw_filters.clone(),
            sort,
            snippets: args.has("snippets"),
        };
        match ipc::query(&db, &ireq) {
            Ok(reply) if reply.ok => {
                // Same reasoning as `doctor`, on the path people actually use:
                // a query answered by an older binary is not the result this
                // binary would have produced. One line, on stderr, so `--json`
                // on stdout stays parseable.
                if let ipc::BuildState::Stale { daemon, .. } =
                    ipc::compare_builds(reply.build.as_ref(), ipc::Build::of_current_exe().as_ref())
                {
                    eprintln!(
                        "note: the daemon is running an older build ({}); \
                         restart it to search with this one",
                        fmt_build(&daemon)
                    );
                }
                if let Some(resp) = reply.response {
                    render(&resp, None, &args);
                    return 0;
                }
            }
            Ok(reply) => {
                eprintln!(
                    "search: {}",
                    reply.error.unwrap_or_else(|| "daemon error".into())
                );
                return 1;
            }
            // No daemon: the normal case for a cold CLI. Silent by design.
            Err(ipc::ClientError::NotRunning) => {}
            Err(e) => eprintln!("note: daemon unusable ({e}); searching from disk"),
        }
    }

    let snap_path = native_dir(&dir).join("snapshot.bin");
    let load_started = Instant::now();
    let snap = match load_snapshot(&dir) {
        Ok((s, _)) => s,
        Err(e) => {
            eprintln!(
                "no usable index at {}\n  {e}\n  run: fastfind index <path>",
                snap_path.display()
            );
            return 1;
        }
    };
    let load_us = load_started.elapsed().as_micros();

    let now = now_unix();
    let mut req = SearchRequest::new(query)
        .mode(mode)
        .limit(limit)
        .offset(offset);
    req.sort = sort;
    for v in &raw_filters {
        match SearchFilter::parse(v, now) {
            Some(f) => req.filters.push(f),
            None => {
                eprintln!("search: bad filter {v:?} (ext:|path:|size:|modified:|type:|is:)");
                return 2;
            }
        }
    }
    req.snippets = args.has("snippets");

    // Only open the content engine when it exists. Opening it creates the
    // directory and the volume marker, which a read-only search must not do —
    // and it used to take Tantivy's exclusive writer lock, which meant a search
    // could not run while `content` was indexing and `content` could not run
    // while a search was.
    let has_content = content_dir(&dir).join("tantivy").join("meta.json").exists();
    let engine = if mode != SearchMode::Filename && has_content {
        match ContentEngine::open_read_only(content_dir(&dir), snap.volume_id) {
            Ok(c) => Engine::with_content(snap, c),
            Err(e) => {
                eprintln!("search: content index unusable: {e}");
                return 1;
            }
        }
    } else {
        Engine::new(snap)
    };

    let mut prefix = req.clone();
    prefix.offset = 0;
    prefix.limit = req.offset.saturating_add(req.limit);
    let mut resp = engine.search(&prefix);
    fastfind_app::content_search::merge(&db, &req, &mut resp);
    resp.results = resp
        .results
        .into_iter()
        .skip(req.offset)
        .take(req.limit)
        .collect();
    // The daemon sets this per volume; a one-shot load answers for exactly one,
    // so the same one `stat` does it here. Without this the flag would be true
    // only when a daemon was up, which is the difference between "works" and
    // "works when you happen to be running the app".
    if let Some(root) = read_root(&dir) {
        let missing = !root.exists();
        for row in &mut resp.results {
            row.volume_missing = missing;
        }
    }
    render(&resp, Some(load_us), &args);
    0
}

/// Print a response. `load` is `None` when the rows came from a daemon, which
/// is a different story worth telling in the footer.
fn render(resp: &SearchResponse, load_us: Option<u128>, args: &Args) {
    if args.has("json") {
        print_json(resp, load_us);
        return;
    }
    for r in &resp.results {
        let mut size = r.size.unwrap_or(SIZE_UNKNOWN);
        let mut mtime = r.modified_at.unwrap_or(TIME_UNKNOWN);
        // Phase 0 bridge for the metadata gap: stat only the rows we show.
        if args.has("stat") && size == SIZE_UNKNOWN {
            if let Ok(md) = std::fs::metadata(&r.path) {
                size = if md.is_dir() { SIZE_UNKNOWN } else { md.len() };
                mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(TIME_UNKNOWN);
            }
        }
        let tag = match (
            r.matched.contains(&MatchedField::Name),
            r.matched.contains(&MatchedField::Content),
        ) {
            (true, true) => "name+text",
            (false, true) => "text",
            _ => "name",
        };
        println!(
            "{:>10}  {:>16}  {:>9}  {}",
            size_label(size),
            fmt_time(mtime),
            tag,
            r.path
        );
        if let Some(s) = &r.snippet {
            println!("{:>40}{}", "", s);
        }
    }
    for w in &resp.warnings {
        eprintln!("note: {w}");
    }
    // Rows whose volume is not mounted. A note rather than a suffix on each
    // path: the path column is what people copy, and appending to it would make
    // the copy wrong in a way that looks like part of the name.
    let stranded = resp.results.iter().filter(|r| r.volume_missing).count();
    if stranded > 0 {
        eprintln!(
            "note: {stranded} of these are on a volume that is not mounted — the paths cannot be opened"
        );
    }
    let load = match load_us {
        Some(us) => ms(std::time::Duration::from_micros(us as u64)),
        None => "daemon".to_string(),
    };
    // `candidate(s)` is the honest word for a ranked query: the engine produced
    // that many rows and ranked them. For the unranked path the number is the
    // answer — every match — so saying "candidate" there would undersell it and
    // "match(es)" is what the user asked for.
    let counted = if resp.unranked {
        format!("{} match(es) · unranked", num(resp.candidates as u64))
    } else {
        format!("{} candidate(s)", num(resp.candidates as u64))
    };
    eprintln!(
        "\n{} hit(s) · {} · mode {} · search {} · load {}",
        resp.results.len(),
        counted,
        resp.mode.as_str(),
        us((resp.took_ms * 1000.0) as u128),
        load
    );
}

fn map_serving_postings(live: &LiveIndex, directory: &Path) {
    match live.write(|s| s.index.map_postings_in(directory)) {
        Ok(bytes) => eprintln!("postings: {} mapped", human_bytes(bytes as u64)),
        Err(e) => eprintln!("note: cannot map postings ({e}); continuing with heap storage"),
    }
}

/// Keep the index warm and answer queries over a socket.
///
/// This is `watch` minus the REPL: the same reconciliation loop feeds a
/// `LiveIndex`, and instead of reading queries from stdin it serves them over
/// IPC. The two are deliberately separate commands rather than flags on one,
/// because their lifecycles differ — `watch` is a debugging tool that exits,
/// `serve` is a component that stays up.
/// With no path it serves **every** volume indexed under the database. That is
/// the shape the product needs: one daemon, one socket, one query that does not
/// know which disk the answer is on.

fn cmd_serve(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    // The file is the setting; the flag is the override. Read once at startup
    // and never again, because a daemon that changes its own pacing under a
    // running writer would have to re-arm a timer mid-flight for no benefit —
    // `config` already says "restart the daemon".
    let cfg = Config::load(&db);
    let save_every: u64 = args
        .flag("save-interval")
        .and_then(|s| s.parse().ok())
        .or(cfg.save_interval)
        .unwrap_or(DEFAULT_SAVE_INTERVAL);
    let save_min_changes: usize = args
        .flag("save-min-changes")
        .and_then(|s| s.parse().ok())
        .unwrap_or(SAVE_MIN_CHANGES);
    let idle_exit = args
        .flag("idle-exit")
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .map(std::time::Duration::from_secs);
    let deep = args.has("deep");
    let use_mmap = !args.has("heap");
    // How often a batch of new text files may be handed to `content`. Zero turns
    // it off; the tests use 1 s, which is why it is a flag and not a constant.
    let content_interval: u64 = args
        .flag("content-interval")
        .and_then(|s| s.parse().ok())
        .or(cfg.content_interval)
        .unwrap_or(DEFAULT_CONTENT_INTERVAL);

    // A path means "just this one" — useful for exercising a single volume
    // without waiting for the others to resume. No path means all of them.
    let roots: Vec<PathBuf> = match args.pos.first() {
        Some(t) => vec![std::fs::canonicalize(t).unwrap_or_else(|_| PathBuf::from(t))],
        None => {
            let found = indexed_volumes(&db);
            if found.is_empty() {
                eprintln!(
                    "serve: nothing indexed in {}\n  run: fastfind index --all --db {}",
                    db.display(),
                    db.display()
                );
                return 1;
            }
            found.into_iter().map(|(_, root)| root).collect()
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));
    let mut volumes = Vec::with_capacity(roots.len());
    let mut writers = Vec::with_capacity(roots.len());
    // Held until this function returns, which is what makes "the daemon is
    // running" and "the index is locked" the same fact.
    let mut locks = Vec::with_capacity(roots.len());
    let mut total_nodes = 0usize;

    for root in &roots {
        let dir = volume_dir(&db, root);
        let snap_path = native_dir(&dir).join("snapshot.bin");

        // Before resuming, because resuming writes: a catch-up that ran first
        // and only then discovered the lock would have already overwritten the
        // file the other process was about to read.
        let lock = match VolumeLock::acquire(&native_dir(&dir)) {
            Ok(l) => l,
            Err(e) => {
                // A second `serve` on the same database is not an error — the
                // first one is answering. Say that, rather than the lock text,
                // because it is the message a user who double-clicked expects.
                if ipc::probe(&ipc::endpoint(&db)).is_ok() {
                    println!(
                        "a daemon is already serving {} — nothing to do",
                        db.display()
                    );
                    return 0;
                }
                eprintln!("{e}");
                return 1;
            }
        };

        let lock = Arc::new(lock);
        locks.push(Arc::clone(&lock));
        // A disconnected root must not prevent the other volumes from
        // starting. Replay the local log without touching the missing tree
        // or advancing its journal checkpoint.
        let cached = load_snapshot_stats(&dir)
            .ok()
            .filter(|(snapshot, _, _)| snapshot.describes(root.to_string_lossy().as_bytes()));
        let mut resume_in_background = false;
        let (live, connected, publish_first, touched) = if let Some((snapshot, _, _)) = cached {
            resume_in_background = root.exists();
            eprintln!(
                "cached index loaded for {} — checking changes in background",
                root.display()
            );
            (Arc::new(LiveIndex::new(snapshot)), None, false, Vec::new())
        } else if !root.exists() {
            eprintln!("cannot load offline index for {}", root.display());
            return 1;
        } else {
            // Queue events before starting the scan, including events that
            // arrive after a directory was scanned but before IPC is ready.
            let watcher = fastfind_platform::watch::watch(root)
                .map_err(|e| {
                    eprintln!("note: cannot watch {} ({e}); will retry", root.display());
                })
                .ok();
            let Some(resumed) = resume_index(root, &db, deep, &lock) else {
                return 1;
            };
            if args.has("timings") {
                println!("{}", resumed.timings());
            }
            (
                resumed.live,
                watcher.map(|w| (w, resumed.delta)),
                resumed.replay_rebuilt,
                resumed.touched,
            )
        };
        if use_mmap {
            map_serving_postings(&live, &native_dir(&dir));
        }
        let nodes = live.node_count();
        total_nodes += nodes;

        // The content index is optional: a daemon without one still answers
        // filename queries, and says so when asked for fulltext.
        let content = if content_dir(&dir).join("tantivy").join("meta.json").exists() {
            let volume = live.read(|s| s.volume_id);
            // Read-only: the daemon never indexes content, and a writer here is
            // an exclusive lock held from startup to exit — which is why
            // `fastfind content` could not run while the app was up.
            match ContentEngine::open_read_only(content_dir(&dir), volume) {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!(
                        "note: content index for {} unusable ({e}); filename search only",
                        root.display()
                    );
                    None
                }
            }
        } else {
            None
        };

        println!(
            "serving {}  ({} nodes{}, {} mapped)",
            root.display(),
            num(nodes as u64),
            if content.is_some() { ", fulltext" } else { "" },
            human_bytes(live.read(|s| s.index.mapped_postings_bytes()) as u64)
        );

        writers.push(spawn_writer(
            root,
            &live,
            snap_path,
            connected,
            lock,
            shutdown.clone(),
            save_every,
            save_min_changes,
            &db,
            content_interval,
            // A replay that rebuilt the layout has already paid the 2.09 s; the
            // record that caused it is still in the log, so publish the result
            // before the next reader pays it again.
            publish_first,
            // What the catch-up found: the content index has no journal, so
            // this list is the only way it learns about the downtime.
            touched,
            use_mmap,
            resume_in_background.then_some((deep, args.has("timings"))),
        ));
        volumes.push(ipc::Volume {
            live,
            content,
            root: root.to_path_buf(),
        });
    }

    // The endpoint is the database, not a volume directory. A client that had
    // to know which volume holds the answer would be a client that has already
    // found it.
    let ep = ipc::endpoint(&db);
    // "listening", not "socket": the transport is a unix socket on unix and a
    // named pipe on Windows, and this line is the first thing a user sees.
    println!(
        "listening  {}  ({} volume(s), {} nodes)",
        ep.display(),
        volumes.len(),
        num(total_nodes as u64)
    );
    let _ = std::io::stdout().flush();

    let result = ipc::serve_volumes(
        volumes,
        &db,
        ipc::ServeOptions {
            idle_exit,
            on_exit: None,
        },
    );
    shutdown.store(true, Ordering::Relaxed);
    for w in writers {
        let _ = w.join();
    }
    match result {
        Ok(()) => 0,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            eprintln!(
                "a daemon is already serving {} — nothing to do",
                db.display()
            );
            0
        }
        Err(e) => {
            eprintln!("serve: {e}");
            1
        }
    }
}

/// Rewrite the baseline once the change log holds this many records.
///
/// This is a *replay* budget, not a write budget: a start pays for every record
/// in the log. Measured on the real 3.09M-node index, a full 60k-record log
/// costs 1.9 ms to decode and 12.8 ms to apply — end to end, `search
/// --no-daemon` goes from 169 ms to 185 ms. Raising it makes rewrites rarer and
/// starts slower; a rewrite is one 296 MB file either way, so the ratio is the
/// only thing that moves.
const DELTA_MAX_CHANGES: usize = 60_000;

/// And once it holds this many bytes, in case the records are long names.
///
/// 60k records of ordinary names are ~4 MB, so the two gates usually fire
/// together; the byte gate is what bounds the file when they are not.
const DELTA_MAX_BYTES: u64 = 4 << 20;

/// `--save-min-changes`: force a baseline rewrite after this many changes.
///
/// Zero by default, which means the size budget above is the only gate. It
/// exists for tests that assert what the daemon wrote to the snapshot: the
/// production gate is designed to *not* write, so without an override those
/// tests would have to generate 130k changes to see a save.
const SAVE_MIN_CHANGES: usize = 0;

/// The shortest gap between two rewrites that the cap asked for.
///
/// The cap says *when* a rewrite is owed; this says how often it can be paid.
/// A burst that crosses the cap twice in ten seconds must not rewrite 289 MB
/// twice, so the cap buys a minute, not an exemption.
const CAP_SAVE_GAP: Duration = Duration::from_secs(60);

/// Whether this turn of the writer loop should publish the baseline.
///
/// Two conditions, and they are not the same kind of thing.
///
/// `over` is the budget: the log has grown past what a start can afford to
/// replay, so a rewrite is *owed*. Below it, nothing is written however long the
/// log sits there — replaying 100 records is cheaper than rewriting 289 MB, and
/// that is the whole reason the change log exists.
///
/// `save_every` then debounces the payment, and it used to be the only answer
/// for both cases. That is how this machine came to hold 78,340 records in a
/// 60,000-record log: one `cargo build` writes thousands of files in a minute,
/// the gate only looked every five, and a cap that was crossed at t=0 was paid
/// for at t=300 with whatever had accumulated by then. The overshoot was cheap
/// (replay is flat at ~0.4 µs a record — 0.21 s for 78,340 against 0.18 s for
/// 173) but a bound a burst can exceed by 30% is not a bound, and the number in
/// `doctor` then needs an explanation it should not need.
///
/// So the cap gets its own floor, and it is shorter: a minute, not the
/// interval. Still a floor — a burst that crosses the cap twice in ten seconds
/// must not rewrite 289 MB twice.
fn save_due(
    changes: usize,
    bytes: u64,
    min_changes: usize,
    since_last: Duration,
    save_every: u64,
) -> bool {
    let cap_hit = changes >= DELTA_MAX_CHANGES || bytes >= DELTA_MAX_BYTES;
    let over = cap_hit || (min_changes > 0 && changes >= min_changes);
    (over && since_last >= Duration::from_secs(save_every.max(1)))
        || (cap_hit && since_last >= CAP_SAVE_GAP)
}

/// Follow one volume's filesystem and persist its snapshot periodically.
///
/// One of these per volume: a watcher is bound to a single root, and a save is
/// one volume's snapshot to one path.
fn spawn_writer(
    root: &Path,
    live: &Arc<fastfind_core::LiveIndex>,
    snap_path: PathBuf,
    mut connected: Option<(fastfind_platform::watch::Watch, DeltaLog)>,
    lock: Arc<VolumeLock>,
    shutdown: Arc<AtomicBool>,
    save_every: u64,
    min_changes: usize,
    db: &Path,
    content_interval: u64,
    publish_first: bool,
    touched: Vec<PathBuf>,
    use_mmap: bool,
    startup_resume: Option<(bool, bool)>,
) -> std::thread::JoinHandle<()> {
    let live = Arc::clone(live);
    let root = root.to_path_buf();
    let db = db.to_path_buf();
    // Watchers are opened before reconciliation, either by the caller for a
    // fresh index or by this worker when starting from a cached snapshot.
    std::thread::spawn(move || {
        let mut publish_first = publish_first;
        let mut touched = touched;
        if let Some((deep, timings)) = startup_resume {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            // Capture events before reconciliation so changes made during
            // catch-up remain queued when the live writer takes over.
            let watcher = fastfind_platform::watch::watch(&root)
                .map_err(|e| eprintln!("note: cannot watch {} ({e}); will retry", root.display()))
                .ok();
            if let Some(resumed) = resume_index(&root, &db, deep, &lock) {
                if timings {
                    println!("{}", resumed.timings());
                }
                publish_first = resumed.replay_rebuilt;
                touched = resumed.touched;
                // Build and reconcile off the query lock. Only the complete
                // snapshot swap holds it, so cached searches stay responsive.
                live.write(|snapshot| {
                    resumed.live.write(|fresh| std::mem::swap(snapshot, fresh));
                });
                if use_mmap {
                    map_serving_postings(&live, snap_path.parent().expect("snapshot directory"));
                }
                connected = watcher.map(|watcher| (watcher, resumed.delta));
                eprintln!("startup changes applied for {}", root.display());
            } else {
                eprintln!(
                    "startup catch-up failed for {}; keeping cached search and retrying",
                    root.display()
                );
            }
        }
        let mut last_save = Instant::now();
        let mut log_broken = false;
        // Set by a batch that rebuilt the layout, or by a replay that did:
        // cleared by the save that publishes it. See the comment where the
        // batch case is set.
        let mut publish_now = publish_first;
        // The content index is kept current by handing the changed text
        // files to a `content` child, not by indexing them here: the daemon
        // holds the content index read-only on purpose (that is what lets
        // `fastfind content` run at all while the app is up), so writing to
        // it from this thread would undo E2.
        let mut content = ContentFollower::new(&db, &root, content_interval, &touched);
        // Read once, outside the loop. Re-reading per batch would print the
        // exclusion list on every write in the tree, and the file cannot
        // change without a restart anyway — `config` is not on the hot path.
        let excludes = configured_excludes(&db);
        // The write here is two very different things, and the gate is
        // about the second one. Appending a batch to the change log costs
        // bytes proportional to the batch — that happens every time. The
        // 296 MB rewrite of `snapshot.bin` is what the budget below rations:
        // it buys nothing until the log is long enough that replaying it at
        // startup would be slower than rewriting it now.
        let mut next_probe = Instant::now();
        let mut next_retry = Instant::now();
        while !shutdown.load(Ordering::Relaxed) {
            let Some((watcher, log)) = connected.as_mut() else {
                // No open append handle during a rescan: the new
                // baseline will replace the previous log.
                std::thread::sleep(Duration::from_millis(200));
                if Instant::now() < next_retry {
                    continue;
                }
                next_retry = Instant::now() + Duration::from_secs(1);
                if !root
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_dir() && !m.is_symlink())
                    || std::fs::read_dir(&root).is_err()
                {
                    continue;
                }
                let Ok(w) = fastfind_platform::watch::watch(&root) else {
                    next_retry = Instant::now() + Duration::from_secs(10);
                    continue;
                };
                // A disk may have been changed by a different OS.
                // Rebuild off the query lock, then swap complete trees.
                let Some(snapshot) = build_index(&root, &db, true, false, &lock) else {
                    next_retry = Instant::now() + Duration::from_secs(10);
                    continue;
                };
                let directory = snap_path.parent().expect("snapshot directory");
                let Ok(delta) = DeltaLog::open(&directory.join("delta.bin")) else {
                    eprintln!("cannot reopen log for {}", root.display());
                    next_retry = Instant::now() + Duration::from_secs(10);
                    continue;
                };
                let old = live.write(|s| std::mem::replace(s, snapshot));
                drop(old);
                if use_mmap {
                    map_serving_postings(&live, directory);
                }
                connected = Some((w, delta));
                publish_now = false;
                log_broken = false;
                last_save = Instant::now();
                eprintln!("watching {} again", root.display());
                continue;
            };
            let batch = watcher.recv_batch(
                Some(Duration::from_millis(200)),
                Duration::from_millis(120),
                Duration::from_millis(400),
            );
            if batch.is_some() || Instant::now() >= next_probe {
                next_probe = Instant::now() + Duration::from_secs(1);
                if !root.is_dir() {
                    // Never interpret a whole volume disappearing as a
                    // batch of user deletions. Keep the searchable snapshot.
                    connected = None;
                    continue;
                }
            }
            if let Some(paths) = batch {
                // Before `reconcile_batch`, which borrows them: the follower
                // only wants the names, and a path that has already been
                // deleted by the time the child reads it is skipped there.
                content.note(&paths);
                let changes = reconcile_batch(&live, &root, &paths, &excludes);
                if !changes.is_empty() {
                    let stats = live.apply(&changes);
                    // A batch that forced a rebuild is the one case where
                    // the log is worse than useless. The layout changed (a
                    // directory moved, or the delta outgrew the table), so
                    // every reader that replays this record pays the same
                    // rebuild again — 2.09 s at 3.07M nodes, measured, for
                    // each start. The writer has already paid it. Publishing
                    // the baseline here is what makes it a one-time cost.
                    //
                    // The gate below is about *ordinary* changes, which the
                    // log carries at a few hundred bytes each; it is not the
                    // right question for a batch that already rewrote the
                    // layout in memory. Without this, the baseline on disk
                    // stays stale until 60,000 changes accumulate, and every
                    // cold start in between re-pays a rebuild nobody needed
                    // it to.
                    if stats.rebuilt {
                        publish_now = true;
                        if use_mmap {
                            map_serving_postings(
                                &live,
                                snap_path.parent().expect("snapshot directory"),
                            );
                        }
                    }
                    // After `apply`, not before: a record that reached the
                    // log but not the table would be replayed by the next
                    // start, so the order only decides whether a crash
                    // loses the record or merely repeats it.
                    if let Err(e) = log.append(&changes) {
                        if !log_broken {
                            eprintln!(
                                    "cannot append to the change log ({e}); changes are in memory and in the journal only"
                                );
                            log_broken = true;
                        }
                    }
                }
            }
            // Runs on every turn of the loop, not only after a batch: the
            // point of the interval is that a single file saved now becomes
            // searchable shortly after, and the loop is already awake every
            // 200 ms waiting for the next one.
            content.tick();
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            // `publish_now` ignores the interval on purpose: it is not about
            // volume, it is about a layout the log cannot represent.
            let due = save_due(
                log.changes(),
                log.bytes(),
                min_changes,
                last_save.elapsed(),
                save_every,
            );
            if publish_now || due {
                match live.save(&snap_path) {
                    // Only after the baseline is renamed into place: the
                    // log is what covers the window between the two, and
                    // clearing it first would leave neither.
                    Ok(()) => {
                        if let Err(e) = log.clear() {
                            eprintln!("cannot truncate the change log: {e}");
                        }
                        publish_now = false;
                    }
                    Err(e) => eprintln!("save failed: {e}"),
                }
                last_save = Instant::now();
            }
        }
        // No rewrite on shutdown. The log already holds every applied
        // batch, so a clean exit costs nothing and an unclean one replays
        // at most the budget. Writing 296 MB to say goodbye is the thing
        // this file exists to stop doing.
    })
}

/// Keeps the content index current by handing changed text files to `content`.
///
/// The daemon cannot do this itself: it opens the content index read-only, and
/// that is the whole reason `fastfind content` works while the app is running.
/// So the work goes to a child process — one spawn per interval at most, never
/// two at once — and the list travels through a file rather than argv, because
/// Windows caps a command line at 32 KB and a batch of a thousand paths is
/// longer than that.
///
/// Failures are reported once and then the follower stops trying. A daemon that
/// spawns a failing child every thirty seconds for a day is worse than one that
/// says "this is not going to work" and keeps serving.
struct ContentFollower {
    /// `None` when there is nothing to follow: no content index, or the feature
    /// was turned off with `--content-interval 0`.
    state: Option<FollowerState>,
    pending: Vec<PathBuf>,
}

struct FollowerState {
    root: PathBuf,
    db: PathBuf,
    /// The volume's content directory — where `doctor` looks for the status
    /// files, and where `content` writes them. Not the volume directory: the
    /// work list and the pass log live one level up, and mixing the two is how
    /// a status file ends up somewhere nobody reads.
    cdir: PathBuf,
    /// The list handed to the last child. Rewritten before each spawn.
    list: PathBuf,
    /// Where that child's stderr went; kept so a failure has something to point
    /// at.
    log: PathBuf,
    interval: Duration,
    last: Instant,
    child: Option<std::process::Child>,
    /// The paths the running child was given. Kept so a pass that loses the
    /// writer lock — a user running `content` at the same moment — puts them
    /// back instead of dropping them: the other pass may not have covered them.
    in_flight: Vec<PathBuf>,
    /// How many intervals in a row the child came back saying the files were
    /// not in the index yet. Bounded so a path this index will never have
    /// cannot keep the queue busy forever.
    attempts: u32,
    gave_up: bool,
}

impl Drop for FollowerState {
    fn drop(&mut self) {
        // Let an already-started content pass release its writer lock before
        // a settings rebuild or service restart can launch another pass.
        if let Some(child) = self.child.as_mut() {
            let _ = child.wait();
        }
    }
}

impl ContentFollower {
    ///
    /// `initial` is the catch-up's work list: files that changed while the
    /// daemon was down. It seeds `pending` *and* makes the first pass due
    /// immediately — waiting a full interval would leave the content index
    /// stale for exactly as long as it was already stale, which is the state
    /// this parameter exists to end.
    fn new(db: &Path, root: &Path, interval_secs: u64, initial: &[PathBuf]) -> Self {
        let dir = volume_dir(db, root);
        // The index is optional: a machine that never ran `content` has nothing
        // to keep fresh, and creating the index here would be the daemon
        // deciding to index content for someone who did not ask.
        let has_index = content_dir(&dir).join("tantivy").join("meta.json").exists();
        let state = (interval_secs > 0 && has_index).then(|| FollowerState {
            root: root.to_path_buf(),
            db: db.to_path_buf(),
            cdir: content_dir(&dir),
            list: dir.join("content-pending.txt"),
            log: dir.join("content-pass.log"),
            interval: Duration::from_secs(interval_secs),
            // The first pass waits a full interval: startup is not the moment to
            // spawn a second process that loads a 280 MB snapshot. Unless there
            // is a work list, in which case the wait is already over.
            last: if initial.is_empty() {
                Instant::now()
            } else {
                Instant::now()
                    .checked_sub(Duration::from_secs(interval_secs))
                    .unwrap_or_else(Instant::now)
            },
            child: None,
            in_flight: Vec::new(),
            attempts: 0,
            gave_up: false,
        });
        let mut this = Self {
            state,
            pending: Vec::new(),
        };
        this.note(initial);
        this
    }

    /// Remember the text files a batch touched.
    ///
    /// A directory is not remembered: `content` resolves a path to a subtree, so
    /// remembering the parent of a changed file would re-check every sibling on
    /// each batch — and the child already gets the file itself.
    fn note(&mut self, paths: &[PathBuf]) {
        if self.state.is_none() {
            return;
        }
        for p in paths {
            let ext = fastfind_content::extract::ext_of(p);
            if fastfind_content::extract::is_text_ext(&ext) {
                self.pending.push(p.clone());
            }
        }
    }

    /// Spawn a pass if one is due, or reap the last one.
    fn tick(&mut self) {
        let Some(st) = self.state.as_mut() else {
            return;
        };
        if let Some(child) = st.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        st.in_flight.clear();
                        st.attempts = 0;
                        // The latch comes off here and only here: a manual
                        // `content` can fix the staleness but not the follower,
                        // and a problem cleared by someone else's success is a
                        // problem that reappears with no explanation.
                        status::Problem::clear(&st.cdir);
                    } else if status.code() == Some(CONTENT_NOT_YET) {
                        // The child ran, read the list, and found the files on
                        // disk but not in the snapshot it loaded: it started
                        // inside the window between a change reaching the log
                        // and the baseline catching up. Nothing is wrong and
                        // nothing was indexed, so the paths go back in the
                        // queue rather than being reported as a failure.
                        //
                        // Bounded, because "not in the index" is also what a
                        // path outside the tree says, and that never resolves.
                        // A minute and a half of intervals is enough for a
                        // race; after that the next change to the file queues
                        // it again anyway.
                        if st.attempts < CONTENT_NOT_YET_ATTEMPTS {
                            st.attempts += 1;
                            self.pending.append(&mut st.in_flight);
                        } else {
                            eprintln!(
                                "note: {} path(s) stayed outside the index; dropping them",
                                st.in_flight.len()
                            );
                            // Visible to `doctor` too. The paths are gone from
                            // the queue, so the log line above scrolls away and
                            // the content index is silently incomplete for
                            // those files until they change again.
                            status::Problem::record(
                                &st.cdir,
                                &format!(
                                    "{} path(s) stayed outside the index and were dropped; see {}",
                                    st.in_flight.len(),
                                    st.log.display()
                                ),
                            );
                            st.in_flight.clear();
                            st.attempts = 0;
                        }
                    } else if content_lock_was_busy(&st.log) {
                        // A `content` the user started holds the writer. It is
                        // not a failure and it is not ours to report; the paths
                        // go back in the queue for the next interval.
                        self.pending.append(&mut st.in_flight);
                    } else {
                        eprintln!(
                            "note: the content pass exited {status}; see {}",
                            st.log.display()
                        );
                        // One retry is not worth it if the reason is not a lock:
                        // the same child would fail the same way every interval.
                        // Said in a file as well as on the stream, because the
                        // stream belongs to whoever started `serve` and may not
                        // be attached to anything.
                        status::Problem::record(
                            &st.cdir,
                            &format!("the content pass exited {status}; see {}", st.log.display()),
                        );
                        st.in_flight.clear();
                        st.gave_up = true;
                    }
                    let _ = std::fs::remove_file(&st.list);
                    st.child = None;
                }
                // Still running: the next tick asks again.
                Ok(None) => return,
                Err(_) => {
                    st.child = None;
                }
            }
        }
        if st.gave_up || self.pending.is_empty() || st.last.elapsed() < st.interval {
            return;
        }
        st.last = Instant::now();
        self.pending.sort();
        self.pending.dedup();
        match spawn_content_pass(st, &self.pending) {
            Ok(child) => {
                // One line, and only when there is something to do: the point of
                // the interval is invisible otherwise, and "the content index
                // keeps itself current" is a claim the log should be able to
                // back up.
                println!(
                    "content: {} changed file(s) to check",
                    num(self.pending.len() as u64)
                );
                st.child = Some(child);
                st.in_flight = std::mem::take(&mut self.pending);
            }
            Err(e) => {
                eprintln!(
                    "note: cannot start a content pass ({e}); the content index will go stale"
                );
                status::Problem::record(
                    &st.cdir,
                    &format!("cannot start a content pass ({e}); the content index will go stale"),
                );
                st.gave_up = true;
                self.pending.clear();
            }
        }
    }
}

/// Did the child lose the writer lock to another `content`?
///
/// Tantivy's message is the only signal available from outside the process, and
/// the alternative — opening the index to find out — would take the very lock
/// this check exists to avoid waiting on.
fn content_lock_was_busy(log: &Path) -> bool {
    std::fs::read_to_string(log)
        .map(|t| t.contains("LockBusy") || t.contains("Failed to acquire index lock"))
        .unwrap_or(false)
}

fn spawn_content_pass(
    st: &mut FollowerState,
    paths: &[PathBuf],
) -> std::io::Result<std::process::Child> {
    let mut text = String::with_capacity(paths.len() * 64);
    for p in paths {
        text.push_str(&p.to_string_lossy());
        text.push('\n');
    }
    std::fs::write(&st.list, text)?;
    let log = std::fs::File::create(&st.log)?;
    // Both streams into the one log, because the interesting answer is often on
    // stdout: a pass whose whole work list turned out to be gone says so there
    // and exits 0, which is indistinguishable from "indexed it all" when stdout
    // goes to the null device. That is the kind of silence this project keeps
    // paying for.
    let also = log.try_clone()?;
    background_command(std::env::current_exe()?)
        .arg("content")
        .arg("--from")
        .arg(&st.list)
        .arg("--volume")
        .arg(&st.root)
        .arg("--db")
        .arg(&st.db)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(also))
        .stderr(std::process::Stdio::from(log))
        .spawn()
}

/// Build the content index for a subtree, using the native index to enumerate
/// files instead of walking the disk again.
/// Text-file candidates in `from..hi` that a pass stopped by `--limit` never
/// reached.
///
/// Deliberately shares the pass's rules (deleted nodes, noise directories,
/// text extensions) so the two numbers add up: `considered + this` is the size
/// of the corpus the user asked about. It reads no file and builds no path.
fn count_unreached_text(snap: &Snapshot, from: u32, hi: u32) -> usize {
    survey_text(snap, from, hi).0
}

/// How much a pass over `from..hi` would read: text files, and their bytes.
///
/// Deliberately shares the pass's rules (deleted nodes, noise directories, text
/// extensions) so the numbers a confirmation quotes are the numbers the pass
/// would act on — a survey that counted `.git` would ask about a corpus three
/// times the size of the one it then reads. Sizes come from the snapshot, so
/// this reads no file; at 3M nodes it costs a few milliseconds.
///
/// Bytes are a floor, not a promise: a file whose size the index does not know
/// contributes nothing, the same way it contributes nothing to the pass's own
/// total.
fn survey_text(snap: &Snapshot, from: u32, hi: u32) -> (usize, u64) {
    let mut n = from;
    let mut count = 0;
    let mut bytes = 0u64;
    while n < hi {
        let i = n as usize;
        if snap.table.is_deleted(n) {
            n += 1;
            continue;
        }
        if is_dir(snap.table.attrs_of(n)) {
            if is_noise_dir(snap.names.get(snap.table.name[i])) {
                n = snap.subtree_end(n);
                continue;
            }
            n += 1;
            continue;
        }
        let name = snap.names.get_str(snap.table.name[i]);
        if fastfind_content::extract::is_text_ext(&fastfind_content::extract::ext_of(Path::new(
            name,
        ))) {
            count += 1;
            let size = snap.table.size.get(i);
            if size != SIZE_UNKNOWN {
                bytes += size;
            }
        }
        n += 1;
    }
    (count, bytes)
}

/// Resolve absolute paths against a snapshot, keeping the ones still in it.
///
/// The second number is how many are gone, which is what the work-list message
/// reports. Separated from `cmd_content` because the answer is needed twice: once
/// to decide whether the layout has to be rebuilt, and once after it, against
/// the renumbered table.
fn resolve_paths(snap: &Snapshot, paths: &[Vec<u8>]) -> (Vec<u32>, usize) {
    let mut found = Vec::with_capacity(paths.len());
    let mut gone = 0usize;
    for p in paths {
        match snap.resolve_path(p) {
            Some(n) => found.push(n),
            None => gone += 1,
        }
    }
    (found, gone)
}

/// The work list named files that exist but are not in the index yet.
///
/// Not a failure — the pass did nothing wrong, it ran before the index caught
/// up — and not a success either, because the caller has to ask again. The
/// follower requeues on this code and gives up after a few attempts, so a
/// genuinely unindexable path (one outside the tree) costs five intervals and
/// one line of output instead of an unbounded loop.
const CONTENT_NOT_YET: i32 = 3;

/// How many intervals the follower retries a pass that answered `CONTENT_NOT_YET`.
///
/// Five intervals at the default thirty seconds is two and a half minutes — far
/// longer than the window this exists to cover, and short enough that a path
/// which will never be in the index stops costing a process spawn each minute.
const CONTENT_NOT_YET_ATTEMPTS: u32 = 5;

fn cmd_content(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    // Read once: the flag decides three things below (the survey, the `\r`
    // chatter, and the progress lines themselves), and a pass that answered
    // differently in two of them would be a pass nobody can watch.
    let progress_flag = args.has("progress");
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = native_dir(&dir).join("snapshot.bin");
    let mut snap = match load_snapshot(&dir) {
        Ok((s, _)) => s,
        Err(e) => {
            eprintln!(
                "no usable index at {}\n  {e}\n  run: fastfind index <path> first",
                snap_path.display()
            );
            return 1;
        }
    };

    // A live index appends every node it inserts after the last layout to the
    // end of the table, outside every subtree range — `Snapshot::delta` is how
    // queries compensate for that. This command slices the table by range, so a
    // **directory** that arrived in the delta would be sliced as `(n, n+1)` and
    // its children skipped: present in the snapshot, findable by name, invisible
    // to content search.
    //
    // It used to rebuild unconditionally, and the price was 2.09 s at 3.07M
    // nodes — not the 110 ms this comment used to claim, which was measured
    // before `NameIndex::build` also had to build the bigram arena. The comment
    // went stale exactly the way the code did not, so the cost was invisible
    // while `content` was a command somebody ran by hand. Round 7 made it a
    // thirty-second loop, and 2.09 s every thirty seconds is a battery bug.
    //
    // What is rebuilt is now decided by what was actually resolved:
    //
    // * a **file** needs no rebuild. `subtree_end` answers `n + 1` for any node
    //   that is not a directory, so the slice is the file and only the file —
    //   the invariant the rebuild exists to restore is about subtrees, and a
    //   file is not one.
    // * the **whole index** needs no rebuild either: `0..len` covers the delta's
    //   tail by definition.
    // * a **directory** does, because that is the one case where the slice
    //   depends on the DFS layout.
    //
    // The work list the daemon writes contains only files (`ContentFollower`
    // skips directories on purpose), so the loop that runs every thirty seconds
    // never reaches the rebuild. `--from` with a directory in it still does, and
    // a human typing `content <dir>` still does — both are rare and both are
    // correct.

    // A snapshot can load and still not be an index of the tree it sits under.
    // An older build wrote one whose root node a mount point had renamed (every
    // volume's root is inode 2, so the entry for `/Volumes/x` matched `/` and
    // overwrote its name), which left every path in it relative to that name —
    // so no absolute path resolved, and `resolve_path` below had no way to say
    // why. Checking the recorded root first turns "your path is wrong" into
    // "this index is wrong", which is the difference between a user re-reading
    // their spelling and a user rebuilding.
    if let Some(root) = read_root(&dir) {
        let recorded = root.to_string_lossy();
        if !snap.describes(recorded.as_bytes()) {
            let actual = snap
                .root_path()
                .map(|r| String::from_utf8_lossy(r).into_owned())
                .unwrap_or_else(|| "?".into());
            eprintln!(
                "content: this is the index for {recorded:?}, but the snapshot inside it \
                 says its root is {actual:?}\n  every path in it is relative to {actual:?}, \
                 so nothing absolute resolves\n  run: fastfind index {}",
                root.display()
            );
            return 2;
        }
    }

    // No default bound. `--limit` used to default to 2,000 and then 50,000, and
    // both were the tool deciding how much of the user's subtree they meant: a
    // pass that stopped at 50,000 said "50,000 covered" about a corpus it had
    // not finished. The subtree is now the bound, and the one target that is
    // not a subtree — the whole index — is asked about below, with the numbers.
    let limit: Option<usize> = match args.flag("limit") {
        None => None,
        Some(s) => match s.parse::<usize>() {
            // `--limit 0` is "no limit", the conventional reading and the only
            // useful one: nobody asks for a pass that indexes zero files.
            Ok(0) => None,
            Ok(n) => Some(n),
            Err(_) => {
                eprintln!("content: --limit wants a number, not {s:?}");
                return 2;
            }
        },
    };
    let mut cfg = ExtractConfig::default();
    if let Some(v) = args.flag("max-bytes").and_then(|s| s.parse().ok()) {
        cfg.max_file_bytes = v;
    }
    if let Some(v) = args.flag("max-text").and_then(|s| s.parse().ok()) {
        cfg.max_text_bytes = v;
    }

    // What to walk. A subtree is a contiguous range after DFS layout, so this is
    // a slice, not a filter — but there can be more than one slice: `--from`
    // reads a work list of paths, which is how the daemon keeps the content
    // index current without re-reading a whole disk.
    //
    // Paths become nodes first and ranges second, because whether the layout has
    // to be rebuilt depends on what was resolved (see the block above). Resolving
    // is `depth` name lookups, so doing it twice costs microseconds — much less
    // than rebuilding an index nobody needed rebuilt.
    let mut wanted: Vec<u32> = Vec::new();
    let mut paths: Vec<Vec<u8>> = Vec::new();
    // Whether each path was on disk when the list was read. A path that is on
    // disk but not in the snapshot is not a deletion — it is the index lagging
    // behind the disk, and this pass must not answer for it.
    let mut on_disk: Vec<bool> = Vec::new();
    // Paths in that state, reported to the caller by exit code. See the constant.
    let mut not_yet = 0usize;
    // Work-list paths that were gone from disk when the list was read. Hoisted
    // out of the branch because the pass report records it too.
    let mut gone = 0usize;
    let mut whole_index = false;
    if let Some(list) = args.flag("from") {
        // A work list, not a question: a path that no longer resolves was
        // deleted between the batch that reported it and this pass, and the
        // right answer is to skip it. The single-path form keeps the loud error,
        // because there the user typed something that does not exist.
        let text = match std::fs::read_to_string(list) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("content: cannot read the work list {list}: {e}");
                return 2;
            }
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // Canonical, because the index records a canonical root: on macOS
            // `$TMPDIR` is `/var/folders/...` and the snapshot says
            // `/private/var/folders/...`, so an un-canonicalised path is a path
            // into a different tree. A path that no longer exists cannot be
            // canonicalised, and is skipped below either way.
            let (abs, disk) = match std::fs::canonicalize(line) {
                Ok(p) => (p, true),
                Err(_) => (PathBuf::from(line), false),
            };
            paths.push(abs.to_string_lossy().into_owned().into_bytes());
            on_disk.push(disk);
        }
        let mut found: Vec<u32> = Vec::with_capacity(paths.len());
        for (p, &disk) in paths.iter().zip(&on_disk) {
            match snap.resolve_path(p) {
                Some(n) => found.push(n),
                // Two very different situations, and they used to share a
                // message. A file that was deleted is done — nothing to index,
                // and saying so is the whole answer. A file that is still on
                // disk but absent from the snapshot is a *timing* problem: the
                // watcher reported it, this pass started, and the baseline it
                // loaded had not caught up yet. Dropping it here is permanent,
                // because the follower treats "nothing to do" as success and
                // never asks again — which is exactly how the Windows test lost
                // a file for 25 seconds and then timed out.
                None if disk => not_yet += 1,
                None => gone += 1,
            }
        }
        if found.is_empty() {
            // Nothing to do is a normal outcome for a work list. Say it and
            // leave: running the collection pass over an empty list would make
            // every quiet minute rewrite the content index's metadata.
            //
            // Recorded before leaving, because it is still a pass: the daemon
            // spawns one every interval, and a status file that only moves when
            // something was indexed would age while passes kept running — which
            // reads as "the follower is dead" to anyone looking at `doctor`.
            status::Pass {
                finished: now_unix(),
                files: paths.len(),
                indexed: 0,
                skipped: 0,
                failed: 0,
                gone,
                trigger: "work-list",
            }
            .write(&content_dir(&dir));
            if not_yet > 0 {
                eprintln!(
                    "content: {} path(s) in {list} are on disk but not in the index yet ({not_yet} not yet, {gone} gone)",
                    num(not_yet as u64)
                );
                for p in paths.iter().take(3) {
                    eprintln!("  not in the index: {}", String::from_utf8_lossy(p));
                }
                if let Some(root) = snap.root_path() {
                    eprintln!("  the index root is: {}", String::from_utf8_lossy(root));
                }
                return CONTENT_NOT_YET;
            }
            eprintln!("content: nothing in {list} is still in the index ({gone} gone)");
            // What was skipped, and against what. Without this the message says
            // "gone" about a file that is right there, and there is no way to
            // tell a stale work list from a path the index spells differently —
            // which is the difference between waiting for the next pass and
            // having found a bug.
            for p in paths.iter().take(3) {
                eprintln!("  not in the index: {}", String::from_utf8_lossy(p));
            }
            if let Some(root) = snap.root_path() {
                eprintln!("  the index root is: {}", String::from_utf8_lossy(root));
            }
            return 0;
        }
        wanted = found;
    } else if let Some(root) = args.pos.first() {
        let abs = std::fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
        paths.push(abs.to_string_lossy().into_owned().into_bytes());
        match snap.resolve_path(&paths[0]) {
            Some(n) => wanted.push(n),
            None => {
                // Naming the root is the whole message: "not inside the indexed
                // tree" is true and useless, and the common case is a path that
                // is inside a *different* index.
                eprintln!(
                    "content: {root} is not inside the indexed tree ({})",
                    snap.root_path()
                        .map(|r| String::from_utf8_lossy(r).into_owned())
                        .unwrap_or_else(|| "?".into())
                );
                return 2;
            }
        }
    } else {
        whole_index = true;
    }

    // A **directory's** slice is the only one that depends on the DFS layout, and
    // that layout is stale exactly when the delta is non-empty: a node inserted
    // after the last rebuild sits at the end of the table, outside every
    // directory's range, so a baseline directory's slice silently misses it.
    //
    // Everything else needs nothing. A file's slice is itself (`subtree_end`
    // answers `n + 1` for anything that is not a directory), and the whole index
    // is `0..len`, which covers the delta's tail by definition. That distinction
    // is the whole of this fix: the work list the daemon writes contains only
    // files, so the pass that runs every thirty seconds never pays for a rebuild
    // it has no use for.
    if !whole_index && !snap.delta.is_empty() && wanted.iter().any(|&n| snap.table.is_dir_node(n)) {
        // Said out loud, because it is two seconds at 3M nodes and the only
        // reason the user sees a pause. Silence here is what let the same
        // rebuild run every thirty seconds unnoticed for a round.
        let started = Instant::now();
        snap.rebuild_index();
        eprintln!(
            "note: rebuilt the index layout to cover a directory target ({:.2?}, {} nodes)",
            started.elapsed(),
            num(snap.table.len() as u64)
        );
        // Renumbered into DFS order: every id above is invalid now.
        let (found, _) = resolve_paths(&snap, &paths);
        wanted = found;
    }

    let mut ranges: Vec<(u32, u32)> = if whole_index {
        vec![(0, snap.table.len() as u32)]
    } else {
        wanted
            .iter()
            .map(|&n| {
                let r = snap.subtree(n);
                (r.start, r.end)
            })
            .collect()
    };
    // A batch of files in one directory arrives as N one-node ranges, and the
    // walk below is cheap per range but not free — merge what overlaps.
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    let ranges = merged;
    // Whether the ranges add up to the entire table. Computed here because two
    // things ask: the confirm question below, and the survey the question is
    // asked with.
    let covers_the_index = ranges.len() == 1 && ranges[0] == (0, snap.table.len() as u32);

    // One survey, two readers. The confirm question needs the number to ask
    // with, and `--progress` needs it as the denominator — and two surveys could
    // disagree, which on a live index they eventually would, because the table
    // is being appended to while this runs. One pass over a contiguous array
    // that opens no file is cheap enough to do whenever either wants it.
    let surveyed: Option<(usize, u64)> =
        if progress_flag || (limit.is_none() && covers_the_index && !args.has("yes")) {
            Some(ranges.iter().fold((0usize, 0u64), |(n, b), &(lo, hi)| {
                let (n2, b2) = survey_text(&snap, lo, hi);
                (n + n2, b + b2)
            }))
        } else {
            None
        };

    // The one target that is not a subtree: the whole index. With no default
    // limit, that pass reads every text file there is, and how many that is is
    // not something a user can guess — `content /` on this machine is over a
    // million files. So the number is measured first (a few milliseconds, no
    // file is opened) and the question is asked with it in hand.
    //
    // Only when there is no `--limit`: a limit is already an answer about how
    // much the user wants, and asking again would be asking them to confirm what
    // they just typed.
    if limit.is_none() && covers_the_index && !args.has("yes") {
        let (files, bytes) =
            surveyed.unwrap_or_else(|| survey_text(&snap, ranges[0].0, ranges[0].1));
        let target = snap
            .root_path()
            .map(|r| String::from_utf8_lossy(r).into_owned())
            .unwrap_or_else(|| "the index".into());
        eprintln!(
            "content: {target} is the whole index — {} text files, {} to read",
            num(files as u64),
            human_bytes(bytes)
        );
        // A pipe is not somebody at a keyboard: reading a line from it would
        // swallow the caller's input and answer "no" on their behalf. State the
        // requirement instead of asking.
        if !std::io::stdin().is_terminal() {
            eprintln!("  a pass with no limit needs an explicit yes: add --yes");
            eprintln!("  or bound it: --limit {}", num(files as u64));
            return 2;
        }
        eprint!("  proceed? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().lock().read_line(&mut answer);
        let answer = answer.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            eprintln!("nothing indexed");
            return 2;
        }
    }

    let mut engine = match ContentEngine::open(content_dir(&dir), snap.volume_id, 64 << 20) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("content: cannot open index: {e}");
            return 1;
        }
    };
    engine.set_extract_config(cfg);

    let started = Instant::now();
    let (mut indexed, mut unchanged, mut skipped, mut failed) = (0usize, 0usize, 0usize, 0usize);
    // Count *text candidates*, not every file visited: with `--limit 2000` a
    // user means "2000 documents", not "2000 entries, most of them in .git".
    let mut considered = 0usize;
    let mut bytes_indexed = 0u64;
    // `--limit` did the stopping, and which limit it was — not a bool, because
    // the message has to quote the number and only the stop itself knows it.
    let mut stopped_at: Option<usize> = None;
    // Where the pass stopped, so the tail can be counted. `(node, range index)`:
    // with a work list the tail is the rest of this range plus every range after
    // it, and a number that ignores the rest would be the same lie as before.
    let mut stopped_in: Option<(u32, usize)> = None;
    // The denominator. `--progress` is the only reader, and it is exact — the
    // survey counts the same text candidates the loop will, so the fraction is
    // a fraction and not an estimate. Without it the field is 0 and the caller
    // knows to show a count instead.
    let total_text = surveyed.map(|(n, _)| n).unwrap_or(0);
    let mut progress = Progress::new(progress_flag);
    let pass_started = Instant::now();
    // Before the first file rather than on it: loading a 3M-node index and
    // surveying the table both happen up front, and a window that says nothing
    // for the first second reads as a hang. This also fixes `last`, so the next
    // line is a full interval later instead of immediately after.
    if progress.due(Instant::now()) {
        eprintln!("progress considered=0 indexed=0 total={total_text} ms=0");
    }
    'pass: for (range, &(lo, hi)) in ranges.iter().enumerate() {
        let mut node = lo;
        while node < hi {
            let i = node as usize;
            if snap.table.is_deleted(node) {
                node += 1;
                continue;
            }
            if is_dir(snap.table.attrs_of(node)) {
                // A directory's subtree is a contiguous range, so skipping noise is
                // a jump, not a filter.
                if is_noise_dir(snap.names.get(snap.table.name[i])) {
                    node = snap.subtree_end(node);
                    continue;
                }
                node += 1;
                continue;
            }
            // The extension comes from the name, not from `path_of`: building a path
            // allocates and walks the parent chain for every file, and only the last
            // component can carry an extension.
            let name = snap.names.get_str(snap.table.name[i]);
            let ext = fastfind_content::extract::ext_of(Path::new(name));
            if !fastfind_content::extract::is_text_ext(&ext) {
                node += 1;
                continue;
            }
            if limit.is_some_and(|limit| considered >= limit) {
                stopped_at = limit;
                stopped_in = Some((node, range));
                break 'pass;
            }
            considered += 1;
            let path = snap.path_of(node);
            let size = snap.table.size.get(i);
            let mtime = snap.table.mtime_at(node);
            match engine.index_file(snap.table.frn[i], Path::new(&path), size, mtime) {
                Ok(fastfind_content::IndexOutcome::Indexed) => {
                    indexed += 1;
                    if size != SIZE_UNKNOWN {
                        bytes_indexed += size;
                    }
                }
                Ok(fastfind_content::IndexOutcome::Unchanged) => unchanged += 1,
                Ok(fastfind_content::IndexOutcome::Skipped) => skipped += 1,
                Ok(fastfind_content::IndexOutcome::Failed) => failed += 1,
                Err(e) => {
                    failed += 1;
                    eprintln!("content: {path}: {e}");
                }
            }
            if let Err(e) = engine.maybe_commit() {
                eprintln!("content: commit failed: {e}");
                return 1;
            }
            // Carriage returns, not lines: this is for a terminal, where
            // rewriting one row in place is the whole point. A pipe never sees
            // them as lines at all — `\r` without `\n` stays in the buffer until
            // something else ends the line — so with `--progress` they would
            // concatenate onto the next `progress …` line and make it
            // unparseable. One of the two outputs has to go, and the one a
            // machine can read is the one that stays.
            if !progress_flag && considered % 500 == 0 {
                eprint!("\r  {considered} considered · {indexed} indexed · {skipped} skipped",);
            }
            if progress.due(Instant::now()) {
                eprintln!(
                    "progress considered={considered} indexed={indexed} total={total_text} ms={}",
                    pass_started.elapsed().as_millis()
                );
            }
            node += 1;
        }
    }
    // Stopping at `--limit` and having no matches are the same output today:
    // a count and a blank. Anyone who indexes `~/Documents` and then searches
    // their notes gets `No matches.` from files that were never read. Counting
    // the tail is cheap — no paths, no IO, just the extension of each remaining
    // name — so the number that was silently dropped can be stated.
    let unreached = match stopped_in {
        Some((node, range)) => {
            let mut left = count_unreached_text(&snap, node, ranges[range].1);
            for &(lo, hi) in &ranges[range + 1..] {
                left += count_unreached_text(&snap, lo, hi);
            }
            left
        }
        None => 0,
    };
    // Collect documents for files the snapshot no longer has. Nothing else
    // deletes from the content index, so a file removed while `content` was not
    // running stays there for good — and it does not just waste space, it takes
    // a slot in every `limit` and is dropped afterwards by the caller.
    //
    // The snapshot is whole-volume even when the pass is restricted to a
    // subtree, so an identity missing from it is missing from the volume: this
    // is safe to run on a subtree pass too. A file too new for the daemon to
    // have saved yet reads as missing, which costs at most a re-extraction on
    // the next pass — the document could not have existed yet.
    let volume = snap.volume_id;
    let collected = match engine.retain(|id| {
        snap.node_by_identity(fastfind_core::FileIdentity::new(volume, id))
            .is_some()
    }) {
        Ok(n) => n,
        Err(e) => {
            // Not fatal: the index is still correct, only larger than it needs
            // to be. Saying so is better than a silent 9-of-50 result later.
            eprintln!("content: could not collect stale documents: {e}");
            0
        }
    };
    match engine.commit() {
        Ok(_) => {}
        Err(e) => {
            eprintln!("\ncontent: final commit failed: {e}");
            return 1;
        }
    }
    let _ = engine.save_state();
    eprintln!();
    println!(
        "{} indexed · {} unchanged · {} skipped · {} failed · {} docs total · {} in {:.2?}",
        num(indexed as u64),
        num(unchanged as u64),
        num(skipped as u64),
        num(failed as u64),
        num(engine.doc_count()),
        human_bytes(bytes_indexed),
        started.elapsed()
    );
    // The coverage line. `covered` is what this pass looked at — indexed or
    // already present — and `not indexed` is what the limit cut off. Both are
    // needed: one number alone is what made "2,000 docs total" look like a
    // corpus size.
    println!(
        "{} text files · {} covered · {} not indexed{}",
        num((considered + unreached) as u64),
        num(considered as u64),
        num(unreached as u64),
        stopped_at
            .map(|limit| format!("  (stopped at --limit {})", num(limit as u64)))
            .unwrap_or_default()
    );
    if stopped_at.is_some() {
        println!(
            "  re-run with --limit {} or larger to cover the rest",
            num((considered + unreached) as u64)
        );
    }
    if collected > 0 {
        println!(
            "{} stale documents collected (files the index no longer has)",
            num(collected as u64)
        );
    }
    // What this pass did, for `doctor`. Written after the summary and before
    // the exit code, so a pass that returns `CONTENT_NOT_YET` still reports
    // itself: it indexed part of the list, and the part it indexed is real.
    status::Pass {
        finished: now_unix(),
        files: considered,
        indexed,
        skipped,
        failed,
        gone,
        trigger: if whole_index {
            "whole-index"
        } else if args.flag("from").is_some() {
            "work-list"
        } else {
            "manual"
        },
    }
    .write(&content_dir(&dir));
    // Some of the list was indexed and some was not there yet. The indexed ones
    // are done; the others are the caller's to ask about again.
    if not_yet > 0 {
        eprintln!(
            "content: {not_yet} path(s) were not in the index yet; the pass indexed the rest"
        );
        return CONTENT_NOT_YET;
    }
    0
}

fn cmd_stats(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = native_dir(&dir).join("snapshot.bin");
    let snap = match load_snapshot(&dir) {
        Ok((s, _)) => s,
        Err(e) => {
            eprintln!("no usable index at {}: {e}", snap_path.display());
            return 1;
        }
    };
    let s = snap.stats();
    let bytes = std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);
    println!("index       {}", snap_path.display());
    println!("built       {}", fmt_time(snap.built_at));
    println!("generation  {}", snap.generation);
    println!("nodes       {}", num(s.nodes as u64));
    println!("  files     {}", num(s.files as u64));
    println!("  dirs      {}", num(s.dirs as u64));
    println!("roots       {}", snap.roots.len());
    if snap.roots.len() > 1 {
        // A whole-volume index has one root. Every extra one is a node whose
        // parent is not in the table — an orphan — and the DFS layout has no
        // choice but to start a subtree there. The count alone is a number
        // nobody can act on; the paths are a list somebody can.
        for &n in snap.roots.iter().take(20) {
            println!("  root      {}", snap.path_of(n));
        }
        if snap.roots.len() > 20 {
            println!("  … {} more", snap.roots.len() - 20);
        }
    }
    println!(
        "names       {} unique (arena {}, probes {})",
        num(s.names as u64),
        human_bytes(s.name_arena_bytes as u64),
        // `probes`, not `hash`: this is spans + hashes + buckets, and calling
        // the sum "hash" invites the reader to attack the wrong allocation —
        // which is exactly what happened once, when 106 MB of "hash" turned out
        // to be three arrays each at twice their design size.
        human_bytes((s.name_pool_bytes - s.name_arena_bytes) as u64)
    );
    // Split out, because "probes 44 MB" is a number nobody can act on: offsets,
    // hashes and buckets are three separate allocations and only one of them is
    // the one worth attacking.
    {
        let (arena, spans, hashes, buckets) = snap.names.parts_bytes();
        let n = s.names.max(1) as f64;
        let (slots, names) = snap.names.bucket_stats();
        println!(
            "  parts     arena {:.1} B/name · offsets {:.1} · hashes {:.1} · buckets {:.1}",
            arena as f64 / n,
            spans as f64 / n,
            hashes as f64 / n,
            buckets as f64 / n
        );
        // Slots and load, because bytes cannot answer the only question anyone
        // asks about this line: could a rebuild give any of it back? A table at
        // the smallest power of two above twice the names cannot, and that is
        // not visible in "16.0 MB".
        println!(
            "  buckets   {} slots · load {:.2} · 2x names needs {}",
            num(slots as u64),
            names as f64 / slots.max(1) as f64,
            num((names.max(16) * 2).next_power_of_two() as u64)
        );
    }
    println!("table       {}", human_bytes(s.table_bytes as u64));
    println!(
        "  columns   {}  ({:.1} B/node)",
        human_bytes(s.column_bytes as u64),
        s.column_bytes as f64 / s.nodes.max(1) as f64
    );
    println!("  frn map   {}", human_bytes(s.frn_map_bytes as u64));
    println!(
        "subtrees    {}  ({} dirs x 8 B)",
        human_bytes(s.subtree_bytes as u64),
        num(s.dirs as u64)
    );
    println!("name index  {}", human_bytes(s.index_bytes as u64));
    // Printed next to each other because the comparison is the argument for the
    // second table: an order of magnitude fewer keys, roughly as many postings,
    // and it is what makes the first two keystrokes cheap.
    println!(
        "  trigrams  {} keys / {} postings",
        num(s.trigrams as u64),
        num(s.postings as u64)
    );
    println!(
        "  bigrams   {} keys / {} postings",
        num(s.bigrams as u64),
        num(s.bigram_postings as u64)
    );
    println!("total RAM   {}", human_bytes(s.total_bytes() as u64));
    println!("snapshot    {}", human_bytes(bytes));
    if let Ok(reply) = ipc::query(&db, &ipc::Request::new("name:=__fastfind_memory_status__")) {
        if reply.ok {
            println!(
                "daemon      {} mapped (live)",
                human_bytes(reply.mapped_bytes as u64)
            );
        }
    }
    println!(
        "per node    {:.1} bytes (excluding name arena)",
        s.table_bytes as f64 / s.nodes.max(1) as f64
    );
    if args.has("postings") {
        postings_report(&snap);
    }
    0
}

/// `fastfind doctor` — whether this installation can do its job, as measured.
///
/// Every line here used to need a different command and an interpretation:
/// `stats` for the index, `ps` for the daemon, `login status` for the entry,
/// `ls /tmp` for the sockets. The two that mattered most had no command at all
/// — "is the window up" and "did launchd actually take the entry" — and both
/// failures look identical to success from the outside: a file is on disk, a
/// plist is on disk, nothing is running.
///
/// Exit code 0 when nothing is wrong, 1 when something is, so this is also the
/// check a script can run.
/// A build identity as one line: when it was written, and how big it is.
///
/// The path is left out on purpose. It is almost always the same path, and the
/// case this is for is the one where it is *not* the same file any more — the
/// size and the mtime are what changed.
fn fmt_build(b: &ipc::Build) -> String {
    format!("{} · {}", fmt_time(b.mtime), human_bytes(b.size))
}

fn cmd_doctor(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let mut problems = 0usize;

    // The index. A real load rather than a metadata check: a truncated or
    // half-written file has the right size and the wrong contents, and the
    // question is "can this answer a query", not "is there a file". The change
    // log is replayed too, so the node count is the one a query would see —
    // reading only the baseline would under-report by everything the daemon
    // has not saved yet, which is the whole point of the log.
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = native_dir(&dir).join("snapshot.bin");
    match load_snapshot(&dir) {
        Ok((snap, log)) => {
            let s = snap.stats();
            let bytes = std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);
            println!(
                "index    {} nodes · {} · built {}{}",
                num(s.nodes as u64),
                human_bytes(bytes),
                fmt_time(snap.built_at),
                if log.is_empty() {
                    String::new()
                } else {
                    format!(
                        " · +{} change(s) replayed from the log",
                        num(log.records as u64)
                    )
                }
            );
            // One root is the only correct number for a whole-volume index. Loading
            // now heals the ones an older build left behind, so this can only fire
            // if something is still creating them — which is worth a failed check
            // rather than a number nobody looks at.
            if snap.roots.len() != 1 {
                println!(
                    "         {} roots on a whole-volume index (expected 1) — nodes with \
                 no parent; `fastfind stats` lists them",
                    snap.roots.len()
                );
                problems += 1;
            }
            println!("         {}", snap_path.display());
            // Why a file that exists cannot be found. Without this line the
            // only evidence of an exclusion is a settings file the user has to
            // remember writing, and "search cannot find my build output" reads
            // exactly like a broken index.
            let excluded = Config::load(&db).excludes(home().as_deref());
            if !excluded.is_empty() {
                println!(
                    "         {} path(s) not indexed by configuration: {}",
                    excluded.len(),
                    excluded
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            // What the scan that built this baseline could not read. Silent
            // when there is no report: an index built by a build that did not
            // write one has nothing to say, and a zero would be a claim about a
            // scan nobody recorded.
            if let Some(scan) = status::Scan::read(&native_dir(&dir)) {
                if scan.skipped > 0 {
                    println!(
                        "         {} path(s) unreadable when this index was built ({} denied) — {}",
                        num(scan.skipped),
                        num(scan.denied),
                        fmt_time(scan.finished)
                    );
                    if scan.denied > 0 {
                        // The one cause worth naming, because it is the one the
                        // user can fix and the one that silently drops whole
                        // subtrees rather than single files.
                        #[cfg(target_os = "macos")]
                        println!(
                            "         grant Full Disk Access to WingFind, then `fastfind index --all`"
                        );
                        problems += 1;
                    }
                }
                if scan.hardlinks > 0 {
                    println!(
                        "         {} file(s) with more than one name ({})",
                        num(scan.hardlinks),
                        if cfg!(windows) {
                            "long names from base records indexed"
                        } else {
                            "every name indexed"
                        }
                    );
                }
                if scan.attr_list > 0 {
                    println!(
                        "         {} record(s) carry an $ATTRIBUTE_LIST — some names live \
                         in extension records and were not read",
                        num(scan.attr_list)
                    );
                }
            }
        }
        Err(e) => {
            println!("index    unusable — {e}");
            println!("         {}", snap_path.display());
            println!("         build it with `fastfind index --all`");
            problems += 1;
        }
    }

    // The daemon. A real connect, not a socket file: see `single.rs` for why
    // the file is the answer that is wrong exactly when it matters.
    let ep = ipc::endpoint(&db);
    if ipc::probe(&ep).is_ok() {
        // A probe answers "is something listening". This line has to answer
        // "is it running this binary", and only a real request can say that —
        // so ask for one row of a query that matches nothing.
        let theirs = ipc::query(&db, &ipc::Request::new("zzzznotfound"))
            .ok()
            .and_then(|r| r.build);
        let mine = ipc::Build::of_current_exe();
        match ipc::compare_builds(theirs.as_ref(), mine.as_ref()) {
            ipc::BuildState::Same => {
                println!("daemon   up · {} · build matches", ep.display());
            }
            ipc::BuildState::Stale { daemon, mine } => {
                // Not a wording problem: a daemon is a process, and a process
                // that started before the last `cargo build` is not the code
                // anybody is reading. Every measurement taken through it is a
                // measurement of the old binary.
                println!("daemon   up · {} · STALE BUILD", ep.display());
                println!("         running {}", fmt_build(&daemon));
                println!(
                    "         this binary is {}",
                    mine.as_ref()
                        .map(fmt_build)
                        .unwrap_or_else(|| "unknown".into())
                );
                println!(
                    "         restart it to use this one: quit the window, or `fastfind serve`"
                );
                problems += 1;
            }
            ipc::BuildState::Unreported => {
                println!("daemon   up · {} · build not reported", ep.display());
                println!(
                    "         it predates this check, so it is older than this binary — restart it"
                );
                problems += 1;
            }
        }
    } else {
        println!("daemon   down — every query loads the snapshot itself");
        println!("         start it with `fastfind serve`");
        problems += 1;
    }

    // The window. The lock, for the same reason.
    if fastfind_app::single::window_is_open(&db) {
        println!("window   running");
    } else {
        println!("window   not running — the hotkey has nothing behind it");
        println!("         start it with `fastfind-ui --hidden`");
        problems += 1;
    }

    // The login entry: installed is one claim, loaded is another.
    let st = fastfind_app::login::status();
    if !st.installed {
        println!("login    off — nothing at {}", st.path.display());
        println!("         turn it on with `fastfind login on`");
        problems += 1;
    } else if !st.program_exists() {
        println!("login    on · but the binary it names is gone");
        println!("         `fastfind login on` rewrites the entry");
        problems += 1;
    } else {
        println!("login    on · {}", st.loaded.describe());
        if st.loaded.is_broken() {
            // Not a problem on its own. `~/Library/LaunchAgents` is read at the
            // next login, so an entry this session never loaded is the normal
            // state until you log out. The window check above is what decides
            // whether anything is wrong *right now*.
            println!("         this session has no job; the next login reads the entry");
            // And for someone who does not want to log out to find out: the
            // command, because `login on` cannot do this — it writes the same
            // file and gets the same refusal. Printed only where a platform has
            // one; on Linux and Windows the next login really is the only way.
            if let Some(cmd) = fastfind_app::login::load_command() {
                println!("         to load it now, in a Terminal: {cmd}");
            }
        }
    }

    // The content index, if one was built. Not a problem when absent: content
    // search is opt-in, and a machine without it is a working machine.
    let cdir = content_dir(&dir);
    if cdir.exists() {
        problems += report_content_state(&cdir);
    } else {
        println!("content  not built — `fastfind content <path>` builds it");
    }

    // Volumes that are indexed and not there. Not a problem, for the same
    // reason a leftover socket is not: nothing is broken, a disk is in a bag.
    // But a search that returns paths nobody can open is a search that lies,
    // and this is the line that explains it before the user clicks.
    for (_, root) in missing_volumes(&db) {
        println!(
            "volume   {} is indexed but not mounted — its results cannot be opened",
            root.display()
        );
    }

    // Leftover sockets. Not counted as a problem: nothing is broken, but a
    // number that only grows is a cleanup path that is not running.
    #[cfg(windows)]
    println!("tmp      nothing accumulates — a pipe is a name, not a file");
    #[cfg(not(windows))]
    {
        let (leftovers, oldest) = ipc::leftover_sockets(ipc::socket_dir(), &ep);
        if leftovers == 0 {
            println!("tmp      nothing left over");
        } else {
            println!(
                "tmp      {} leftover socket(s), oldest {} — safe to delete",
                leftovers,
                match oldest {
                    Some(t) => format!("{} old", human_age(t)),
                    None => "of unknown age".to_string(),
                }
            );
        }
    }

    if problems == 0 {
        println!("\nall checks passed");
        0
    } else {
        println!(
            "\n{problems} problem{}",
            if problems == 1 { "" } else { "s" }
        );
        1
    }
}

/// Volumes that are indexed and not currently there.
///
/// Two signals, and both have to agree, because either one alone is wrong in a
/// case that happens. The mount table alone calls a directory that was indexed
/// directly (`fastfind index /tmp/x`) a missing volume, and `exists` alone
/// calls a Linux mount point that stayed as an empty directory after `umount`
/// a mounted one. Together they answer the question the user asks: is the disk
/// still on this machine.
fn missing_volumes(db: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mounted: Vec<PathBuf> = fastfind_platform::volumes::volumes()
        .into_iter()
        .map(|v| v.root)
        .collect();
    indexed_volumes(db)
        .into_iter()
        .filter(|(_, root)| !mounted.iter().any(|m| m == root) && !root.exists())
        .collect()
}

/// The content block of `doctor`: how much is in the index, when it last moved,
/// and whether the daemon has stopped keeping it fresh.
///
/// The counts come from the state table, not from Tantivy's `num_docs`, and the
/// second reason is the real one: opening a 203 MB index to print a number
/// would make an instant check slow — and the state table is the bookkeeping
/// that says what *should* be there, which is the question ("is it current?")
/// rather than a count of what is.
///
/// Returns how many problems it found, so `doctor` can keep one exit code.
fn report_content_state(cdir: &Path) -> usize {
    println!("content  present · {}", cdir.display());

    // Pending and Processing are the two states that mean "known, not done". A
    // non-zero count after a pass is the shape of a pass that was interrupted:
    // the record was written, the document never was.
    match fastfind_content::StateTable::load(&cdir.join(fastfind_content::STATE_FILE)) {
        Ok(t) => {
            let c = t.counts();
            println!(
                "         {} indexed · {} pending · {} skipped · {} failed",
                num(c[2] as u64),
                num((c[0] + c[1]) as u64),
                num(c[3] as u64),
                num(c[4] as u64)
            );
        }
        // The index is there and the table is not: either a build from before
        // the table existed, or a half-written file. Saying so beats printing
        // four zeroes that look like an empty index.
        Err(e) => println!("         counts unavailable ({e})"),
    }

    match status::Pass::read(cdir) {
        Some(p) => {
            let gone = if p.gone > 0 {
                format!(" · {} gone", num(p.gone as u64))
            } else {
                String::new()
            };
            println!(
                "         last pass {} · {} file(s) · {} indexed{gone} · trigger {}",
                human_ago(p.finished),
                num(p.files as u64),
                num(p.indexed as u64),
                p.trigger
            );
        }
        None => {
            println!("         no pass has recorded itself yet — run `fastfind content <path>`")
        }
    }

    match status::Problem::read(cdir) {
        Some(p) => {
            println!(
                "         ! follower stopped {}: {}",
                human_ago(p.at),
                p.what
            );
            1
        }
        None => 0,
    }
}

/// "3m ago" for a unix timestamp, for one line of output.
///
/// A timestamp in the future is not an error worth reporting: it means the
/// clock moved, or the file was written by a machine that disagrees. Saying
/// "in 3 hours" would be worse than saying nothing about it.
fn human_ago(at: i64) -> String {
    if at <= 0 {
        return "at an unknown time".into();
    }
    let d = now_unix() - at;
    if d < 0 {
        return "just now".into();
    }
    match d {
        0..=59 => format!("{d}s ago"),
        60..=3_599 => format!("{}m ago", d / 60),
        3_600..=86_399 => format!("{}h ago", d / 3_600),
        _ => format!("{}d ago", d / 86_400),
    }
}

/// A duration as "3 days" / "2 hours" / "4 minutes", for one line of output.
#[cfg(not(windows))]
fn human_age(t: std::time::SystemTime) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(t)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (n, unit) = match secs {
        0..=59 => (secs, "second"),
        60..=3599 => (secs / 60, "minute"),
        3600..=86_399 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    // "1 minutes" is the kind of thing that makes a person trust the rest of
    // the line less.
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Where the posting lists actually go.
///
/// The lists are 47.5 MB of delta-encoded name ids, and the only thing that
/// matters about that number is its shape. A trigram in a third of all names
/// cannot narrow anything — intersecting with it removes almost nothing while
/// still costing a full scan of its list — so those lists are pure memory and
/// pure latency. This prints the length distribution and what each alternative
/// representation would cost, so "truncate the fat ones" and "store the short
/// ones as raw u32" are measurements rather than intuitions.
///
/// Truncation is not actually available: `postings()` returning `None` is read as
/// "this trigram is in no name, so nothing matches", so dropping a list turns a
/// query into a false negative instead of a slow answer. Only a different
/// *representation* keeps it exact, which is what the tables below compare.
fn postings_report(snap: &fastfind_core::Snapshot) {
    let lens: Vec<u32> = snap.index.posting_lengths().collect();
    let names = snap.index.names_indexed();
    let total: u64 = lens.iter().map(|&l| l as u64).sum();

    println!();
    println!("posting lists");
    println!("  lists       {}", num(lens.len() as u64));
    println!("  postings    {}", num(total));
    println!("  names       {}", num(names as u64));
    println!(
        "  bytes       {}   ({:.2} B/posting)",
        human_bytes(snap.index.encoded_bytes() as u64),
        snap.index.encoded_bytes() as f64 / total.max(1) as f64
    );

    // How concentrated is it? Sorted descending, the prefix that holds half the
    // postings is the part worth arguing about.
    let mut sorted = lens.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    let mut acc = 0u64;
    let mut half = 0usize;
    let mut ninety = 0usize;
    for (i, &l) in sorted.iter().enumerate() {
        acc += l as u64;
        if half == 0 && acc * 2 >= total {
            half = i + 1;
        }
        if ninety == 0 && acc * 10 >= total * 9 {
            ninety = i + 1;
            break;
        }
    }
    println!(
        "  top {:<7} hold 50%   top {:<7} hold 90%",
        num(half as u64),
        num(ninety as u64)
    );
    println!();

    // The lists are delta-encoded varints now. Two alternatives were measured
    // and lost: a bitset over all name ids only wins for the 15 trigrams wider
    // than 161.8 KB, saving 4.3 MB while costing a random-access scan of 161.8
    // KB per list; and truncation is off the table for the reason above.
    println!();
    println!("  length histogram");
    let mut buckets = [0usize; 33];
    let mut bucket_postings = [0u64; 33];
    let mut bucket_bytes = [0u64; 33];
    for (i, &l) in lens.iter().enumerate() {
        let b = if l == 0 {
            0
        } else {
            (32 - l.leading_zeros()) as usize
        };
        buckets[b] += 1;
        bucket_postings[b] += l as u64;
        bucket_bytes[b] += snap.index.posting_bytes(i) as u64;
    }
    for b in 0..buckets.len() {
        if buckets[b] == 0 {
            continue;
        }
        let range = match b {
            0 => "0".to_string(),
            1 => "1".to_string(),
            _ => format!("{}-{}", 1u32 << (b - 1), (1u32 << b) - 1),
        };
        println!(
            "    {:<12} {:>7} lists   {:>12} postings   {:>9}",
            range,
            num(buckets[b] as u64),
            num(bucket_postings[b]),
            human_bytes(bucket_bytes[b])
        );
    }

    // Hybrid: raw `u32` for the short lists, varint for the long ones.
    //
    // The query path materialises the *rarest* list of a needle and streams the
    // rest, so its floor is one full decode. A raw slice is a memcpy, a varint
    // stream is a branch per element — measurable only when the rarest list is
    // thousands of entries wide, which is exactly what a needle like `chrome`
    // hits. Storing the short lists as raw `u32` buys that back for the lists
    // that can feel it; the table below is what that costs.
    println!();
    println!("  hybrid (raw u32 at or below, varint above)");
    for cap in [256u32, 1024, 4096, 16384] {
        let mut raw = 0u64;
        let mut varint = 0u64;
        let mut converted = 0usize;
        for (i, &l) in lens.iter().enumerate() {
            let enc = snap.index.posting_bytes(i) as u64;
            if l <= cap {
                raw += l as u64 * 4;
                converted += 1;
            } else {
                varint += enc;
            }
        }
        let sum = raw + varint;
        println!(
            "    cap {:<6} {:>5} lists raw  {:>9} + {:>9} = {:>9}  ({:+.1} MB)",
            num(cap as u64),
            num(converted as u64),
            human_bytes(raw),
            human_bytes(varint),
            human_bytes(sum),
            (sum as f64 - snap.index.encoded_bytes() as f64) / 1e6
        );
    }

    // The worst offenders by name, because a cap is only defensible if the
    // lists it removes are the ones nobody could use.
    println!();
    println!("  longest lists");
    let mut pairs: Vec<(u32, u32)> = snap
        .index
        .posting_lengths()
        .enumerate()
        .map(|(i, l)| (l, i as u32))
        .collect();
    pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (len, i) in pairs.into_iter().take(8) {
        let key = snap.index.trigram_at(i as usize);
        let text: String = [(key >> 16) as u8, (key >> 8) as u8, key as u8]
            .iter()
            .map(|&b| if b.is_ascii_graphic() { b as char } else { '.' })
            .collect();
        println!(
            "    {:<8} {:>10} names  ({:.1}% of all)  {:>8}  {:.2} B/posting",
            format!("{text:?}"),
            num(len as u64),
            len as f64 * 100.0 / names as f64,
            human_bytes(snap.index.posting_bytes(i as usize) as u64),
            snap.index.posting_bytes(i as usize) as f64 / len.max(1) as f64
        );
    }
}

fn cmd_bench(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let iter: usize = args
        .flag("n")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_BENCH_ITERATIONS);
    let limit: usize = args
        .flag("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_LIMIT);
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = native_dir(&dir).join("snapshot.bin");

    let t = Instant::now();
    let snap = match load_snapshot(&dir) {
        Ok((s, _)) => s,
        Err(e) => {
            eprintln!("no usable index at {}: {e}", snap_path.display());
            return 1;
        }
    };
    let load_ms = t.elapsed().as_secs_f64() * 1000.0;

    let queries = [
        "chrome",
        "name:=chrome.exe",
        "chrome*",
        "*.png",
        "ext:rs",
        "ext:png",
        "path:project",
        "path:node_modules",
        "size:>1MB",
        "modified:<7d",
        "type:image",
        "a",
        "zzzz-no-such-file",
    ];
    // One query, by its exact text. The suite is for a snapshot of the whole
    // thing; comparing two implementations of one code path needs that path on
    // its own, in a loop long enough to sample — otherwise the profile is an
    // average over thirteen queries and the answer is "somewhere in here".
    let queries: Vec<&str> = match args.flag("only") {
        None => queries.to_vec(),
        Some(only) => {
            let picked: Vec<&str> = queries.iter().copied().filter(|q| *q == only).collect();
            if picked.is_empty() {
                eprintln!(
                    "bench: --only {only:?} is not one of the suite's queries\n  {}",
                    queries.join(", ")
                );
                return 2;
            }
            picked
        }
    };

    println!(
        "snapshot {} · {} nodes · {} names · load {:.1} ms · {} iterations\n",
        human_bytes(std::fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0)),
        num(snap.table.len() as u64),
        num(snap.names.len() as u64),
        load_ms,
        iter
    );
    println!(
        "{:<26} {:>9} {:>9} {:>9} {:>10} {:>8}",
        "query", "p50", "p95", "min", "candidates", "hits"
    );
    println!("{}", "-".repeat(76));

    let now = now_unix();
    for raw in queries {
        let q = Query::parse(raw, now);
        let mut samples: Vec<u128> = Vec::with_capacity(iter);
        let mut candidates = 0usize;
        let mut hits = 0usize;
        for _ in 0..iter {
            let t = Instant::now();
            let (h, st) = search(&snap, &q, limit);
            samples.push(t.elapsed().as_nanos());
            candidates = st.candidates;
            hits = h.len();
        }
        samples.sort_unstable();
        let p = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
        println!(
            "{:<26} {:>9} {:>9} {:>9} {:>10} {:>8}",
            raw,
            ns(p(0.50)),
            ns(p(0.95)),
            ns(samples[0]),
            num(candidates as u64),
            hits
        );
    }

    bench_columns(&snap, iter);
    bench_names(&snap, iter);
    // The catch-up walk reads every directory on the volume with `read_dir`, and
    // on a real index that is minutes — 3.25M directories, most of them inside
    // caches and node_modules that the index itself skips. It is a real
    // measurement and it stays the default, because it is the only place the walk
    // is timed on all three platforms in CI.
    //
    // What it must not do is surprise someone comparing two query changes: run
    // it, wait eight minutes, give up, and conclude `bench` is broken. So the
    // cost is stated before it starts, with the way out.
    if args.has("skip-catchup") {
        println!();
        println!(
            "catch-up        skipped (--skip-catchup); the walk is the slow part, not the queries"
        );
    } else {
        println!();
        println!(
            "catch-up        walking every directory under the root — minutes on a full disk; \
             --skip-catchup leaves it out"
        );
        bench_catchup(&snap, &dir);
    }
    bench_updates(snap);
    0
}

/// The floor for any pure-metadata query: how long does walking one column take
/// when the loop does nothing but touch memory?
///
/// A query like `size:>1MB` has to look at every node, so this is the number it
/// can never beat. The gap between this and the query's actual latency is the
/// part that software can remove — dispatch, deleted-checks, scoring. Without
/// this baseline it is impossible to tell "we need a new index" from "we need a
/// tighter loop", and the honest answer decides where the next month goes.
fn bench_columns(snap: &Snapshot, iter: usize) {
    use std::hint::black_box;

    let t = &snap.table;
    let n = t.len();
    let scan = |f: &mut dyn FnMut() -> u64| -> u128 {
        let mut best = u128::MAX;
        for _ in 0..iter.max(1) {
            let start = Instant::now();
            black_box(f());
            best = best.min(start.elapsed().as_nanos());
        }
        best
    };

    let size_sum = scan(&mut || {
        let mut acc = 0u64;
        for i in 0..n {
            acc = acc.wrapping_add(t.size.get(i));
        }
        acc
    });
    let mtime_sum = scan(&mut || {
        let mut acc = 0u64;
        for i in 0..n {
            acc = acc.wrapping_add(t.mtime[i] as u64);
        }
        acc
    });
    let attr_sum = scan(&mut || {
        let mut acc = 0u64;
        for i in 0..n {
            acc = acc.wrapping_add(t.attrs[i] as u64);
        }
        acc
    });

    // The same comparison, written three ways. The predicate pre-filter has to
    // materialise a per-node answer rather than a sum, and *how* it does that
    // decides whether the loop vectorises: 0.07 ns per node against 0.44 is the
    // difference between 36 µs and 230 µs on this corpus. Kept in `bench` because
    // it is the measurement that chose the byte mask (docs/PHASE4.md §2).
    let want = 1u64 << 20;
    let mut bits = vec![0u64; n.div_ceil(64)];
    let mut bytes = vec![0u8; n];
    let cmp_sum = scan(&mut || {
        let mut c = 0u64;
        for s in t.size.iter() {
            if s > want {
                c += 1;
            }
        }
        c
    });
    let bits_sum = scan(&mut || {
        bits.iter_mut().for_each(|w| *w = 0);
        for (i, s) in t.size.iter().enumerate() {
            if s > want {
                bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        bits[0]
    });
    let bytes_sum = scan(&mut || {
        for (slot, s) in bytes.iter_mut().zip(t.size.iter()) {
            *slot = (s != SIZE_UNKNOWN && s > want) as u8;
        }
        bytes[0] as u64
    });

    println!();
    println!(
        "{:<30} {:>10} {:>11} {:>10}  {}",
        "column walk", "latency", "per node", "bandwidth", "note"
    );
    println!("{}", "-".repeat(76));
    for (label, t_ns, bytes) in [
        ("size   (u32 + overflow)", size_sum, 4),
        ("mtime  (u32, 4 B/node)", mtime_sum, 4),
        ("attrs  (u16, 2 B/node)", attr_sum, 2),
        ("compare only, counted", cmp_sum, 4),
        ("compare -> bitmap", bits_sum, 4),
        ("compare -> bytes", bytes_sum, 4),
    ] {
        let gbs = if t_ns == 0 {
            0.0
        } else {
            (n as f64 * bytes as f64) / t_ns as f64
        };
        println!(
            "{:<30} {:>10} {:>11} {:>10}  {}",
            label,
            ns(t_ns),
            format!("{:.1} ns", t_ns as f64 / n as f64),
            format!("{gbs:.1} GB/s"),
            "floor"
        );
    }
}

/// What a name test costs.
///
/// Every query that is not answered by an exact index hit ends up running
/// `contains_fold` once per candidate name: 1.37M names for a one-character
/// needle (no n-gram that short exists, so the only way in is a scan) and 105k
/// names for the verification pass of a two-character one. This table is what
/// decided between "rewrite twenty lines" and "add another index" — the answer
/// was the loop, and the rows that used to compare a prototype against the
/// shipping code now measure the shipping code alone.
fn bench_names(snap: &Snapshot, iter: usize) {
    use std::hint::black_box;

    let names = snap.index.all_names();
    let scan = |f: &mut dyn FnMut() -> u64| -> u128 {
        let mut best = u128::MAX;
        for _ in 0..iter.max(1) {
            let start = Instant::now();
            black_box(f());
            best = best.min(start.elapsed().as_nanos());
        }
        best
    };

    // Floor: dereference every name and do nothing with it.
    let touch = scan(&mut || {
        let mut acc = 0u64;
        for &nid in names {
            acc = acc.wrapping_add(snap.names.get(nid).len() as u64);
        }
        acc
    });
    let one = scan(&mut || {
        let mut acc = 0u64;
        for &nid in names {
            acc += fastfind_core::query::contains_fold(snap.names.get(nid), b"a") as u64;
        }
        acc
    });
    let two = scan(&mut || {
        let mut acc = 0u64;
        for &nid in names {
            acc += fastfind_core::query::contains_fold(snap.names.get(nid), b"ab") as u64;
        }
        acc
    });
    let one_q = scan(&mut || {
        let mut acc = 0u64;
        for &nid in names {
            acc += fastfind_core::query::contains_fold(snap.names.get(nid), b"q") as u64;
        }
        acc
    });

    let bytes: u64 = names
        .iter()
        .map(|&nid| snap.names.get(nid).len() as u64)
        .sum();
    println!();
    println!(
        "{:<30} {:>10} {:>11} {:>10}  {}",
        "name scan", "latency", "per name", "bandwidth", "note"
    );
    println!("{}", "-".repeat(76));
    for (label, t_ns, note) in [
        ("touch only (no test)", touch, "floor"),
        ("contains_fold, \"a\"", one, "1-char query"),
        ("contains_fold, \"q\"", one_q, "1-char, rare"),
        ("contains_fold, \"ab\"", two, "2-char verify"),
    ] {
        let gbs = if t_ns == 0 {
            0.0
        } else {
            bytes as f64 / t_ns as f64
        };
        println!(
            "{:<30} {:>10} {:>11} {:>10}  {}",
            label,
            ns(t_ns),
            format!("{:.1} ns", t_ns as f64 / names.len() as f64),
            format!("{gbs:.1} GB/s"),
            note
        );
    }
}

/// How long it takes to prove the index is still up to date.
///
/// This is the number that decides whether restarting the app feels instant. It
/// is O(directories) — one `lstat` each — not O(files), and it is the whole
/// difference between "open and wait 9 seconds" and "open".
fn bench_catchup(snap: &Snapshot, dir: &Path) {
    let Some(root) = snap.root_path() else {
        return;
    };
    let root = PathBuf::from(String::from_utf8_lossy(root).into_owned());
    let mut out: Vec<Change> = Vec::new();
    let t = Instant::now();
    // Same fence the real resume path uses: the last reconciliation, not the
    // build, or every directory touched since the build would be re-read.
    let fence = Checkpoint::load(&native_dir(&dir).join("checkpoint.bin"))
        .map(|c| c.saved_at)
        .unwrap_or(0)
        .max(snap.built_at)
        .saturating_sub(2);
    // The benchmark measures the walk, so it runs with no exclusions. A real
    // build with exclusions configured does strictly less work than this.
    let report =
        match fastfind_platform::catch_up(&root, snap, fence, &Default::default(), &mut out) {
            Ok(r) => r,
            Err(e) => {
                println!("catch-up        unavailable ({e})");
                return;
            }
        };
    let d = t.elapsed();
    println!();
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "resume", "latency", "per dir", "changes", "note"
    );
    println!("{}", "-".repeat(76));
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "catch-up (verify clean)",
        ms(d),
        format!(
            "{} µs",
            d.as_micros() / (report.dirs_pruned + report.dirs_visited).max(1) as u128
        ),
        report.changes(),
        format!(
            "{} dir(s), {} readdir, {} skipped",
            num((report.dirs_pruned + report.dirs_visited) as u64),
            num(report.dirs_visited as u64),
            num(report.dirs_pruned as u64)
        )
    );
}

/// Incremental update latency.
///
/// The number that decides whether the product feels alive: how long does a
/// batch of filesystem changes take to become searchable? It is flat in corpus
/// size until the delta crosses its threshold, at which point one batch pays for
/// an index rebuild — so that batch is measured explicitly rather than hidden in
/// an average.
fn bench_updates(snap: Snapshot) {
    let root_frn = match snap.roots.first() {
        Some(&r) => snap.table.frn[r as usize],
        None => return,
    };
    let live = LiveIndex::new(snap);

    println!();
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "incremental batch", "latency", "per item", "delta", "note"
    );
    println!("{}", "-".repeat(76));

    let base = 1_000_000_000u64;
    let mk = |frn: u64, parent_frn: u64, name: String| Change::Upsert {
        frn,
        parent_frn,
        name,
        size: 0,
        mtime: 0,
        ctime: 0,
        attrs: 0,
    };

    // The first mutation after a load pays one-time costs: page faults on every
    // table column, first write-lock acquisition. Measured separately so it does
    // not inflate the rows that matter.
    let t = Instant::now();
    live.apply(&[mk(base + 999_999, root_frn, "ff-cold.tmp".into())]);
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "first batch (cold)",
        us(t.elapsed().as_micros()),
        "-",
        1,
        "one-time"
    );

    let mut next = base;
    for size in [1usize, 100, 1_000, 10_000] {
        let changes: Vec<Change> = (0..size)
            .map(|i| {
                mk(
                    next + i as u64,
                    root_frn,
                    format!("ff-bench-{}.tmp", next + i as u64),
                )
            })
            .collect();
        next += size as u64;

        let t = Instant::now();
        let st = live.apply(&changes);
        let d = t.elapsed();
        println!(
            "{:<30} {:>10} {:>9} {:>8}  {}",
            format!("insert {size}"),
            us(d.as_micros()),
            us(d.as_micros() / size.max(1) as u128),
            st.delta,
            if st.compacted {
                "compacted"
            } else if st.rebuilt {
                "index rebuilt"
            } else {
                ""
            }
        );
    }

    // With an 11k delta outstanding, a query for a node that exists *only* in the
    // delta proves the merge works and shows what it costs.
    let t = Instant::now();
    let q = Query::parse("ff-bench-1000000005.tmp", now_unix());
    let (hits, stats) = live.search(&q, 5);
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "search (delta 11k)",
        us(t.elapsed().as_micros()),
        "-",
        stats.candidates,
        format!("{} hit(s), index + delta", hits.len())
    );

    let victims: Vec<u64> = (base..base + 5_000).collect();
    let changes: Vec<Change> = victims.iter().map(|&frn| Change::Remove { frn }).collect();
    let t = Instant::now();
    let st = live.apply(&changes);
    let d = t.elapsed();
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "delete 5000",
        us(d.as_micros()),
        us(d.as_micros() / 5_000),
        st.delta,
        if st.rebuilt { "index rebuilt" } else { "" }
    );

    let n = live.node_count();
    let size = (n / 16).max(4096) + 1;
    let changes: Vec<Change> = (0..size)
        .map(|i| {
            mk(
                next + i as u64,
                root_frn,
                format!("ff-flood-{}.tmp", next + i as u64),
            )
        })
        .collect();
    let t = Instant::now();
    let st = live.apply(&changes);
    let d = t.elapsed();
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        format!("insert {size} (threshold)"),
        us(d.as_micros()),
        us(d.as_micros() / size.max(1) as u128),
        st.delta,
        if st.rebuilt {
            "index rebuilt"
        } else {
            "no rebuild?"
        }
    );

    let t = Instant::now();
    let q = Query::parse("ff-flood-", now_unix());
    let (hits, _) = live.search(&q, 5);
    println!(
        "{:<30} {:>10} {:>9} {:>8}  {}",
        "search (delta flushed)",
        us(t.elapsed().as_micros()),
        "-",
        hits.len(),
        "index only"
    );
}

// --------------------------------------------------------------- watch ----

fn cmd_watch(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let target = args.pos.first().cloned().unwrap_or_else(|| ".".to_string());
    let root = std::fs::canonicalize(&target).unwrap_or_else(|_| PathBuf::from(&target));
    let db = args.db_dir();
    let once = args.has("once");
    let idle: u64 = args
        .flag("timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_WATCH_TIMEOUT);
    let save_every: u64 = args
        .flag("save-interval")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SAVE_INTERVAL);
    let save_min_changes: usize = args
        .flag("save-min-changes")
        .and_then(|s| s.parse().ok())
        .unwrap_or(SAVE_MIN_CHANGES);
    let limit: usize = args
        .flag("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_LIMIT);

    let dir = volume_dir(&db, &root);
    let snap_path = native_dir(&dir).join("snapshot.bin");
    let root_bytes = root.to_string_lossy().into_owned();
    let Some(lock) = lock_volume(&dir) else {
        return 1;
    };

    // Opened before the resume scan, for the same reason `serve` does: a change
    // that lands while the scan runs must land in the channel, not between the
    // scan and the stream.
    let watcher = match fastfind_platform::watch::watch(&root) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot watch {}: {e}", root.display());
            return 1;
        }
    };

    // Reconcile whatever happened while we were not running. Without this every
    // restart is a full scan, which at 10M files is minutes.
    let resumed = if args.has("no-catchup") {
        let loaded = match load_snapshot(&dir) {
            Ok((s, _)) if s.describes(root_bytes.as_bytes()) => Some((s, false)),
            _ => build_index(&root, &db, true, false, &lock).map(|s| (s, true)),
        };
        let Some((snap, rebuilt)) = loaded else {
            return 1;
        };
        let Some(delta) = open_log(&dir) else {
            return 1;
        };
        Resumed {
            live: Arc::new(LiveIndex::new(snap)),
            delta,
            strategy: Strategy::FullScan,
            changes: 0,
            upserts: 0,
            removes: 0,
            pruned_dirs: 0,
            visited_dirs: 0,
            took: Duration::ZERO,
            rebuilt,
            replay_rebuilt: false,
            touched: Vec::new(),
            phases: [("load", Duration::ZERO); 4],
        }
    } else {
        match resume_index(&root, &db, args.has("deep"), &lock) {
            Some(r) => r,
            None => return 1,
        }
    };
    println!("resumed {}", resumed.describe());
    let live = resumed.live;
    let mut log = resumed.delta;

    println!(
        "ready   {}  ({} nodes){}",
        root.display(),
        num(live.node_count() as u64),
        if once {
            ""
        } else {
            "  — type a query, :quit to exit"
        }
    );
    let _ = std::io::stdout().flush();

    let (done_tx, done_rx) = mpsc::channel::<ApplyStats>();
    let live_w = live.clone();
    let root_w = root.clone();
    let snap_w = snap_path.clone();
    let db_w = db.clone();

    // Only the writer thread ever persists the snapshot. Saving from two threads
    // would race on the same `.tmp` path and could publish a half-written file.
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_w = shutdown.clone();

    let writer = std::thread::spawn(move || {
        let mut last_save = Instant::now();
        let mut last_event = Instant::now();
        let mut applied = ApplyStats::default();
        let excludes = configured_excludes(&db_w);
        loop {
            // A short first timeout keeps shutdown responsive: the loop wakes up
            // 5x a second and checks whether anyone asked it to stop.
            let batch = watcher.recv_batch(
                Some(Duration::from_millis(200)),
                Duration::from_millis(120),
                Duration::from_millis(400),
            );

            if let Some(paths) = batch {
                last_event = Instant::now();
                let changes = reconcile_batch(&live_w, &root_w, &paths, &excludes);
                if !changes.is_empty() {
                    let started = Instant::now();
                    let st = live_w.apply(&changes);
                    let took = started.elapsed();
                    applied = st;
                    if let Err(e) = log.append(&changes) {
                        eprintln!("cannot append to the change log: {e}");
                    }

                    print!(
                        "  {}  +{} ~{} -{}  purged {}  delta {}  apply {}",
                        clock(),
                        st.inserted,
                        st.updated,
                        st.removed,
                        st.purged,
                        st.delta,
                        us(took.as_micros())
                    );
                    if st.compacted {
                        print!("  (compacted)");
                    } else if st.rebuilt {
                        print!("  (index rebuilt)");
                    }
                    if st.orphaned > 0 {
                        print!("  ({} awaiting parent)", st.orphaned);
                    }
                    println!();
                    let _ = std::io::stdout().flush();

                    if once {
                        break;
                    }
                }
            } else if shutdown_w.load(Ordering::Relaxed)
                || last_event.elapsed() >= Duration::from_secs(idle)
            {
                break;
            }

            let over = log.changes() >= DELTA_MAX_CHANGES
                || log.bytes() >= DELTA_MAX_BYTES
                || (save_min_changes > 0 && log.changes() >= save_min_changes);
            if save_every > 0 && over && last_save.elapsed() >= Duration::from_secs(save_every) {
                match live_w.save(&snap_w) {
                    Ok(()) => {
                        let _ = log.clear();
                    }
                    Err(e) => eprintln!("save failed: {e}"),
                }
                last_save = Instant::now();
            }
        }
        match live_w.save(&snap_w) {
            Ok(()) => {
                let _ = log.clear();
            }
            Err(e) => eprintln!("save failed: {e}"),
        }
        let _ = done_tx.send(applied);
    });

    if once {
        // The writer stops on its own: either a batch landed, or the idle
        // timeout expired. Either way the process must not hang in CI.
        let st = done_rx.recv().unwrap_or_default();
        let _ = writer.join();
        return if st.changed() > 0 { 0 } else { 3 };
    }

    let stdin = std::io::stdin();
    // A prompt is noise when stdin is a pipe (scripts, CI); it also corrupts the
    // event log, which lands on the same stream.
    let interactive = std::io::stdin().is_terminal();
    let mut line = String::new();
    loop {
        if interactive {
            print!("> ");
            let _ = std::io::stdout().flush();
        }
        line.clear();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let q = line.trim();
        if q.is_empty() {
            continue;
        }
        if q == ":quit" || q == ":q" {
            break;
        }
        if q == ":stats" {
            live.read(|s| {
                let st = s.stats();
                println!(
                    "  nodes {} · names {} · delta {} · ram {}",
                    num(st.nodes as u64),
                    num(st.names as u64),
                    s.delta.len(),
                    human_bytes(st.total_bytes() as u64)
                );
            });
            continue;
        }

        let started = Instant::now();
        let query = Query::parse(q, now_unix());
        // Rows are resolved inside the same read lock as the search: a rebuild
        // renumbers nodes, and a second lock could resolve an id to another file.
        let (rows, stats) = live.search_rows(&query, limit);
        let took = started.elapsed().as_micros();
        for row in &rows {
            println!(
                "{:>10}  {:>16}  {}",
                size_label(row.size),
                fmt_time(row.mtime),
                row.path
            );
        }
        println!(
            "  {} hit(s) · {} candidate(s) · {}",
            rows.len(),
            num(stats.candidates as u64),
            us(took)
        );
    }

    shutdown.store(true, Ordering::Relaxed);
    let _ = writer.join();
    0
}

/// Turn changed paths into identity-resolved changes.
///
/// Stat-ing the *end state* rather than interpreting event kinds is what makes
/// this robust: FSEvents coalesces, inotify duplicates, and neither reports both
/// halves of a rename consistently. Two `lstat` calls per path is the entire
/// cost of an event; everything else is an index lookup.
fn reconcile_batch(
    live: &LiveIndex,
    root: &Path,
    paths: &[PathBuf],
    excludes: &fastfind_platform::Excludes,
) -> Vec<Change> {
    live.read(|snap| reconcile_against(snap, root, paths, excludes))
}

/// The same reconciliation, against a snapshot the caller already holds.
///
/// Split out because `resume_index` has a `Snapshot` before it has a
/// `LiveIndex`: the journal replay has to be reconciled before `apply` can run,
/// and building the `LiveIndex` first would mean holding the write lock across
/// a few hundred `lstat` calls.
fn reconcile_against(
    snap: &Snapshot,
    root: &Path,
    paths: &[PathBuf],
    excludes: &fastfind_platform::Excludes,
) -> Vec<Change> {
    let mut removes: Vec<Change> = Vec::new();
    let mut upserts: Vec<(usize, Change)> = Vec::new();

    // One `lstat` for the whole batch, and the rule the walk applies when it
    // decides not to descend: a path on another device, or a second view of this
    // one, is not part of this tree.
    //
    // This function used to take every path it was handed. The live watcher
    // listens on `/` and FSEvents matches by path, not by mount boundary, so the
    // events for a mounted disk image arrived here with inode 2 — which is what
    // `/` is — and `upsert` matched the root by FRN and renamed it. Every file
    // below the mount point then had a parent that was never indexed, so each one
    // became a root of its own. A day of that left the index with 1,147 roots and
    // a root node named after the volume; `walk.rs` has refused these paths since
    // `6e99b6c`, and this is the same rule, in the place that was missing it.
    //
    // `None` when the root itself cannot be stat-ed: then there is nothing to
    // compare against, and the batch has to be applied as-is — its removals are
    // still real.
    let root_dev = fastfind_platform::stat_path(root).ok().map(|e| e.dev);

    #[cfg(windows)]
    let use_frn = is_mft_snapshot(root, snap);
    #[cfg(windows)]
    let mut linked = std::collections::BTreeSet::new();
    for path in paths {
        // The scan skipped this subtree, so the index has nothing for it — and
        // without this check the watcher would put it back on the next event,
        // which makes an exclusion hold only until someone writes a file. The
        // removal is what makes it take effect on an index that was built
        // before the setting existed, the same way `catch_up` does it.
        if excludes.matches(path) {
            if let Some(node) = snap.resolve_path(path.to_string_lossy().as_bytes()) {
                if !snap.table.is_deleted(node) {
                    removes.push(Change::Remove {
                        frn: snap.table.frn[node as usize],
                    });
                }
            }
            continue;
        }
        match fastfind_platform::stat_path(path) {
            Ok(e) => {
                #[cfg(windows)]
                let e = if use_frn {
                    use fastfind_platform::windows::file_reference_number;
                    let mut entry = e;
                    let Ok((frn, links)) = fastfind_platform::windows::file_identity(path) else {
                        continue;
                    };
                    let parent = path.parent().unwrap_or(root);
                    let Ok(parent_frn) = file_reference_number(parent) else {
                        continue;
                    };
                    if links > 1
                        || fastfind_platform::mft_record::link_key(frn, 0)
                            .is_some_and(|key| snap.table.node_for_frn(key).is_some())
                    {
                        linked.insert(frn);
                        continue;
                    }
                    entry.frn = frn;
                    entry.parent_frn = parent_frn;
                    entry
                } else {
                    e
                };
                if root_dev.is_some_and(|dev| {
                    fastfind_platform::walk::is_foreign(e.dev, path.as_path(), dev)
                }) {
                    // Not ours. The walk records a mount point itself with a
                    // path-derived id and never descends; skipping it here leaves
                    // that entry alone, which is the same index.
                    continue;
                }
                // The scan root is its own parent; every backend marks a
                // root that way.
                let at_root = path.as_path() == root;
                let parent_frn = if at_root { e.frn } else { e.parent_frn };
                // ...and its name is the *absolute path*, which is what
                // `walk.rs` writes and what `Snapshot::path_of` rebuilds every
                // other path from. `stat_path` reports the last component, so
                // reconciling the root itself would rename it to a bare
                // directory name — the same failure as the mount point in
                // `is_foreign` above, one line away from it: `upsert` matches
                // by FRN, so a root named "tree" is a root named "tree"
                // forever, and every path below it becomes relative.
                //
                // Found by macOS CI: the FSEvents stream reports the watched
                // root itself when it starts, so the first batch renamed the
                // root and the snapshot on disk then failed its own
                // "is this the index of what it claims" check.
                let name = if at_root {
                    root.to_string_lossy().into_owned()
                } else {
                    e.name
                };
                upserts.push((
                    path.components().count(),
                    Change::Upsert {
                        frn: e.frn,
                        parent_frn,
                        name,
                        size: e.size,
                        mtime: e.mtime,
                        ctime: e.ctime,
                        attrs: e.attrs,
                    },
                ));
            }
            Err(_) => {
                // Gone: the inode is no longer obtainable, so resolve the
                // identity through (parent, name) in the index.
                let bytes = path.to_string_lossy();
                if let Some(node) = snap.resolve_path(bytes.as_bytes()) {
                    #[cfg(windows)]
                    if use_frn {
                        let base = snap.table.frn[node as usize] & !0x0000_ffff_0000_0000;
                        if fastfind_platform::mft_record::link_key(base, 0)
                            .is_some_and(|key| snap.table.node_for_frn(key).is_some())
                        {
                            linked.insert(base);
                        }
                    }
                    removes.push(Change::Remove {
                        frn: snap.table.frn[node as usize],
                    });
                }
            }
        }
    }

    #[cfg(windows)]
    if !linked.is_empty() {
        if let Some(reader) = fastfind_platform::ntfs::drive_root(root)
            .and_then(|letter| fastfind_platform::windows::MftRecords::open(letter).ok())
        {
            let mut batch = Vec::new();
            for frn in linked {
                batch.clear();
                if refresh_mft_record(&reader, snap, frn, &mut batch).is_some() {
                    for change in batch.drain(..) {
                        match change {
                            Change::Remove { .. } => removes.push(change),
                            Change::Upsert { .. } => upserts.push((usize::MAX, change)),
                        }
                    }
                }
            }
        }
    }

    // Deletions first. A rename shows up as (old path missing, new path
    // present) sharing one FRN, so the upsert has to win.
    // Then shallow paths first, so `mkdir -p a/b` links in one pass even if
    // the child event arrived before its directory.
    //
    // One correction before that: `rm a && mkdir b` in a single debounce
    // window recycles a's inode, so the batch would both upsert and remove
    // the same identity. If the identity still exists, the removal is stale.
    let alive: std::collections::HashSet<u64> = upserts
        .iter()
        .map(|(_, c)| match c {
            Change::Upsert { frn, .. } => *frn,
            Change::Remove { frn } => *frn,
        })
        .collect();
    fastfind_core::catchup::drop_reused_removals(&mut removes, &alive);

    // A node whose directory is not in the index cannot be reached by any path,
    // and storing it makes it a root of its own. The walk skips directories it
    // cannot read — `/private/var/folders/.../C`, parts of `/private/var/db` —
    // but the watcher is handed their children anyway, and each one became a new
    // top of the tree. That is where the 1,147 roots came from, and the four
    // that reappeared within seconds of the last rebuild were
    // `evt_v12_journalAttr_*.processed` files whose directory is not indexed.
    //
    // A parent in this same batch counts: `mkdir -p a/b` arrives as two paths and
    // they are applied shallow-first. Only upserts count — a removed FRN is about
    // to stop existing.
    let incoming: std::collections::HashSet<u64> = upserts
        .iter()
        .filter_map(|(_, c)| match c {
            Change::Upsert { frn, .. } => Some(*frn),
            Change::Remove { .. } => None,
        })
        .collect();
    upserts.retain(|(_, c)| match c {
        Change::Upsert { parent_frn, .. } => {
            incoming.contains(parent_frn)
                || snap
                    .table
                    .frn_map
                    .get(&snap.table.frn, *parent_frn)
                    .is_some()
        }
        Change::Remove { .. } => true,
    });
    upserts.sort_by_key(|(depth, _)| *depth);
    let mut out = removes;
    out.extend(upserts.into_iter().map(|(_, c)| c));
    out
}

fn cmd_login(argv: &[String]) -> i32 {
    use fastfind_app::login;
    let what = argv.first().map(|s| s.as_str()).unwrap_or("status");
    // Parsed once: the entry records it, and a fallback start has to use the
    // same one or the two would open different indexes.
    let db = Args::parse(argv).db_dir();
    match what {
        "status" => {
            let st = login::status();
            if st.installed {
                println!("on · {}", st.path.display());
                match &st.program {
                    Some(p) if st.program_exists() => println!("  runs {p} --hidden"),
                    // The failure that looks like success: the entry is there,
                    // the binary it names is not, and login starts nothing.
                    Some(p) => println!("  runs {p} --hidden — which no longer exists"),
                    None => println!("  the entry names no program"),
                }
                // The other failure that looks like success: the binary is
                // there too, and launchd never got the job.
                println!("  {}", st.loaded.describe());
                if st.loaded.is_broken() {
                    // Not "run `fastfind login on`": that writes this same file
                    // and then makes this same bootstrap call, so it fails
                    // identically and starts the window directly instead. The
                    // command below is the one thing that has not been tried.
                    match login::load_command() {
                        Some(cmd) => println!("  to load it now, in a Terminal: {cmd}"),
                        None => println!("  it starts at the next login"),
                    }
                    1
                } else {
                    0
                }
            } else {
                println!("off · nothing at {}", st.path.display());
                1
            }
        }
        "on" => match login::enable(&db) {
            Ok(done) => {
                println!("on · {}", done.path.display());
                match done.load_error {
                    None => {
                        println!(
                            "  running now and at every login, with the window hidden — \
                             press the hotkey, not the Dock"
                        );
                        0
                    }
                    // The entry is right and launchd will read it at the next
                    // login. What is missing is *this* session, and "on" has to
                    // mean on: start the window here, then say what happened.
                    Some(why) => {
                        println!("  written; launchd would not take it in this session: {why}");
                        match start_window(&done.ui, &db) {
                            Ok(pid) => {
                                println!(
                                    "  started the window directly (pid {pid}) — \
                                     from the next login launchd does it"
                                );
                                0
                            }
                            Err(e) => {
                                println!("  and starting it directly failed: {e}");
                                1
                            }
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        "off" => match login::disable() {
            Ok(true) => {
                println!("off · removed {}", login::entry().display());
                0
            }
            Ok(false) => {
                println!("off · there was nothing to remove");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        other => {
            eprintln!("login: expected on, off or status, got {other:?}");
            2
        }
    }
}

/// Start the window the way the login entry would have.
///
/// Only reached when launchd refused the job in this session — which happens
/// whenever the caller is not in the Aqua login session, and cannot be fixed
/// from here (see `login::Installed::load_error`). Without this, "on" means
/// "on at the next login", and until then the hotkey does nothing; that is
/// indistinguishable from "login on did not work", because for this session it
/// did not.
fn start_window(ui: &Path, db: &Path) -> Result<u32, String> {
    use std::process::{Command, Stdio};

    // The same file launchd would write to, appended: a UI that dies while
    // starting has to leave the reason somewhere, and this is where a person
    // will look.
    let log = fastfind_app::login::log_path();
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| format!("cannot open {}: {e}", log.display()))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("cannot duplicate the log handle: {e}"))?;

    let mut cmd = Command::new(ui);
    cmd.arg("--hidden").arg("--db").arg(db);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    let child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", ui.display()))?;
    let pid = child.id();

    // "Started" is not "running". The lock is the same test `doctor` uses, and
    // it turns true only once the window has claimed the index.
    for _ in 0..60 {
        if fastfind_app::single::window_is_open(db) {
            return Ok(pid);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "it started (pid {pid}) but no window claimed the index in 3 s — see {}",
        log.display()
    ))
}

fn cmd_config(argv: &[String]) -> i32 {
    use fastfind_app::config;
    let args = Args::parse(argv);
    let db = args.db_dir();
    let path = config::path(&db);

    match args.pos.len() {
        // Read: the file, then every setting it holds, then what is wrong with
        // it. Printing the path first is the point — half of "where do I change
        // the hotkey" is "where is the file".
        0 => {
            let cfg = config::Config::load(&db);
            println!("{}", path.display());
            if !path.exists() {
                println!("  (absent — defaults apply)");
            }
            println!("  theme = {}", cfg.theme.as_str());
            println!(
                "  language = {}",
                cfg.language.as_deref().unwrap_or("system (default)")
            );
            match &cfg.hotkey {
                Some(h) => println!("  hotkey = {h}"),
                None => println!("  hotkey = (default)"),
            }
            match cfg.content_interval {
                Some(n) if n == 0 => println!("  content-interval = 0 (never)"),
                Some(n) => println!("  content-interval = {n}"),
                None => println!("  content-interval = (default {DEFAULT_CONTENT_INTERVAL})"),
            }
            match cfg.save_interval {
                Some(n) => println!("  save-interval = {n}"),
                None => println!("  save-interval = (default {DEFAULT_SAVE_INTERVAL})"),
            }
            // Shown expanded, because that is the path the walk compares
            // against: `~/build` in the file is `/Users/me/build` in the check,
            // and a prefix test against the unexpanded string never matches.
            if cfg.exclude.is_empty() {
                println!("  exclude = (nothing)");
            } else {
                for p in cfg.excludes(home().as_deref()) {
                    println!("  exclude = {}", p.display());
                }
            }
            for key in &cfg.unknown {
                println!(
                    "  unknown setting {key:?} (known: {})",
                    config::known().join(", ")
                );
            }
            0
        }
        1 if args.has("clear") => {
            // `config exclude --clear` is the only key with a clear path, and
            // it is a separate command rather than `exclude ""` because an
            // empty value would leave a line in the file that parses to nothing.
            if !args.pos[0].eq_ignore_ascii_case("exclude") {
                eprintln!("config: --clear is only for `exclude`");
                return 2;
            }
            match config::clear_excludes(&db) {
                Ok(p) => {
                    println!("exclude = (nothing) · {}", p.display());
                    println!("  restart the daemon for it to take effect");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        1 => {
            eprintln!("config: expected a value — `fastfind config hotkey cmd+alt+f`");
            2
        }
        _ => {
            let key = &args.pos[0];
            let value = args.pos[1..].join(" ");
            match config::set(&db, key, &value) {
                Ok(path) => {
                    println!("{key} = {value} · {}", path.display());
                    // The running window registered the old key at startup and
                    // has no way to be told about a file that changed; saying
                    // so is cheaper than a reload path nobody asked for.
                    println!("  restart the window for it to take effect");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
    }
}

/// `HH:MM:SS` for the log lines `watch` prints as changes arrive.
fn clock() -> String {
    let now = now_unix();
    let t = fastfind_platform::time::local_time(now)
        .unwrap_or_else(|| fastfind_platform::time::utc_time(now));
    format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second)
}

/// FRNs carried by more than one node.
///
/// Split out of `verify` so it can be tested without a filesystem: the check
/// that matters is arithmetic on a column, and the way to keep it honest is to
/// hand it a column with a known answer.
struct FrnDuplicates {
    /// Distinct FRNs that appear more than once.
    groups: usize,
    /// Nodes that are not the first holder of their FRN, i.e. the ones that
    /// would be silently shadowed in the FRN map.
    nodes: usize,
    /// Up to three offending FRNs, for the message.
    samples: Vec<u64>,
}

impl FrnDuplicates {
    fn is_empty(&self) -> bool {
        self.nodes == 0
    }
}

fn duplicate_frns(frn: &[u64]) -> FrnDuplicates {
    const SAMPLES: usize = 3;
    let mut sorted: Vec<u64> = frn.iter().copied().filter(|f| *f != 0).collect();
    sorted.sort_unstable();
    let mut out = FrnDuplicates {
        groups: 0,
        nodes: 0,
        samples: Vec::new(),
    };
    let mut prev: Option<u64> = None;
    let mut counted = false;
    for &f in &sorted {
        if Some(f) == prev {
            out.nodes += 1;
            // `groups` counts distinct FRNs, so a run of three advances it
            // once, not twice.
            if !counted {
                out.groups += 1;
                if out.samples.len() < SAMPLES {
                    out.samples.push(f);
                }
                counted = true;
            }
        } else {
            counted = false;
        }
        prev = Some(f);
    }
    out
}

fn cmd_verify(argv: &[String]) -> i32 {
    let args = Args::parse(argv);
    let db = args.db_dir();
    let dir = find_index_dir(&db, args.flag("volume"));
    let snap_path = native_dir(&dir).join("snapshot.bin");
    let mut snap = match load_snapshot(&dir) {
        Ok((s, _)) => s,
        Err(e) => {
            eprintln!("no usable index at {}: {e}", snap_path.display());
            return 1;
        }
    };
    // A persisted delta is legitimate (a save does not rebuild), but its nodes
    // have no postings yet, so normalise before checking the invariants.
    if !snap.delta.is_empty() || snap.tombs > 0 {
        println!(
            "note: {} node(s) awaiting rebuild, {} tombstone(s); normalising first",
            snap.delta.len(),
            snap.tombs
        );
        snap.compact();
    }

    let mut problems = 0;
    let n = snap.table.len();
    for node in 0..n {
        let p = snap.table.parent[node];
        if p != fastfind_core::NODE_NONE && (p as usize) >= n {
            eprintln!("node {node}: parent {p} out of range");
            problems += 1;
        }
        // Every chain must terminate; a cycle would hang path reconstruction.
        let mut cur = node as u32;
        let mut hops = 0;
        loop {
            let p = snap.table.parent[cur as usize];
            if p == fastfind_core::NODE_NONE || p == cur {
                break;
            }
            cur = p;
            hops += 1;
            if hops > 4096 {
                eprintln!("node {node}: parent chain too deep (possible cycle)");
                problems += 1;
                break;
            }
        }
        let nid = snap.table.name[node];
        if (nid as usize) >= snap.names.len() {
            eprintln!("node {node}: name id {nid} out of range");
            problems += 1;
        }
        // Depth is stored, not derived, so it can drift. It is part of the
        // ranking key, which makes a wrong value a wrong answer rather than a
        // cosmetic bug.
        let want = if p == fastfind_core::NODE_NONE || (p as usize) >= n {
            0
        } else {
            snap.table.depth[p as usize].saturating_add(1)
        };
        if snap.table.depth[node] != want {
            eprintln!(
                "node {node}: depth {} but parent {p} has {}",
                snap.table.depth[node], snap.table.depth[p as usize]
            );
            problems += 1;
        }
    }

    // Two nodes may not share an FRN.
    //
    // The FRN is the identity everything else keys on: `upsert` looks a node up
    // by it, `link_parents` resolves a parent by it, the FRN map is a
    // single-slot open-addressed table. So a duplicate does not "mostly work" —
    // the later node wins and the earlier one's name, size and parent are gone,
    // with nothing in the index to say so.
    //
    // This is not hypothetical. Indexing `/` on a Mac with a mounted disk image
    // produced an index whose root node was named after the mount point: every
    // volume's root is inode 2, the mount point's entry was keyed by its own
    // inode, and `upsert` matched the root. Nothing downstream could tell — the
    // index was internally consistent, just wrong about what its root was
    // called. A sort and a scan is the whole check.
    //
    // FRN 0 is exempt: it means "no identity", it is never entered in the map,
    // and several synthetic nodes can legitimately carry it.
    let dups = duplicate_frns(&snap.table.frn);
    if !dups.is_empty() {
        eprintln!(
            "{} node(s) share an FRN with another node, in {} group(s)",
            dups.nodes, dups.groups
        );
        for &f in &dups.samples {
            let who: Vec<String> = (0..n)
                .filter(|&i| snap.table.frn[i] == f)
                .map(|i| String::from_utf8_lossy(snap.names.get(snap.table.name[i])).into_owned())
                .collect();
            eprintln!("  frn {f}: {who:?}");
        }
        problems += 1;
    }

    // Every node must be reachable from a root, and every node must appear in
    // exactly one name posting list.
    let mut seen = vec![false; n];
    let children = fastfind_core::table::ChildrenIndex::build(&snap.table);
    let mut stack: Vec<u32> = snap.roots.clone();
    while let Some(node) = stack.pop() {
        if seen[node as usize] {
            continue;
        }
        seen[node as usize] = true;
        for &c in children.children(node) {
            if !seen[c as usize] {
                stack.push(c);
            }
        }
    }
    let orphans = seen.iter().filter(|s| !**s).count();
    if orphans > 0 {
        eprintln!("{orphans} node(s) unreachable from any root");
        problems += orphans as i32;
    }

    let mut posted = 0usize;
    for nid in 0..snap.names.len() as u32 {
        posted += snap.index.nodes_with_name(nid).len();
    }
    if posted != n {
        eprintln!("name postings cover {posted} nodes, table has {n}");
        problems += 1;
    }

    // The trigram index is a delta-encoded byte stream now, so a decode that is
    // off by one byte would still produce ascending ids and plausible counts —
    // the only way to know is to check that every posted name actually contains
    // the trigram it is filed under. This is linear in the postings and it is
    // what makes "all postings consistent" true for both structures.
    let mut bad_trigrams = 0usize;
    for i in 0..snap.index.trigram_count() {
        let key = snap.index.trigram_at(i);
        let tri = [
            ((key >> 16) & 0xff) as u8,
            ((key >> 8) & 0xff) as u8,
            (key & 0xff) as u8,
        ];
        let mut prev: Option<u32> = None;
        for nid in snap.index.posting_list(i) {
            if prev.is_some_and(|p| nid <= p) {
                bad_trigrams += 1;
                break;
            }
            prev = Some(nid);
            let name = fastfind_core::model::fold_bytes(snap.names.get(nid));
            if !name.windows(3).any(|w| w == tri) {
                bad_trigrams += 1;
                break;
            }
        }
    }
    if bad_trigrams > 0 {
        eprintln!("{bad_trigrams} trigram posting list(s) do not match the names they list");
        problems += 1;
    }

    // Subtree ranges: every directory must own a contiguous run, and every node
    // in that run must actually be one of its descendants.
    let dirs = (0..n).filter(|&x| snap.table.is_dir_node(x as u32)).count();
    if snap.dir_end.len() != dirs {
        eprintln!(
            "subtree ranges cover {} dirs, table has {dirs}",
            snap.dir_end.len()
        );
        problems += 1;
    }
    for &(dir, end) in &snap.dir_end {
        if end as usize > n || end <= dir {
            eprintln!("dir {dir}: subtree range {dir}..{end} is out of bounds");
            problems += 1;
            continue;
        }
        for node in (dir as usize + 1)..end as usize {
            let mut cur = node as u32;
            let mut ok = false;
            for _ in 0..4096 {
                let p = snap.table.parent[cur as usize];
                if p == cur || p == fastfind_core::NODE_NONE {
                    break;
                }
                cur = p;
                if cur == dir {
                    ok = true;
                    break;
                }
            }
            if !ok {
                eprintln!("node {node} is inside {dir}..{end} but not under dir {dir}");
                problems += 1;
                break;
            }
        }
    }

    if problems == 0 {
        println!(
            "ok · {} nodes · {} roots · {} names · all chains terminate, all postings consistent",
            num(n as u64),
            snap.roots.len(),
            num(snap.names.len() as u64)
        );
        0
    } else {
        eprintln!("{problems} problem(s) found");
        1
    }
}

// -------------------------------------------------------------- helpers ----

fn print_json(resp: &SearchResponse, load_us: Option<u128>) {
    let mut out = String::from("{\"results\":[");
    for (i, r) in resp.results.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let matched: Vec<&str> = r
            .matched
            .iter()
            .map(|m| match m {
                MatchedField::Name => "name",
                MatchedField::Content => "content",
            })
            .collect();
        out.push_str(&format!(
            "{{\"path\":\"{}\",\"name\":\"{}\",\"file_id\":{},\"score\":{:.6},\"matched\":[{}],\"snippet\":{},\"size\":{},\"modified_at\":{},\"is_dir\":{}{}}}",
            escape(&r.path),
            escape(&r.name),
            r.file_id,
            r.score,
            matched
                .iter()
                .map(|m| format!("\"{m}\""))
                .collect::<Vec<_>>()
                .join(","),
            match &r.snippet {
                Some(s) => format!("\"{}\"", escape(s)),
                None => "null".to_string(),
            },
            r.size.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
            r.modified_at.map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
            r.is_dir,
            // Present only when true: the field is a warning, and a `false` in
            // every row of every response is noise for a consumer that only
            // reads it to decide whether to grey a row out.
            if r.volume_missing {
                ",\"volume_missing\":true"
            } else {
                ""
            }
        ));
    }
    let warnings: Vec<String> = resp
        .warnings
        .iter()
        .map(|w| format!("\"{}\"", escape(w)))
        .collect();
    out.push_str(&format!(
        "],\"mode\":\"{}\",\"candidates\":{},\"took_ms\":{:.3},\"load_us\":{},\"warnings\":[{}]}}",
        resp.mode.as_str(),
        resp.candidates,
        resp.took_ms,
        match load_us {
            Some(v) => v.to_string(),
            None => "null".to_string(),
        },
        warnings.join(",")
    ));
    println!("{out}");
}

fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn fnv32(b: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &c in b {
        h ^= c as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Directory holding the native index for one volume.
///
/// The layout separates the two engines (doc §8): `native-index/` can be
/// rebuilt from the filesystem in seconds, `content-index/` cannot, and a
/// corrupt content index must never force a native rebuild. Older builds wrote
/// `snapshot.bin` / `checkpoint.bin` directly in the volume directory; the
/// first call moves them in, so an existing index keeps working.
/// Directories that are never worth extracting text from: version control
/// internals, build output and dependency caches. They hold orders of magnitude
/// more files than the user's own documents, and almost none of them are text
/// the user wrote.
fn is_noise_dir(name: &[u8]) -> bool {
    const NOISE: [&[u8]; 9] = [
        b".git",
        b".svn",
        b".hg",
        b"node_modules",
        b"target",
        b".cache",
        b"__pycache__",
        b".venv",
        b"dist",
    ];
    NOISE.iter().any(|n| n.eq_ignore_ascii_case(name))
}

fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn size_label(size: u64) -> String {
    if size == SIZE_UNKNOWN {
        "-".to_string()
    } else {
        human_bytes(size)
    }
}

fn ms(d: std::time::Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.2} s", d.as_secs_f64())
    } else {
        format!("{} ms", d.as_millis())
    }
}

fn us(us: u128) -> String {
    if us >= 1000 {
        format!("{:.2} ms", us as f64 / 1000.0)
    } else {
        format!("{us} µs")
    }
}

fn ns(n: u128) -> String {
    if n >= 1_000_000 {
        format!("{:.2} ms", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{:.1} µs", n as f64 / 1000.0)
    } else {
        format!("{n} ns")
    }
}

/// A stored timestamp, in the machine's own time zone.
///
/// Every number in this project is a Unix timestamp, which is time-zone-free.
/// The conversion to a calendar date used to be done arithmetically from the
/// epoch, which printed UTC: on a machine at GMT+8 every file looked eight
/// hours older than it was, and `stats` reported a freshly rebuilt index as
/// having been built at 14:46 when it was 22:46. Nothing depended on it, so it
/// survived until it cost an hour of confusing a new index for an old one.
fn fmt_time(ts: i64) -> String {
    if ts == TIME_UNKNOWN {
        return "-".to_string();
    }
    let t = fastfind_platform::time::local_time(ts)
        .unwrap_or_else(|| fastfind_platform::time::utc_time(ts));
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute
    )
}

struct Args {
    pos: Vec<String>,
    flags: Vec<(String, String)>,
}

impl Args {
    fn parse(argv: &[String]) -> Args {
        let mut pos = Vec::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            if let Some(rest) = a.strip_prefix("--") {
                if let Some((k, v)) = rest.split_once('=') {
                    flags.push((k.to_string(), v.to_string()));
                } else if rest == "heap" {
                    flags.push((rest.to_string(), "true".to_string()));
                } else if i + 1 < argv.len() && !argv[i + 1].starts_with('-') {
                    flags.push((rest.to_string(), argv[i + 1].clone()));
                    i += 1;
                } else {
                    flags.push((rest.to_string(), "true".to_string()));
                }
            } else if a == "-n" && i + 1 < argv.len() {
                flags.push(("n".to_string(), argv[i + 1].clone()));
                i += 1;
            } else {
                pos.push(a.clone());
            }
            i += 1;
        }
        Args { pos, flags }
    }

    fn flag(&self, key: &str) -> Option<&str> {
        self.flags
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn has(&self, key: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == key)
    }

    fn db_dir(&self) -> PathBuf {
        self.flag("db")
            .map(PathBuf::from)
            .unwrap_or_else(default_db)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn heap_switch_does_not_consume_the_following_root() {
        let args =
            super::Args::parse(&["--heap", "/tmp/root", "--db", "/tmp/db"].map(str::to_string));
        assert!(args.has("heap"));
        assert_eq!(args.pos, ["/tmp/root"]);
        assert_eq!(args.flag("db"), Some("/tmp/db"));
    }
    use super::*;

    /// A burst is what broke the cap. `cargo build` writes thousands of files
    /// in a minute, and the gate used to look only every five — so the log ran
    /// 30% past the budget it exists to enforce, and `doctor` reported a number
    /// that needed explaining.
    #[test]
    fn a_log_that_crosses_the_cap_is_rewritten_without_waiting_the_interval() {
        let interval = DEFAULT_SAVE_INTERVAL;
        // Under the budget, nothing is written however long it has been: that
        // is the trade the change log exists to make.
        assert!(!save_due(
            100,
            8_000,
            0,
            Duration::from_secs(3_600),
            interval
        ));
        // At the cap, a minute is enough — the interval is not consulted.
        assert!(save_due(DELTA_MAX_CHANGES, 0, 0, CAP_SAVE_GAP, interval));
        // A long `--save-interval` does not hold the cap hostage either. That
        // is the regression: 300 s of it, and 78,340 records in the log.
        assert!(save_due(DELTA_MAX_CHANGES, 0, 0, CAP_SAVE_GAP, 3_600));
        // And the byte gate is a cap too — long names, fewer records.
        assert!(save_due(0, DELTA_MAX_BYTES, 0, CAP_SAVE_GAP, interval));
        // Just under both, the same elapsed time changes nothing.
        assert!(!save_due(
            DELTA_MAX_CHANGES - 1,
            DELTA_MAX_BYTES - 1,
            0,
            CAP_SAVE_GAP,
            interval
        ));
    }

    /// The cap buys a minute, not an exemption. A build that crosses it twice
    /// in ten seconds must not rewrite 289 MB twice.
    #[test]
    fn the_cap_still_leaves_a_minute_between_rewrites() {
        let interval = DEFAULT_SAVE_INTERVAL;
        let over = DELTA_MAX_CHANGES * 2;
        assert!(!save_due(over, 0, 0, Duration::from_secs(10), interval));
        assert!(!save_due(
            over,
            0,
            0,
            CAP_SAVE_GAP - Duration::from_secs(1),
            interval
        ));
        assert!(save_due(over, 0, 0, CAP_SAVE_GAP, interval));
    }

    /// `--save-min-changes` is a test knob, not a bound: it must not inherit the
    /// cap's shortcut, or a test that waits for a save would see one arrive
    /// early and could not tell a rewrite from a race.
    #[test]
    fn the_min_changes_override_waits_out_the_interval() {
        let interval = DEFAULT_SAVE_INTERVAL;
        assert!(!save_due(10, 0, 10, Duration::from_secs(1), interval));
        assert!(save_due(10, 0, 10, Duration::from_secs(interval), interval));
    }

    /// Progress has to say something *immediately*, and then not flood.
    ///
    /// The first case is the one that matters and the one a naive
    /// "print every 250 ms" gets wrong: a scan of a small tree finishes in
    /// under 250 ms, so it would print nothing at all — and "started, then
    /// silence" is indistinguishable from a hung index in the window that is
    /// waiting for it.
    #[test]
    fn progress_prints_at_once_then_waits_for_the_interval() {
        let mut p = Progress::new(true);
        let t0 = Instant::now();
        assert!(p.due(t0), "the first entry must print");
        assert!(!p.due(t0 + Duration::from_millis(10)));
        assert!(!p.due(t0 + Duration::from_millis(249)));
        assert!(p.due(t0 + Duration::from_millis(250)));
        assert!(!p.due(t0 + Duration::from_millis(400)));
        assert!(p.due(t0 + Duration::from_millis(500)));
    }

    /// Off means off. The window passes the flag; `index` run by hand does not,
    /// and a progress line on every manual build is noise in a report that is
    /// meant to be read at the end.
    #[test]
    fn progress_prints_nothing_when_it_is_not_asked_for() {
        let mut p = Progress::new(false);
        let t0 = Instant::now();
        for ms in [0, 250, 500, 10_000] {
            assert!(!p.due(t0 + Duration::from_millis(ms)), "at {ms} ms");
        }
    }

    /// The help and the parsers must agree, and the only way to keep them
    /// agreeing is for there to be one number. This test is the enforcement:
    /// every default the help prints has to be the constant the parser reads.
    ///
    /// It is not decoration. `--limit` was printed as 2,000 for content for a
    /// whole round after the code moved to 50,000, and `--save-interval` as 10
    /// after it moved to 300 — both because the help held its own copy.
    #[test]
    fn the_help_prints_the_defaults_the_parsers_use() {
        let text = usage_text();
        let expected = [
            format!("max results (default {DEFAULT_LIMIT})"),
            // Content has no default bound, and the help has to say so rather
            // than leave the old number behind.
            "content: stop after n text files (default: no limit".to_string(),
            format!("(default {}MB)", DEFAULT_MAX_BYTES >> 20),
            format!("(default {}MB)", DEFAULT_MAX_TEXT >> 20),
            format!("snapshot rewrites (default {DEFAULT_SAVE_INTERVAL})"),
            format!("idle this long (default {DEFAULT_WATCH_TIMEOUT})"),
            format!("(default {DEFAULT_CONTENT_INTERVAL}, 0 = never)"),
            format!("bench iterations (default {DEFAULT_BENCH_ITERATIONS})"),
        ];
        for needle in &expected {
            assert!(text.contains(needle), "help is missing {needle:?}:\n{text}");
        }
        // `--limit` appears once per mode, and both have to carry a default
        // that exists in the constants above.
        assert_eq!(
            text.matches("--limit <n>").count(),
            2,
            "one line for search, one for content"
        );
        assert!(
            !text.contains("default 2000") && !text.contains("default 10)"),
            "a stale default survived:\n{text}"
        );
    }

    #[test]
    fn unique_frns_report_nothing() {
        let d = duplicate_frns(&[7, 1, 2, 3]);
        assert!(d.is_empty());
        assert_eq!((d.groups, d.nodes), (0, 0));
        assert!(d.samples.is_empty());
    }

    #[test]
    fn a_shared_frn_is_one_group_of_the_extra_holders() {
        // The shape of the mount-point bug: two nodes, one FRN, the second
        // silently overwriting the first.
        let d = duplicate_frns(&[2, 5, 2]);
        assert_eq!(d.groups, 1);
        assert_eq!(d.nodes, 1, "one node is the extra holder, not two");
        assert_eq!(d.samples, vec![2]);
    }

    #[test]
    fn a_triple_counts_once() {
        let d = duplicate_frns(&[9, 9, 9]);
        assert_eq!((d.groups, d.nodes), (1, 2));
    }

    #[test]
    fn frn_zero_is_not_an_identity() {
        // Synthetic nodes carry 0; several of them at once is normal, and the
        // map never stores it.
        let d = duplicate_frns(&[0, 0, 0, 4]);
        assert!(d.is_empty());
    }

    /// The firmlink is on the same device as `/` and its inode is 2 — the same
    /// number `/` has. The walk refuses it; the live reconcile used to take it,
    /// and `upsert` matches on FRN, so the entry renamed the root.
    ///
    /// `/System/Volumes/Data` is a real path on every APFS Mac, so this is the
    /// input the watcher actually delivers, not a synthetic one.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_firmlink_is_not_reconciled_into_the_tree() {
        let firmlink = Path::new("/System/Volumes/Data");
        assert!(
            fastfind_platform::stat_path(firmlink).is_ok(),
            "this test needs /System/Volumes/Data to exist"
        );

        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(2, 2, "/", 0, 0, 0, fastfind_core::ATTR_DIRECTORY);
        b.upsert(5, 2, "Users", 0, 0, 0, fastfind_core::ATTR_DIRECTORY);
        let snap = b.finish();

        let changes = reconcile_against(
            &snap,
            Path::new("/"),
            &[firmlink.to_path_buf()],
            &Default::default(),
        );
        assert!(
            changes.is_empty(),
            "the firmlink was reconciled into the tree: {changes:?}"
        );

        // The control: a path that is ours still reconciles, so the filter is
        // not "ignore the whole batch".
        let changes = reconcile_against(
            &snap,
            Path::new("/"),
            &[PathBuf::from("/Users")],
            &Default::default(),
        );
        assert_eq!(changes.len(), 1, "{changes:?}");
    }

    /// A file whose directory is not in the index cannot be reached by any path.
    /// Storing it makes it a root, and the walk skips directories it cannot read
    /// while the watcher is still handed their children — that is where the
    /// 1,147 roots came from.
    #[test]
    fn a_file_whose_directory_is_not_indexed_does_not_become_a_root() {
        let base = std::env::temp_dir().join(format!("ff-orphan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/x.txt"), b"x").unwrap();

        let root = fastfind_platform::stat_path(&base).unwrap();
        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(
            root.frn,
            root.frn,
            base.to_str().unwrap(),
            0,
            0,
            0,
            fastfind_core::ATTR_DIRECTORY,
        );
        let snap = b.finish();

        let file = base.join("sub/x.txt");
        let changes = reconcile_against(
            &snap,
            &base,
            std::slice::from_ref(&file),
            &Default::default(),
        );
        assert!(
            changes.is_empty(),
            "a node with no parent in the table became a root: {changes:?}"
        );

        // The control: once the directory is indexed, the same file is kept, so
        // this is a filter and not a blanket skip.
        let sub = fastfind_platform::stat_path(&base.join("sub")).unwrap();
        let mut b = IndexBuilder::from_snapshot(&snap);
        b.upsert(
            sub.frn,
            root.frn,
            "sub",
            0,
            0,
            0,
            fastfind_core::ATTR_DIRECTORY,
        );
        let snap = b.finish();
        let changes = reconcile_against(&snap, &base, &[file], &Default::default());
        assert_eq!(changes.len(), 1, "{changes:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The root's name is its absolute path — `walk.rs` writes it that way and
    /// `Snapshot::path_of` rebuilds every other path from it. `stat_path`
    /// reports the last component, so a batch containing the root path used to
    /// rename the root to a bare directory name.
    ///
    /// macOS delivers the watched root itself to the stream on start-up, which
    /// is how this surfaced: the daemon renamed the root, saved, and then
    /// `content` refused the snapshot because it no longer described the tree
    /// it claimed to.
    #[test]
    fn reconciling_the_root_does_not_rename_it() {
        let base = std::env::temp_dir().join(format!("ff-rootname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let root = fastfind_platform::stat_path(&base).unwrap();

        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(
            root.frn,
            root.frn,
            base.to_str().unwrap(),
            0,
            0,
            0,
            fastfind_core::ATTR_DIRECTORY,
        );
        let snap = b.finish();

        let changes = reconcile_against(
            &snap,
            &base,
            std::slice::from_ref(&base),
            &Default::default(),
        );
        assert_eq!(changes.len(), 1, "{changes:?}");
        match &changes[0] {
            Change::Upsert {
                name, parent_frn, ..
            } => {
                assert_eq!(
                    name,
                    base.to_str().unwrap(),
                    "the root was renamed to its last component"
                );
                assert_eq!(*parent_frn, root.frn, "a root is its own parent");
            }
            other => panic!("expected an upsert, got {other:?}"),
        }

        // And a child keeps its own name — the rule is about the root only.
        std::fs::write(base.join("child.txt"), b"x").unwrap();
        let changes =
            reconcile_against(&snap, &base, &[base.join("child.txt")], &Default::default());
        match &changes[0] {
            Change::Upsert { name, .. } => assert_eq!(name, "child.txt"),
            other => panic!("expected an upsert, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn every_group_is_counted_but_only_three_are_named() {
        let d = duplicate_frns(&[1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
        assert_eq!(d.groups, 5);
        assert_eq!(d.nodes, 5);
        assert_eq!(
            d.samples.len(),
            3,
            "the message names three and counts the rest"
        );
    }

    /// The number that `--limit` used to swallow has to be the same number the
    /// pass would have considered: same noise rule, same extension rule. If the
    /// two disagree, `covered + not indexed` stops being the size of the corpus
    /// and the new line is worse than no line.
    #[test]
    fn the_unreached_count_uses_the_pass_rules() {
        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(2, 2, "/", 0, 0, 0, fastfind_core::ATTR_DIRECTORY);
        b.upsert(3, 2, "docs", 0, 0, 0, fastfind_core::ATTR_DIRECTORY);
        b.upsert(4, 3, "a.txt", 10, 0, 0, 0);
        b.upsert(5, 3, "b.md", 10, 0, 0, 0);
        b.upsert(6, 3, "c.bin", 10, 0, 0, 0);
        // A noise directory: its subtree is skipped, not walked.
        b.upsert(7, 2, ".git", 0, 0, 0, fastfind_core::ATTR_DIRECTORY);
        b.upsert(8, 7, "HEAD.txt", 10, 0, 0, 0);
        let snap = b.finish();

        assert_eq!(
            count_unreached_text(&snap, 0, snap.table.len() as u32),
            2,
            "a.txt and b.md only: .bin is not text, .git is skipped"
        );
        // Starting past a.txt counts what a pass that stopped there would leave.
        assert_eq!(count_unreached_text(&snap, 3, snap.table.len() as u32), 1);
        assert_eq!(
            count_unreached_text(&snap, snap.table.len() as u32, snap.table.len() as u32),
            0
        );
    }
}
