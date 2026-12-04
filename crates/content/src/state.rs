//! Content-index state: what has been indexed, what failed, and why.
//!
//! The native index answers "where is this file"; this table answers "have we
//! read it yet". Keeping them apart is what makes the content index
//! *independently rebuildable* (doc §8.3): deleting `content-index/` loses the
//! full-text data and this table, and nothing else.
//!
//! # Change detection (doc §6.3)
//!
//! `size` and `mtime` are the cheap gate; the content hash is the honest one.
//! A file that is rewritten with the same length inside one timestamp tick looks
//! unchanged to the gate, so the API takes the hash as an *optional* argument:
//!
//! * hash present → it decides, always;
//! * hash absent  → size + mtime decide, and the caller accepts that a
//!   same-size/same-mtime rewrite will be missed.
//!
//! Making the hash mandatory would mean reading every file twice (once to hash,
//! once to extract) on every scan, which is exactly the cost the fast gate
//! exists to avoid.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

/// Bump when the extraction or tokenization rules change: every record then
/// looks stale and the affected files are re-indexed. This is the mechanism the
/// doc asks for in §5.3 — never let old postings meet new query rules.
pub const EXTRACTOR_VERSION: u32 = 1;
pub const TOKENIZER_VERSION: u32 = 1;

const MAGIC: &[u8; 4] = b"FFCS";
const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexStatus {
    Pending = 0,
    Processing = 1,
    Indexed = 2,
    Skipped = 3,
    Failed = 4,
    Deleted = 5,
}

impl IndexStatus {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => IndexStatus::Pending,
            1 => IndexStatus::Processing,
            2 => IndexStatus::Indexed,
            3 => IndexStatus::Skipped,
            4 => IndexStatus::Failed,
            5 => IndexStatus::Deleted,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentIndexRecord {
    /// Platform identity ([`fastfind_core::FileIdentity::key`]), not a dense
    /// node id: this table must survive a rebuild.
    pub file_id: u64,
    pub content_hash: [u8; 32],
    pub file_size: u64,
    pub modified_at: i64,
    pub extractor_version: u32,
    pub tokenizer_version: u32,
    pub status: IndexStatus,
}

impl ContentIndexRecord {
    pub fn new(file_id: u64, hash: [u8; 32], size: u64, mtime: i64) -> Self {
        Self {
            file_id,
            content_hash: hash,
            file_size: size,
            modified_at: mtime,
            extractor_version: EXTRACTOR_VERSION,
            tokenizer_version: TOKENIZER_VERSION,
            status: IndexStatus::Pending,
        }
    }

    pub fn is_indexed(&self) -> bool {
        self.status == IndexStatus::Indexed
    }
}

/// 32-byte content hash. BLAKE3: fast enough to hash while reading, and it does
/// not collide the way a truncated checksum would.
pub fn content_hash(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

#[derive(Debug, Default)]
pub struct StateTable {
    map: HashMap<u64, ContentIndexRecord>,
}

impl StateTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn get(&self, file_id: u64) -> Option<&ContentIndexRecord> {
        self.map.get(&file_id)
    }

    pub fn put(&mut self, rec: ContentIndexRecord) {
        self.map.insert(rec.file_id, rec);
    }

    pub fn remove(&mut self, file_id: u64) -> Option<ContentIndexRecord> {
        self.map.remove(&file_id)
    }

    /// Count by status, for the CLI's "indexed / skipped / failed" line.
    pub fn counts(&self) -> [usize; 6] {
        let mut c = [0usize; 6];
        for r in self.map.values() {
            c[r.status as usize] += 1;
        }
        c
    }

    /// Decide whether a file needs (re-)extraction.
    ///
    /// `hash` is `None` when the caller has not read the file yet; then only the
    /// cheap gate can be applied. A record from an older extractor or tokenizer
    /// version is always stale.
    pub fn needs_index(&self, file_id: u64, size: u64, mtime: i64, hash: Option<[u8; 32]>) -> bool {
        let Some(rec) = self.map.get(&file_id) else {
            return true;
        };
        if rec.extractor_version != EXTRACTOR_VERSION || rec.tokenizer_version != TOKENIZER_VERSION
        {
            return true;
        }
        if rec.status != IndexStatus::Indexed {
            // Failed and Skipped are not retried on every scan; Pending and
            // Processing are (the process may have died mid-extraction).
            return matches!(rec.status, IndexStatus::Pending | IndexStatus::Processing);
        }
        match hash {
            Some(h) => rec.content_hash != h,
            None => rec.file_size != size || rec.modified_at != mtime,
        }
    }

    /// Atomic save: temp file, fsync, rename.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("bin.tmp");
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            w.write_all(MAGIC)?;
            w.write_all(&STATE_VERSION.to_le_bytes())?;
            w.write_all(&(self.map.len() as u32).to_le_bytes())?;
            for r in self.map.values() {
                w.write_all(&r.file_id.to_le_bytes())?;
                w.write_all(&r.content_hash)?;
                w.write_all(&r.file_size.to_le_bytes())?;
                w.write_all(&r.modified_at.to_le_bytes())?;
                w.write_all(&r.extractor_version.to_le_bytes())?;
                w.write_all(&r.tokenizer_version.to_le_bytes())?;
                w.write_all(&[r.status as u8])?;
            }
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }

