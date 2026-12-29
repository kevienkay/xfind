//! `delta.bin` — the changes applied since the last full snapshot.
//!
//! `snapshot.bin` is 296 MB at 3M nodes. Rewriting it to record twenty changed
//! nodes costs 14 MB per node, and the daemon used to do that every time a
//! batch crossed the save gate. This file is the other half of that trade: each
//! applied batch is appended here, and a start replays it on top of the
//! baseline. Appending a batch costs bytes proportional to the batch.
//!
//! Three properties make this work without a transaction:
//!
//! * **Records are absolute.** `Upsert` names a node by FRN and gives its full
//!   parent/name/metadata; `Remove` names a FRN. Replaying a record twice and
//!   replaying it once leave the same table, so the crash window between
//!   "baseline replaced" and "log truncated" is harmless.
//! * **Order is preserved.** Appending is sequential and replay is sequential,
//!   so the last record for a node wins — which is what the live index did in
//!   memory.
//! * **A torn tail is detectable.** Every record is length-prefixed, so a write
//!   cut short by a crash is dropped at the end of the file instead of being
//!   parsed as garbage. The writer truncates it before appending again.
//!
//! It is deliberately *not* fsynced per batch. `kill -9` keeps the page cache,
//! so a process crash loses nothing; a machine crash loses the tail, and the
//! change journal replays it on the next start anyway. The log is a way to
//! avoid writing 296 MB, not the source of truth about the filesystem.
//!
//! ```text
//! batch ──▶ live.apply ──▶ log.append ──▶ (log over budget) ──▶ snapshot.save
//!                                                                    │
//!                                                              log.clear
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::live::Change;
use crate::Error;

const MAGIC: &[u8; 4] = b"FFDL";
const VERSION: u32 = 1;
/// Bytes of header before the first record.
const HEADER: u64 = 8;
/// The same, as an index into a buffer.
const HEADER_USIZE: usize = HEADER as usize;
/// Longest name that can appear in a record. A record claiming more is a
/// corrupt length, not a file with a 3 GB name.
const MAX_NAME: usize = 4096;
/// Upper bound on one record, so a corrupt length cannot make a reader allocate
/// a gigabyte before noticing.
const MAX_RECORD: usize = MAX_NAME + 64;

/// What a replay produced.
#[derive(Debug, Default)]
pub struct Replay {
    pub changes: Vec<Change>,
    /// Bytes of valid records, not counting the header.
    pub bytes: u64,
    /// Records read successfully.
    pub records: usize,
    /// A record at the end was cut short and was dropped.
    pub torn_tail: bool,
}

impl Replay {
    pub fn is_empty(&self) -> bool {
        self.records == 0
    }
}

/// The append side. One per volume, held for the lifetime of the writer.
pub struct DeltaLog {
    file: File,
    path: PathBuf,
    bytes: u64,
    records: usize,
}

