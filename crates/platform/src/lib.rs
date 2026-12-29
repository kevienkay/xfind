//! Platform backends.
//!
//! The contract is deliberately narrow: hand the core a stream of
//! `(frn, parent_frn, name, size, times, attrs)` records. Everything above this
//! line is platform-agnostic; everything below it is native.
//!
//! | platform | identity          | initial enumeration     | change stream            |
//! |----------|-------------------|-------------------------|--------------------------|
//! | Windows  | NTFS FRN (u64)    | `FSCTL_ENUM_USN_DATA`   | `FSCTL_READ_USN_JOURNAL` |
//! | macOS    | `(st_dev, st_ino)`| `readdir` walk          | FSEvents (Phase 4)       |
//! | Linux    | `(st_dev, st_ino)`| `readdir` walk          | inotify (Phase 4)        |
//!
//! The Windows path is not "the same thing but faster": it does not touch the
//! directory tree at all. That is the entire performance story, and it is also
//! why Windows gets a different (and better) consistency model than the others.

use std::io;
use std::path::Path;

pub mod time;

pub mod walk;

pub mod watch;

/// Replaying the FSEvents journal: what changed while the process was not
/// running. macOS only — the other platforms have `usn.rs` (Windows) and the
/// pruned walk (Linux, which has no persistent journal).
#[cfg(target_os = "macos")]
pub mod fsevents;

/// Windows-format parsing with no Win32 calls behind it: `USN_RECORD` layout and
/// drive-letter paths. Compiled on every platform so the offsets are exercised
/// by `cargo test` on macOS and Linux, not only on a Windows runner.
pub mod ntfs;

/// The other half of the same job: decoding one `$MFT` FILE record, which is
/// where `size:` and `modified:` come from on Windows. Pure byte work, so it is
/// tested on every platform for the same reason `ntfs` is.
pub mod mft_record;

#[cfg(windows)]
pub mod windows;

#[cfg(unix)]
pub mod posix;
pub mod volumes;

pub use walk::{catch_up, stat_path, CatchUpReport, OwnedEntry};

/// One file, as delivered by a platform backend.
///
/// Borrowed on purpose: at 10M records, one `String` per file is 240 MB of
/// allocator churn we do not need.
pub struct Entry<'a> {
    /// Stable identity. NTFS: 64-bit file reference number. POSIX: `st_ino`.
    pub frn: u64,
    /// Parent identity, same domain as `frn`. Equal to `frn` for a volume root.
    pub parent_frn: u64,
    pub name: &'a str,
    /// `SIZE_UNKNOWN` when the backend cannot provide it without extra I/O.
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub attrs: u32,
}

/// Metadata for one path, without any knowledge of the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMetadata {
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub attrs: u32,
}

impl FileMetadata {
    pub fn is_dir(&self) -> bool {
        self.attrs & fastfind_core::ATTR_DIRECTORY != 0
    }
}

/// A live change registration.
///
/// The backend deliberately reports *paths*, not operations: FSEvents coalesces
/// events, inotify duplicates them, and neither reports both halves of a rename
/// reliably. Stat-ing the end state is immune to all of that, and it is also
/// what lets a rename keep its identity (the FRN is unchanged, so the update is
/// a no-op on the primary key).
pub struct ChangeStream {
    inner: watch::Watch,
}

impl ChangeStream {
    /// Block for the first event, then collect until the tree is quiet for
    /// `quiet` (bounded by `max`). Returns `None` on timeout.
    pub fn recv_batch(
        &self,
        first_timeout: Option<std::time::Duration>,
        quiet: std::time::Duration,
        max: std::time::Duration,
    ) -> Option<Vec<std::path::PathBuf>> {
        self.inner.recv_batch(first_timeout, quiet, max)
    }
}

/// The unified backend interface from the architecture doc (§9).
///
/// Three methods, because those are the three things the index actually needs:
/// an initial enumeration, a change stream, and a way to resolve one path. The
/// implementations are *not* required to have the same cost model — Windows
/// enumerates the MFT and reads the USN journal, POSIX walks and watches — and
/// the trait makes no attempt to hide that. What it does guarantee is that
/// `crates/core` never learns which one it is talking to.
pub trait FilesystemIndexer {
    /// Enumerate everything under `root`, streaming records to `cb`.
    fn initial_scan(&self, root: &Path, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport>;

    /// Register for changes under `root`.
    fn watch_changes(&self, root: &Path) -> io::Result<ChangeStream>;

    /// Resolve one path (the reconcile-a-path model used by the watcher).
    fn get_file_metadata(&self, path: &Path) -> io::Result<FileMetadata>;
}

/// The native backend for the host platform.
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeIndexer;

impl FilesystemIndexer for NativeIndexer {
    fn initial_scan(&self, root: &Path, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
        // No exclusions: this trait is the interface `crates/core` sees, and the
        // core has no settings file. Callers that do — `fastfind index` — use
        // `scan` directly.
        scan(root, &Excludes::default(), cb)
    }

    fn watch_changes(&self, root: &Path) -> io::Result<ChangeStream> {
        watch::watch(root)
            .map(|inner| ChangeStream { inner })
            .map_err(io::Error::other)
    }

    fn get_file_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let e = stat_path(path)?;
        Ok(FileMetadata {
            size: e.size,
            mtime: e.mtime,
            ctime: e.ctime,
            attrs: e.attrs,
        })
    }
}

/// The backend used by the application. One name, chosen at compile time, so
/// callers do not have to `cfg` on the platform themselves.
pub fn indexer() -> NativeIndexer {
    NativeIndexer
}

