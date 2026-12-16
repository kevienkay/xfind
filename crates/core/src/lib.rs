//! FastFind search core.
//!
//! Platform-independent. Nothing in this crate knows what NTFS, APFS or ext4
//! are: it consumes `(frn, parent_frn, name, size, times, attrs)` records and
//! answers queries over them. That split is what lets the same engine run on
//! Windows (MFT/USN), macOS (inodes/FSEvents) and Linux (inodes/inotify).
//!
//! ```no_run
//! use fastfind_core::{IndexBuilder, Query, search};
//!
//! let mut b = IndexBuilder::new(1024, 1, b'/');
//! b.upsert(1, 1, "/", 0, 0, 0, 0x10);
//! b.upsert(2, 1, "chrome.exe", 1024, 0, 0, 0);
//! let snap = b.finish();
//!
//! let q = Query::parse("chrome", 0);
//! let (hits, stats) = search(&snap, &q, 10);
//! assert_eq!(hits.len(), 1);
//! assert!(stats.candidates >= 1);
//! ```

pub mod catchup;
pub mod checkpoint;
pub mod delta;
pub mod engine;
pub mod eval;
pub mod identity;
pub mod index;
pub mod live;
pub mod model;
pub mod namepool;
pub mod query;
pub mod sizes;
pub mod snapshot;
pub mod table;

pub use catchup::{diff_dir, DirDiff, Fresh, Strategy};
pub use engine::{IndexBuilder, Snapshot, Stats};
pub use eval::{eval_node, search, search_page, Hit, SearchStats};
pub use identity::{FileIdentity, PlatformId, VolumeId};
pub use live::{ApplyStats, Change, LiveIndex, Mutator, Row};
pub use model::{
    cmp_fold, ext_of_name, fold_byte, fold_bytes, fold_case, is_dir, is_hidden, now_unix,
    split_ext, FileType, NameId, NodeId, ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_REPARSE_POINT,
    ATTR_SYSTEM, FLAG_DELETED, FLAG_ROOT, NAME_NONE, NODE_NONE, SIZE_UNKNOWN, TIME_UNKNOWN,
};
pub use query::{
    parse_size, parse_time, CmpOp, Expr, Kind, Matcher, Pattern, Query, TimeField, TimeSpec,
};

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Corrupt(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Corrupt(m) => write!(f, "corrupt index: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
