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

pub mod walk;

#[cfg(any(windows, unix))]
pub mod watch;

#[cfg(windows)]
pub mod windows;

#[cfg(unix)]
pub mod posix;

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

#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub files: u64,
    pub dirs: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
}

/// Enumerate everything under `path`, feeding records to `cb`.
///
/// The callback runs on the calling thread so the core can build the index with
/// no channel or lock in between.
pub fn scan(path: &Path, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<ScanReport> {
    #[cfg(windows)]
    {
        windows::scan_path(path, cb)
    }
    #[cfg(unix)]
    {
        walk::scan(path, cb)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, cb);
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