#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    /// Captured before enumerating the MFT. Walk-based scans never use a
    /// journal because their path-derived IDs are not NTFS references.
    #[cfg(windows)]
    pub journal: Option<windows::volume::UsnJournalInfo>,
    pub files: u64,
    pub dirs: u64,
    pub errors: u64,
    /// The subset of `errors` the filesystem refused: `EACCES` / `EPERM`.
    ///
    /// Split out because the two kinds of failure are not the same problem.
    /// A permission denial is *stable* — on macOS it is usually Full Disk
    /// Access not granted, and the same directories are missing from every
    /// index until it is — while a file that vanished between `readdir` and
    /// `stat` is normal on a live system and means nothing about the index.
    /// Reporting them as one number makes a healthy machine look broken and a
    /// broken one look healthy.
    pub denied: u64,
    /// Entries skipped because the configuration excludes them.
    ///
    /// Counted so the exclusion can be seen working: a setting whose effect is
    /// invisible is a setting nobody can confirm took.
    pub excluded: u64,
    /// Directories that were indexed as entries but not descended into,
    /// because another filesystem is grafted there.
    pub mounts: u64,
    /// Entries whose size and timestamps were filled in from metadata the walk
    /// does not normally read (NTFS: the `$MFT` records). Zero on backends that
    /// report these anyway, which is why it is a counter and not a flag.
    pub with_meta: u64,
    /// Files the walk saw with more than one name — hard links.
    ///
    /// Windows counts base records with additional non-DOS names.
    /// See `docs/HARDLINKS.md` for limits on extension records.
    pub hardlinks: u64,
    /// Records carrying an `$ATTRIBUTE_LIST`: some attributes, possibly
    /// including names, live in extension records the parser does not follow.
    /// Zero on POSIX.
    pub attr_list: u64,
    pub elapsed_ms: u128,
}

impl ScanReport {
    /// Count a path the walk could not read, and note whether the filesystem
    /// said no.
    ///
    /// One place, because the two walks (full scan and prune) each have three
    /// failure sites and a count that is added in six places is a count that
    /// will disagree with itself.
    pub(crate) fn failed(&mut self, e: &io::Error) {
        self.errors += 1;
        if e.kind() == io::ErrorKind::PermissionDenied {
            self.denied += 1;
        }
    }
}

/// Paths whose subtrees are not indexed.
///
/// Prefixes, not globs. `~/work/build` excludes that directory and everything
/// under it and nothing else — which is what every complaint about indexing is
/// actually about ("stop indexing my build output"), and a glob language would
/// be a second thing to document and to get wrong.
///
/// Comparison is by path component, not by string prefix: `/a/b` does not match
/// `/a/bc`, and that difference is the whole reason `Path::starts_with` is used
/// here instead of `str::starts_with`.
#[derive(Debug, Clone, Default)]
pub struct Excludes {
    prefixes: Vec<std::path::PathBuf>,
    #[cfg(windows)]
    normalized: Vec<std::path::PathBuf>,
}

#[cfg(windows)]
fn normalized_path(p: &Path) -> std::path::PathBuf {
    let raw = p.to_string_lossy();
    let s = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let s = if let Some(unc) = s.strip_prefix(r"UNC\") {
        format!(r"\\{unc}")
    } else {
        s.to_owned()
    };
    std::path::PathBuf::from(s.replace('/', "\\").to_lowercase())
}

impl Excludes {
    pub fn new(prefixes: Vec<std::path::PathBuf>) -> Self {
        // Canonicalised, because the walk's paths are: `index` canonicalises its
        // root, so on macOS an index of `/var/folders/...` stores
        // `/private/var/folders/...` and an exclusion typed the short way would
        // never match a single path — silently, since a prefix that matches
        // nothing looks exactly like a prefix that is working.
        //
        // A path that does not exist yet cannot be canonicalised and is kept as
        // written; the next start, by which time it does exist, will resolve it.
        // That is the right failure direction: excluding something that is not
        // there yet has nothing to exclude.
        let prefixes: Vec<_> = prefixes
            .into_iter()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .collect();
        Self {
            #[cfg(windows)]
            normalized: prefixes.iter().map(|p| normalized_path(p)).collect(),
            prefixes,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    pub fn paths(&self) -> &[std::path::PathBuf] {
        &self.prefixes
    }

    /// Is this path, or anything above it, excluded?
    pub fn matches(&self, path: &Path) -> bool {
        #[cfg(windows)]
        {
            // A native picker, canonicalize() and notifications can use
            // different spellings of the same local drive path.
            if self.prefixes.is_empty() {
                return false;
            }
            let target = normalized_path(path);
            self.normalized.iter().any(|p| target.starts_with(p))
        }
        #[cfg(not(windows))]
        self.prefixes.iter().any(|p| path.starts_with(p))
    }
}

/// Enumerate everything under `path`, feeding records to `cb`.
///
/// The callback runs on the calling thread so the core can build the index with
/// no channel or lock in between.
///
/// `excludes` is applied here rather than after the fact because this is the
/// only layer that knows a path while it is walking: the entries the callback
/// receives carry a name and a parent, not a path, so a filter above this one
/// would have to rebuild every path to compare it.
pub fn scan(
    path: &Path,
    excludes: &Excludes,
    cb: &mut dyn FnMut(&Entry<'_>),
) -> io::Result<ScanReport> {
    #[cfg(windows)]
    {
        windows::scan_path(path, excludes, cb)
    }
    #[cfg(unix)]
    {
        walk::scan(path, excludes, cb)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, excludes, cb);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported platform",
        ))
    }
}

/// `true` when this platform can report changes without re-walking the tree.
pub fn supports_incremental() -> bool {
    cfg!(windows)
}

/// Volume separator used when reconstructing display paths.
pub const fn separator() -> u8 {
    if cfg!(windows) {
        b'\\'
    } else {
        b'/'
    }
}
