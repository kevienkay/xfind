//! `checkpoint.bin` — everything needed to resume an index incrementally.
//!
//! This is the part that separates a demo from a product. A search index that
//! has to rebuild from scratch after every crash or restart is unusable on a
//! 10M-file volume, and rebuilding is exactly what the USN journal lets us avoid
//! — *if* we recorded enough state to prove the journal is still continuous.
//!
//! The five numbers that matter:
//!
//! * `journal_id`      — NTFS assigns a new 64-bit id when the journal is
//!                       deleted/recreated. A change means our USNs are
//!                       meaningless.
//! * `last_usn`        — where we stopped reading.
//! * `lowest_valid_usn`— oldest record still in the journal. If `last_usn` is
//!                       below this, records we need were purged → rebuild.
//! * `next_usn`        — sanity bound: `last_usn > next_usn` means the journal
//!                       was reset under us.
//! * `index_version`   — bump when the on-disk layout changes.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;

use crate::model::now_unix;
use crate::Error;

const MAGIC: &[u8; 4] = b"FFCP";
pub const CHECKPOINT_VERSION: u32 = 1;
/// Bump whenever `snapshot.bin` layout or index semantics change.
pub const INDEX_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub volume_id: u32,
    pub journal_id: u64,
    pub last_usn: i64,
    pub lowest_valid_usn: i64,
    pub next_usn: i64,
    pub index_version: u32,
    pub generation: u64,
    pub node_count: u64,
    pub saved_at: i64,
}