    pub fn load(path: &Path) -> std::io::Result<Self> {
        let mut buf = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut buf)?;
        Self::from_bytes(&buf)
    }

    fn from_bytes(buf: &[u8]) -> std::io::Result<Self> {
        let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt content state");
        if buf.len() < 12 || &buf[..4] != MAGIC {
            return Err(bad());
        }
        let version = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        if version != STATE_VERSION {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("content state version {version}"),
            ));
        }
        let n = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
        // 8 + 32 + 8 + 8 + 4 + 4 + 1 = 65 bytes per record.
        if buf.len() < 12 + n * 65 {
            return Err(bad());
        }
        let mut map = HashMap::with_capacity(n);
        let mut p = 12;
        for _ in 0..n {
            let file_id = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
            p += 8;
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&buf[p..p + 32]);
            p += 32;
            let file_size = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
            p += 8;
            let modified_at = i64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
            p += 8;
            let extractor_version = u32::from_le_bytes(buf[p..p + 4].try_into().unwrap());
            p += 4;
            let tokenizer_version = u32::from_le_bytes(buf[p..p + 4].try_into().unwrap());
            p += 4;
            let status = IndexStatus::from_u8(buf[p]).ok_or_else(bad)?;
            p += 1;
            map.insert(
                file_id,
                ContentIndexRecord {
                    file_id,
                    content_hash: hash,
                    file_size,
                    modified_at,
                    extractor_version,
                    tokenizer_version,
                    status,
                },
            );
        }
        Ok(Self { map })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips() {
        let dir = std::env::temp_dir().join(format!("ff-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("content-state.bin");

        let mut t = StateTable::new();
        let mut rec = ContentIndexRecord::new(42, content_hash(b"hello"), 5, 1000);
        rec.status = IndexStatus::Indexed;
        t.put(rec);
        t.save(&path).unwrap();

        let back = StateTable::load(&path).unwrap();
        assert_eq!(back.get(42), t.get(42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_record_needs_indexing_and_a_current_one_does_not() {
        let mut t = StateTable::new();
        let h = content_hash(b"abc");
        assert!(t.needs_index(1, 3, 10, None));

        let mut rec = ContentIndexRecord::new(1, h, 3, 10);
        rec.status = IndexStatus::Indexed;
        t.put(rec);
        assert!(!t.needs_index(1, 3, 10, None));
        assert!(!t.needs_index(1, 3, 10, Some(h)));
        // Same size, newer mtime: cheap gate catches it.
        assert!(t.needs_index(1, 3, 11, None));
        // Same size and mtime, different content: only the hash catches it.
        assert!(t.needs_index(1, 3, 10, Some(content_hash(b"abd"))));
    }

    #[test]
    fn a_version_bump_invalidates_everything() {
        let mut t = StateTable::new();
        let mut rec = ContentIndexRecord::new(7, content_hash(b"x"), 1, 1);
        rec.status = IndexStatus::Indexed;
        rec.tokenizer_version = TOKENIZER_VERSION - 1;
        t.put(rec);
        assert!(t.needs_index(7, 1, 1, None));
    }

    #[test]
    fn failed_files_are_not_retried_on_every_scan() {
        let mut t = StateTable::new();
        let mut rec = ContentIndexRecord::new(9, [0; 32], 1, 1);
        rec.status = IndexStatus::Failed;
        t.put(rec);
        assert!(!t.needs_index(9, 1, 1, None));
        // ...but a Pending record is: the process may have died mid-extraction.
        let mut rec = ContentIndexRecord::new(10, [0; 32], 1, 1);
        rec.status = IndexStatus::Pending;
        t.put(rec);
        assert!(t.needs_index(10, 1, 1, None));
    }
}
