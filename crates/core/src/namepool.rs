//! Interned, deduplicated file-name pool.
//!
//! Names are stored **verbatim** (original casing, original bytes) so the UI can
//! show the real path. Case-insensitive matching folds bytes at compare time
//! instead — see `model::fold_byte`.
//!
//! On a real volume the same name repeats constantly (`test.txt`, `index.js`,
//! `__init__.py`). Storing the string once per unique name and referencing it
//! with a `u32` is the difference between ~250 MB and ~1.2 GB at 10M files.
//!
//! Layout:
//! ```text
//! arena   : [u8]                      all unique names, back to back
//! spans   : [(offset: u32, len: u32)] name_id -> slice of arena
//! hashes  : [u64]                     name_id -> hash (probe + fast compare)
//! buckets : [u32]                     open-addressed table, 0 = empty, else name_id+1
//! ```
//!
//! No `HashMap<Box<str>>`: at 10M unique names the per-entry allocation and
//! hashbrown control bytes alone cost several hundred megabytes.

use crate::model::{NameId, NAME_NONE};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

#[derive(Clone, Default)]
pub struct NamePool {
    arena: Vec<u8>,
    spans: Vec<(u32, u32)>,
    hashes: Vec<u64>,
    buckets: Vec<u32>,
    mask: usize,
}

impl NamePool {
    pub fn new() -> Self {
        Self::with_capacity(1024)
    }

    pub fn with_capacity(n: usize) -> Self {
        let cap = (n.max(16) * 2).next_power_of_two();
        Self {
            arena: Vec::with_capacity(n * 16),
            spans: Vec::with_capacity(n),
            hashes: Vec::with_capacity(n),
            buckets: vec![0; cap],
            mask: cap - 1,
        }
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn arena_bytes(&self) -> usize {
        self.arena.len()
    }

    #[inline]
    pub fn get(&self, id: NameId) -> &[u8] {
        let (off, len) = self.spans[id as usize];
        &self.arena[off as usize..(off + len) as usize]
    }

    #[inline]
    pub fn get_str(&self, id: NameId) -> &str {
        // Names originate from `&str` on POSIX and from validated UTF-16 on
        // Windows, so this never fails in practice; fall back to empty.
        std::str::from_utf8(self.get(id)).unwrap_or("")
    }

    /// `(offset, len)` of a name inside the arena, for zero-copy path building.
    #[inline]
    pub fn span(&self, id: NameId) -> (u32, u32) {
        self.spans[id as usize]
    }

    #[inline]
    pub fn arena(&self) -> &[u8] {
        &self.arena
    }

    #[inline]
    pub fn hash_of(&self, id: NameId) -> u64 {
        self.hashes[id as usize]
    }

    /// Intern a name, verbatim. Deduplication is by exact bytes, so `README` and
    /// `readme` stay distinct (displaying the user's real casing matters);
    /// case-insensitive matching is handled by folding at query time.
    pub fn intern(&mut self, name: &[u8]) -> NameId {
        let h = hash_bytes(name);
        let mut idx = (h as usize) & self.mask;
        loop {
            let slot = self.buckets[idx];
            if slot == 0 {
                break;
            }
            let id = slot - 1;
            if self.hashes[id as usize] == h && self.get(id) == name {
                return id;
            }
            idx = (idx + 1) & self.mask;
        }

        let id = self.spans.len() as NameId;
        debug_assert!(id != NAME_NONE);
        let off = self.arena.len() as u32;
        self.arena.extend_from_slice(name);
        self.spans.push((off, name.len() as u32));
        self.hashes.push(h);
        self.buckets[idx] = id + 1;

        // Keep the load factor below 0.7.
        if self.spans.len() * 10 > self.buckets.len() * 7 {
            self.rehash();
        }
        id
    }

    pub fn lookup(&self, name: &[u8]) -> Option<NameId> {
        let h = hash_bytes(name);
        let mut idx = (h as usize) & self.mask;
        loop {
            let slot = self.buckets[idx];
            if slot == 0 {
                return None;
            }
            let id = slot - 1;
            if self.hashes[id as usize] == h && self.get(id) == name {
                return Some(id);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn rehash(&mut self) {
        let cap = (self.spans.len() * 2).next_power_of_two();
        self.buckets = vec![0; cap];
        self.mask = cap - 1;
        for id in 0..self.spans.len() {
            let h = self.hashes[id];
            let mut idx = (h as usize) & self.mask;
            while self.buckets[idx] != 0 {
                idx = (idx + 1) & self.mask;
            }
            self.buckets[idx] = id as u32 + 1;
        }
    }

    /// Rebuild probe structures after deserialization (hashes are derived, so
    /// they are not stored in the snapshot).
    pub fn rebuild_index(&mut self) {
        self.hashes.clear();
        self.hashes.reserve(self.spans.len());
        for id in 0..self.spans.len() {
            self.hashes.push(hash_bytes(self.get(id as NameId)));
        }
        let cap = (self.spans.len().max(16) * 2).next_power_of_two();
        self.buckets = vec![0; cap];
        self.mask = cap - 1;
        for id in 0..self.spans.len() {
            let h = self.hashes[id];
            let mut idx = (h as usize) & self.mask;
            while self.buckets[idx] != 0 {
                idx = (idx + 1) & self.mask;
            }
            self.buckets[idx] = id as u32 + 1;
        }
    }

    /// Release growth overshoot after a bulk build.
    pub fn shrink(&mut self) {
        self.arena.shrink_to_fit();
        self.spans.shrink_to_fit();
        self.hashes.shrink_to_fit();
    }

    pub fn heap_bytes(&self) -> usize {
        self.arena.capacity()
            + self.spans.capacity() * 8
            + self.hashes.capacity() * 8
            + self.buckets.capacity() * 4
    }

    // ---- serialization helpers (used by snapshot.rs) ----

    pub(crate) fn raw_parts(&self) -> (&[u8], &[(u32, u32)]) {
        (&self.arena, &self.spans)
    }

    pub(crate) fn from_raw(arena: Vec<u8>, spans: Vec<(u32, u32)>) -> Self {
        let mut pool = Self {
            arena,
            spans,
            hashes: Vec::new(),
            buckets: Vec::new(),
            mask: 0,
        };
        pool.rebuild_index();
        pool
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedups() {
        let mut p = NamePool::new();
        let a = p.intern(b"chrome.exe");
        let b = p.intern(b"chrome.exe");
        let c = p.intern(b"chrome.dll");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(p.len(), 2);
        assert_eq!(p.get_str(a), "chrome.exe");
        assert_eq!(p.arena_bytes(), 20);
    }

    #[test]
    fn survives_growth() {
        let mut p = NamePool::new();
        for i in 0..10_000 {
            let n = format!("file-{i}.txt");
            let id = p.intern(n.as_bytes());
            assert_eq!(p.get_str(id), n);
        }
        for i in 0..10_000 {
            let n = format!("file-{i}.txt");
            assert_eq!(p.lookup(n.as_bytes()).unwrap(), i as NameId);
        }
    }
}