impl DeltaLog {
    /// Open for appending, discarding anything unreadable.
    ///
    /// A log that cannot be parsed is reset rather than trusted: it is bounded
    /// and append-only, so the only ways to get here are a torn tail from a
    /// crash (handled) or a file we did not write. Replaying either one would
    /// be guessing at the table's contents.
    pub fn open(path: &Path) -> Result<Self, Error> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Not `.append(true)`, and the reason is Windows. There, `append`
        // *replaces* the access mask with `FILE_GENERIC_WRITE & !FILE_WRITE_DATA`
        // — appending is allowed, and everything else the descriptor could do is
        // not, including `SetEndOfFile`. Every path below that resets a log
        // (empty file, torn tail, `clear`) needs exactly that, so on Windows the
        // first `serve` failed to initialise its log and exited before binding an
        // endpoint, with nothing on stdout to say why. Opening for write and
        // seeking to the end is the same thing for the one writer per volume
        // that the volume lock already guarantees.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        let (bytes, records, reset) = if len < HEADER {
            // Empty (new file) or shorter than a header (a write that never
            // finished): either way there is nothing to keep.
            (0, 0, true)
        } else {
            let mut buf = Vec::with_capacity(len as usize);
            file.read_to_end(&mut buf)?;
            match scan(&buf) {
                Some(s) if s.header_ok => {
                    // A torn tail is dropped now, so the next append starts at
                    // a record boundary.
                    if s.valid_len < buf.len() as u64 {
                        file.set_len(s.valid_len)?;
                    }
                    (s.valid_len - HEADER, s.records, false)
                }
                _ => (0, 0, true),
            }
        };
        if reset {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(MAGIC)?;
            file.write_all(&VERSION.to_le_bytes())?;
            file.flush()?;
        }
        // The cursor is the append position now, so it has to be the end in
        // every branch — including the torn-tail one, where reading left it past
        // the truncation point and a write there would fill the gap with zeros
        // that `scan` would then have to reject.
        file.seek(SeekFrom::End(0))?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            bytes,
            records,
        })
    }

    /// Append one applied batch. Returns the bytes written.
    pub fn append(&mut self, changes: &[Change]) -> Result<u64, Error> {
        if changes.is_empty() {
            return Ok(0);
        }
        let mut buf = Vec::with_capacity(changes.len() * 64);
        for c in changes {
            let at = buf.len();
            buf.extend_from_slice(&[0u8; 4]);
            encode(c, &mut buf);
            let len = (buf.len() - at - 4) as u32;
            buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
        }
        let written = buf.len() as u64;
        self.file.write_all(&buf)?;
        self.file.flush()?;
        self.bytes += written;
        self.records += changes.len();
        Ok(written)
    }

    /// A recovery cursor persisted separately must never outrun its changes.
    pub fn sync(&self) -> Result<(), Error> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Bytes of record data currently in the log.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Records currently in the log.
    pub fn changes(&self) -> usize {
        self.records
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Drop every record, keeping the header. Called only after the baseline
    /// that already contains them has been written and renamed into place.
    pub fn clear(&mut self) -> Result<(), Error> {
        self.file.set_len(HEADER)?;
        self.file.seek(SeekFrom::Start(HEADER))?;
        self.file.flush()?;
        self.bytes = 0;
        self.records = 0;
        Ok(())
    }
}

/// Read the log without writing anything.
///
/// Used on the query path, where another process may be appending: the reader
/// stops at whatever complete records are visible and never truncates.
pub fn replay(path: &Path) -> Result<Replay, Error> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Replay::default()),
        Err(e) => return Err(e.into()),
    };
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    if buf.is_empty() {
        return Ok(Replay::default());
    }
    match scan(&buf) {
        Some(s) if s.header_ok => Ok(Replay {
            changes: s.changes,
            bytes: s.valid_len - HEADER,
            records: s.records,
            torn_tail: s.valid_len < buf.len() as u64,
        }),
        _ => Err(Error::Corrupt("change log has no readable header")),
    }
}

struct Scan {
    header_ok: bool,
    valid_len: u64,
    records: usize,
    changes: Vec<Change>,
}

fn scan(buf: &[u8]) -> Option<Scan> {
    if buf.len() < HEADER_USIZE || &buf[..4] != MAGIC {
        return Some(Scan {
            header_ok: false,
            valid_len: 0,
            records: 0,
            changes: Vec::new(),
        });
    }
    let version = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    if version != VERSION {
        return Some(Scan {
            header_ok: false,
            valid_len: 0,
            records: 0,
            changes: Vec::new(),
        });
    }
    let mut at = HEADER as usize;
    let mut changes = Vec::new();
    while at + 4 <= buf.len() {
        let len = u32::from_le_bytes(buf[at..at + 4].try_into().ok()?) as usize;
        if len == 0 || len > MAX_RECORD || at + 4 + len > buf.len() {
            // Torn or corrupt: everything from here on is untrustworthy.
            break;
        }
        match decode(&buf[at + 4..at + 4 + len]) {
            Some(c) => changes.push(c),
            None => break,
        }
        at += 4 + len;
    }
    Some(Scan {
        header_ok: true,
        valid_len: at as u64,
        records: changes.len(),
        changes,
    })
}