impl Checkpoint {
    pub fn new(volume_id: u32) -> Self {
        Self {
            volume_id,
            journal_id: 0,
            last_usn: 0,
            lowest_valid_usn: 0,
            next_usn: 0,
            index_version: INDEX_VERSION,
            generation: 0,
            node_count: 0,
            saved_at: now_unix(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), Error> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("bin.tmp");
        {
            let mut f = File::create(&tmp)?;
            let mut buf = Vec::with_capacity(64);
            buf.extend_from_slice(MAGIC);
            buf.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
            buf.extend_from_slice(&self.volume_id.to_le_bytes());
            buf.extend_from_slice(&self.journal_id.to_le_bytes());
            buf.extend_from_slice(&self.last_usn.to_le_bytes());
            buf.extend_from_slice(&self.lowest_valid_usn.to_le_bytes());
            buf.extend_from_slice(&self.next_usn.to_le_bytes());
            buf.extend_from_slice(&self.index_version.to_le_bytes());
            buf.extend_from_slice(&self.generation.to_le_bytes());
            buf.extend_from_slice(&self.node_count.to_le_bytes());
            buf.extend_from_slice(&self.saved_at.to_le_bytes());
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Checkpoint, Error> {
        let mut f = BufReader::new(File::open(path)?);
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        if buf.len() < 4 + 4 || &buf[0..4] != MAGIC {
            return Err(Error::Corrupt("bad checkpoint magic"));
        }
        let ver = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        if ver != CHECKPOINT_VERSION {
            return Err(Error::Corrupt("checkpoint version mismatch"));
        }
        let mut p = 8;
        let mut next = |n: usize| -> Result<&[u8], Error> {
            if p + n > buf.len() {
                return Err(Error::Corrupt("truncated checkpoint"));
            }
            let s = &buf[p..p + n];
            p += n;
            Ok(s)
        };
        Ok(Checkpoint {
            volume_id: u32::from_le_bytes(next(4)?.try_into().unwrap()),
            journal_id: u64::from_le_bytes(next(8)?.try_into().unwrap()),
            last_usn: i64::from_le_bytes(next(8)?.try_into().unwrap()),
            lowest_valid_usn: i64::from_le_bytes(next(8)?.try_into().unwrap()),
            next_usn: i64::from_le_bytes(next(8)?.try_into().unwrap()),
            index_version: u32::from_le_bytes(next(4)?.try_into().unwrap()),
            generation: u64::from_le_bytes(next(8)?.try_into().unwrap()),
            node_count: u64::from_le_bytes(next(8)?.try_into().unwrap()),
            saved_at: i64::from_le_bytes(next(8)?.try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildReason {
    NoCheckpoint,
    VersionMismatch,
    JournalIdChanged,
    JournalReset,
    /// The journal no longer holds the records between `last_usn` and now.
    GapBeforeCheckpoint,
}

impl RebuildReason {
    pub fn explain(self) -> &'static str {
        match self {
            RebuildReason::NoCheckpoint => "no checkpoint on disk",
            RebuildReason::VersionMismatch => "index format version changed",
            RebuildReason::JournalIdChanged => "USN journal was recreated (journal id changed)",
            RebuildReason::JournalReset => "USN journal was reset (last_usn beyond next_usn)",
            RebuildReason::GapBeforeCheckpoint => "USN records after last_usn were purged",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Replay `FSCTL_READ_USN_JOURNAL` from this USN.
    Incremental { from_usn: i64 },
    /// Journal is not trustworthy; enumerate the MFT again.
    Rebuild(RebuildReason),
}

/// Decide how to resume. Pure function — unit-testable without a Windows box,
/// which is why this logic lives in core rather than the platform crate.
pub fn plan_recovery(
    cp: Option<&Checkpoint>,
    journal_id: u64,
    lowest_valid_usn: i64,
    next_usn: i64,
) -> Recovery {
    let cp = match cp {
        Some(cp) => cp,
        None => return Recovery::Rebuild(RebuildReason::NoCheckpoint),
    };
    if cp.index_version != INDEX_VERSION {
        return Recovery::Rebuild(RebuildReason::VersionMismatch);
    }
    if cp.journal_id != journal_id {
        return Recovery::Rebuild(RebuildReason::JournalIdChanged);
    }
    if cp.last_usn > next_usn {
        return Recovery::Rebuild(RebuildReason::JournalReset);
    }
    // The journal keeps only a window of records. If our stopping point fell out
    // of that window, the events in between are gone forever.
    if cp.last_usn < lowest_valid_usn {
        return Recovery::Rebuild(RebuildReason::GapBeforeCheckpoint);
    }
    Recovery::Incremental {
        from_usn: cp.last_usn,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cp() -> Checkpoint {
        Checkpoint {
            volume_id: 1,
            journal_id: 42,
            last_usn: 1000,
            lowest_valid_usn: 0,
            next_usn: 5000,
            index_version: INDEX_VERSION,
            generation: 3,
            node_count: 10,
            saved_at: 0,
        }
    }

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join("ff-cp-test");
        let p = dir.join("checkpoint.bin");
        let c = cp();
        c.save(&p).unwrap();
        assert_eq!(Checkpoint::load(&p).unwrap(), c);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn incremental_when_continuous() {
        assert_eq!(
            plan_recovery(Some(&cp()), 42, 0, 5000),
            Recovery::Incremental { from_usn: 1000 }
        );
    }

    #[test]
    fn rebuild_cases() {
        assert_eq!(
            plan_recovery(None, 42, 0, 5000),
            Recovery::Rebuild(RebuildReason::NoCheckpoint)
        );
        assert_eq!(
            plan_recovery(Some(&cp()), 43, 0, 5000),
            Recovery::Rebuild(RebuildReason::JournalIdChanged)
        );
        assert_eq!(
            plan_recovery(Some(&cp()), 42, 0, 500),
            Recovery::Rebuild(RebuildReason::JournalReset)
        );
        assert_eq!(
            plan_recovery(Some(&cp()), 42, 2000, 5000),
            Recovery::Rebuild(RebuildReason::GapBeforeCheckpoint)
        );
    }
}

/// Re-export for platform crates that only need `io::Result` interop.
pub type IoResult<T> = io::Result<T>;