fn encode(c: &Change, out: &mut Vec<u8>) {
    match c {
        Change::Upsert {
            frn,
            parent_frn,
            name,
            size,
            mtime,
            ctime,
            attrs,
        } => {
            out.push(0);
            out.extend_from_slice(&frn.to_le_bytes());
            out.extend_from_slice(&parent_frn.to_le_bytes());
            let bytes = name.as_bytes();
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&mtime.to_le_bytes());
            out.extend_from_slice(&ctime.to_le_bytes());
            out.extend_from_slice(&attrs.to_le_bytes());
        }
        Change::Remove { frn } => {
            out.push(1);
            out.extend_from_slice(&frn.to_le_bytes());
        }
    }
}

fn decode(b: &[u8]) -> Option<Change> {
    let kind = *b.first()?;
    let mut at = 1;
    let u64_at = |at: &mut usize| -> Option<u64> {
        let v = u64::from_le_bytes(b.get(*at..*at + 8)?.try_into().ok()?);
        *at += 8;
        Some(v)
    };
    let i64_at = |at: &mut usize| -> Option<i64> {
        let v = i64::from_le_bytes(b.get(*at..*at + 8)?.try_into().ok()?);
        *at += 8;
        Some(v)
    };
    match kind {
        0 => {
            let frn = u64_at(&mut at)?;
            let parent_frn = u64_at(&mut at)?;
            let n = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize;
            at += 4;
            if n > MAX_NAME {
                return None;
            }
            let name = std::str::from_utf8(b.get(at..at + n)?).ok()?.to_string();
            at += n;
            let size = u64_at(&mut at)?;
            let mtime = i64_at(&mut at)?;
            let ctime = i64_at(&mut at)?;
            let attrs = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
            Some(Change::Upsert {
                frn,
                parent_frn,
                name,
                size,
                mtime,
                ctime,
                attrs,
            })
        }
        1 => Some(Change::Remove {
            frn: u64_at(&mut at)?,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ff-delta-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("delta.bin")
    }

    fn upsert(frn: u64, name: &str) -> Change {
        Change::Upsert {
            frn,
            parent_frn: 1,
            name: name.to_string(),
            size: 10,
            mtime: 1_700_000_000,
            ctime: 1_699_000_000,
            attrs: 0,
        }
    }

    #[test]
    fn a_round_trip_preserves_every_field() {
        let path = tmp("roundtrip");
        let mut log = DeltaLog::open(&path).unwrap();
        let batch = vec![
            upsert(7, "notes.md"),
            Change::Remove { frn: 9 },
            Change::Upsert {
                frn: u64::MAX,
                parent_frn: 0,
                name: "ünïcødé 名.txt".into(),
                size: u64::MAX,
                mtime: i64::MIN,
                ctime: i64::MAX,
                attrs: 0xffff_ffff,
            },
        ];
        log.append(&batch).unwrap();
        drop(log);

        let r = replay(&path).unwrap();
        assert_eq!(r.changes, batch);
        assert_eq!(r.records, 3);
        assert!(!r.torn_tail);
    }

    /// The reason the format is length-prefixed: a write cut short by a crash
    /// must not be read as a record.
    #[test]
    fn a_torn_tail_is_dropped_and_the_rest_still_loads() {
        let path = tmp("torn");
        let mut log = DeltaLog::open(&path).unwrap();
        log.append(&[upsert(1, "a.txt")]).unwrap();
        let after_first = std::fs::read(&path).unwrap();
        log.append(&[upsert(2, "b.txt")]).unwrap();
        drop(log);

        // Keep the first record whole and six bytes of the second, exactly as
        // a crash in the middle of a write would.
        let full = std::fs::read(&path).unwrap();
        std::fs::write(&path, &full[..after_first.len() + 6]).unwrap();
        let r = replay(&path).unwrap();
        assert_eq!(r.changes, vec![upsert(1, "a.txt")]);
        assert!(r.torn_tail);

        // Reopening for append truncates the fragment, so the next batch is
        // readable rather than sitting behind garbage.
        let mut log = DeltaLog::open(&path).unwrap();
        assert_eq!(log.changes(), 1);
        log.append(&[upsert(3, "c.txt")]).unwrap();
        drop(log);
        let r = replay(&path).unwrap();
        assert_eq!(r.records, 2);
        assert_eq!(r.changes[1], upsert(3, "c.txt"));
    }

    #[test]
    fn a_missing_file_replays_as_nothing() {
        let path = tmp("missing").with_file_name("never-written.bin");
        assert!(replay(&path).unwrap().is_empty());
    }

    #[test]
    fn an_empty_file_is_a_header_only_log() {
        let path = tmp("empty");
        std::fs::write(&path, b"").unwrap();
        assert!(replay(&path).unwrap().is_empty());
        // Opening it writes a header, so the next append has somewhere to go.
        let mut log = DeltaLog::open(&path).unwrap();
        log.append(&[upsert(1, "x")]).unwrap();
        drop(log);
        assert_eq!(replay(&path).unwrap().records, 1);
    }

    #[test]
    fn clear_keeps_the_header_and_drops_the_records() {
        let path = tmp("clear");
        let mut log = DeltaLog::open(&path).unwrap();
        log.append(&[upsert(1, "a"), upsert(2, "b")]).unwrap();
        assert!(log.bytes() > 0);
        log.clear().unwrap();
        assert_eq!(log.bytes(), 0);
        assert_eq!(log.changes(), 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), HEADER);
        log.append(&[upsert(3, "c")]).unwrap();
        drop(log);
        assert_eq!(replay(&path).unwrap().changes, vec![upsert(3, "c")]);
    }

    #[test]
    fn a_reopened_log_appends_after_what_is_there() {
        // The position is the append point now that the file is opened for
        // writing rather than with `O_APPEND`, so a reopen that forgot to seek
        // would overwrite the records it just read — and `replay` would report
        // one record where the daemon wrote two.
        let path = tmp("reopen");
        let mut log = DeltaLog::open(&path).unwrap();
        log.append(&[upsert(1, "a")]).unwrap();
        drop(log);

        let mut log = DeltaLog::open(&path).unwrap();
        assert_eq!(log.changes(), 1);
        log.append(&[upsert(2, "b")]).unwrap();
        drop(log);

        assert_eq!(
            replay(&path).unwrap().changes,
            vec![upsert(1, "a"), upsert(2, "b")]
        );
    }

    #[test]
    fn a_foreign_file_is_not_replayed() {
        let path = tmp("foreign");
        std::fs::write(&path, b"this is not a change log").unwrap();
        assert!(replay(&path).is_err());
        // The writer resets it instead of refusing to start.
        let mut log = DeltaLog::open(&path).unwrap();
        assert_eq!(log.changes(), 0);
        log.append(&[upsert(1, "a")]).unwrap();
        drop(log);
        assert_eq!(replay(&path).unwrap().records, 1);
    }

    /// A corrupt length must not be trusted as an allocation size.
    #[test]
    fn an_absurd_length_stops_the_scan_instead_of_allocating() {
        let path = tmp("absurd");
        let mut log = DeltaLog::open(&path).unwrap();
        log.append(&[upsert(1, "a")]).unwrap();
        drop(log);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(b"junk");
        std::fs::write(&path, &bytes).unwrap();
        let r = replay(&path).unwrap();
        assert_eq!(r.records, 1);
        assert!(r.torn_tail);
    }
}
