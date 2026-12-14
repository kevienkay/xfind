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
    /// 32-bit hashes. The hash only narrows the probe; an exact byte compare
    /// still decides equality, so a collision costs one comparison and never a
    /// wrong answer. Half the bytes of the u64 column: 6 MB at 1.6M names.
    hashes: Vec<u32>,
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
    pub fn hash_of(&self, id: NameId) -> u32 {
        self.hashes[id as usize]
    }

    /// Intern a name, verbatim. Deduplication is by exact bytes, so `README` and
    /// `readme` stay distinct (displaying the user's real casing matters);
    /// case-insensitive matching is handled by folding at query time.
    pub fn intern(&mut self, name: &[u8]) -> NameId {
        let h = hash_bytes(name) as u32;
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
        let h = hash_bytes(name) as u32;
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
            self.hashes.push(hash_bytes(self.get(id as NameId)) as u32);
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
        // The bucket table is the one array `shrink_to_fit` cannot help: there is
        // no "fit" for a power of two chosen from the count. It only overshoots
        // when a pool ends a build holding far fewer names than it once did — a
        // rescan of a tree whose directories are gone — and then `rehash` at the
        // current count is exactly the right rebuild.
        //
        // The gate is "a rebuild would at least halve it", not "the load factor
        // is not ideal". A real index measures load 0.37 with slots at the
        // smallest power of two above twice the names, so a rebuild there frees
        // nothing and costs a full re-probe of every name.
        if self.buckets.capacity() > (self.spans.len().max(16) * 4).next_power_of_two() {
            self.rehash();
        }
        // Then put back the headroom `shrink_to_fit` just destroyed. This is not
        // tidiness: `IndexBuilder::finish` calls `shrink`, and the snapshot goes
        // live afterwards, where the first new file interns a name. At exactly
        // capacity, `Vec` doubles all three arrays at once — the bug
        // `reserve_exact` fixed for the load path, which `shrink` had put back on
        // the build path. See `one_name_after_a_shrink_does_not_double_the_pool`.
        self.reserve_headroom();
    }

    /// `(slots, names)` for the probe table.
    ///
    /// `slots / names` is the inverse load factor, and it is the number that
    /// decides whether `shrink` can reclaim anything. Bytes alone cannot answer
    /// that question — 16 MB of table is either the minimum for this many names
    /// or four times the minimum, and the two are indistinguishable in the byte
    /// count.
    pub fn bucket_stats(&self) -> (usize, usize) {
        (self.buckets.len(), self.spans.len())
    }

    pub fn heap_bytes(&self) -> usize {
        self.arena.capacity()
            + self.spans.capacity() * 8
            + self.hashes.capacity() * 4
            + self.buckets.capacity() * 4
    }

    /// The four allocations separately: `(arena, spans, hashes, buckets)`.
    ///
    /// `heap_bytes` answers "how much", and that number is not actionable on its
    /// own: 106 MB of "hash" could be offsets that are too wide, hashes that
    /// could be 32-bit, or a bucket table sized at twice the count. Which one it
    /// is decides whether anything can be done about it, so `stats` prints them.
    pub fn parts_bytes(&self) -> (usize, usize, usize, usize) {
        (
            self.arena.capacity(),
            self.spans.capacity() * 8,
            self.hashes.capacity() * 4,
            self.buckets.capacity() * 4,
        )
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
        pool.reserve_headroom();
        pool
    }

    /// Leave a little slack so the first name interned after a load does not
    /// double three arrays.
    ///
    /// Measured, not assumed. A snapshot loads at *exactly* its capacity —
    /// `vec![0; n]` and `Vec::with_capacity(n)` do not over-allocate — so the
    /// very first `push` in `intern` crosses it and `Vec` does what it is
    /// designed to do: `max(len + 1, 2 * cap)`. On the 3.09M-node index here
    /// that is `arena` 45.5 MB → 94.5 MB, `spans` and `hashes` 12 MB → 24 MB
    /// each, i.e. **+73 MB of resident memory for one new file**, paid by every
    /// process that replays a change log with a single new name in it — and
    /// every `search` invocation replays one.
    ///
    /// `reserve_exact`, not `reserve`: `reserve(1)` would ask for `2 * cap` and
    /// reproduce the doubling this exists to avoid. 1/16 is the trade — 6% up
    /// front (2.8 MB here) in exchange for 6% of growth being free, which is
    /// thousands of new names on a real volume. Past that the pool doubles,
    /// which by then is a pool that has genuinely grown.
    fn reserve_headroom(&mut self) {
        let extra = self.spans.len() / 16 + 64;
        self.spans.reserve_exact(extra);
        self.hashes.reserve_exact(extra);
        // Names average 30 bytes on the machine this was measured on; the arena
        // gets the same proportion rather than the same count, because one byte
        // per name would be a rounding error.
        self.arena.reserve_exact(self.arena.len() / 16 + 1024);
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

    /// The measurement `stats` prints, pinned.
    ///
    /// A snapshot loads at exactly its capacity, so before the headroom the
    /// first intern after a load doubled three arrays at once: on the 3.09M-node
    /// index here, +73 MB of RSS for one new file. This asserts the *shape* of
    /// the fix — one new name costs nothing — without hardcoding any particular
    /// capacity, which would make it a test of `Vec`'s growth policy.
    #[test]
    fn one_name_after_a_load_does_not_double_the_pool() {
        let mut p = NamePool::new();
        for i in 0..4_000 {
            p.intern(format!("name-{i}").as_bytes());
        }
        // Load it the way a snapshot does: exact-capacity vectors, no slack.
        let (raw_arena, raw_spans) = p.raw_parts();
        let mut loaded = NamePool::from_raw(raw_arena.to_vec(), raw_spans.to_vec());
        // Same names, so the same probe structures — the load is faithful.
        assert_eq!(loaded.len(), 4_000);
        assert_eq!(loaded.lookup(b"name-17"), Some(17));

        // Before the intern, and measured on the *loaded* pool: the pool it was
        // copied from grew by doubling while it was being built, so its
        // capacity is not the number to compare against.
        let (a1, s1, h1, b1) = loaded.parts_bytes();
        loaded.intern(b"one-new-file.txt");
        let (a2, s2, h2, b2) = loaded.parts_bytes();

        // The arena grows by the name; the three index arrays must not double.
        assert!(a2 < a1 * 2, "arena doubled: {a1} -> {a2}");
        assert!(s2 < s1 * 2, "spans doubled: {s1} -> {s2}");
        assert!(h2 < h1 * 2, "hashes doubled: {h1} -> {h2}");
        // Buckets are sized at twice the count on purpose (load factor 0.7), so
        // they were never the problem — and shrinking them would raise it.
        assert_eq!(b2, b1, "buckets changed size for one new name");
    }

    /// The same doubling, reached by a different road.
    ///
    /// `shrink()` is `shrink_to_fit` on three arrays, and `IndexBuilder::finish`
    /// calls it — which is *before* the snapshot goes live. A live index interns
    /// the first new file it sees, and at that moment every one of those three
    /// arrays is at exactly its length, so `Vec` doubles all three at once. That
    /// is the bug `reserve_exact` fixed for the load path, and `shrink()` put it
    /// back on the build path.
    #[test]
    fn one_name_after_a_shrink_does_not_double_the_pool() {
        let mut p = NamePool::new();
        for i in 0..4_000 {
            p.intern(format!("name-{i}").as_bytes());
        }
        p.shrink();
        let (a1, s1, h1, b1) = p.parts_bytes();
        p.intern(b"one-new-file.txt");
        let (a2, s2, h2, b2) = p.parts_bytes();

        assert!(a2 < a1 * 2, "arena doubled: {a1} -> {a2}");
        assert!(s2 < s1 * 2, "spans doubled: {s1} -> {s2}");
        assert!(h2 < h1 * 2, "hashes doubled: {h1} -> {h2}");
        assert_eq!(b2, b1, "buckets changed size for one new name");
    }

    /// A pool that ends a build holding far fewer names than it was sized for
    /// gives the table back.
    ///
    /// `with_capacity` is handed the previous snapshot's count, and a rescan can
    /// find a fraction of those files — directories deleted, a subtree excluded,
    /// a disk that lost a project. The bucket table is a power of two and
    /// `shrink_to_fit` has no meaning for it, so without this branch it stays
    /// sized for a tree that no longer exists.
    #[test]
    fn a_pool_that_lost_names_gives_the_bucket_table_back() {
        let mut p = NamePool::with_capacity(100_000);
        for i in 0..1_000 {
            p.intern(format!("name-{i}").as_bytes());
        }
        let (before, _) = p.bucket_stats();
        assert!(before >= 100_000, "the fixture did not overshoot: {before}");

        p.shrink();

        let (after, names) = p.bucket_stats();
        assert_eq!(names, 1_000);
        assert!(
            after < before / 4,
            "table not given back: {before} -> {after}"
        );
        // A rebuild that loses names is worse than a table that is too big.
        assert_eq!(p.lookup(b"name-999"), Some(999));
        assert_eq!(p.lookup(b"name-0"), Some(0));
        assert_eq!(p.lookup(b"name-1000"), None);
    }

    /// Headroom must not turn into a leak: after it is used up the pool still
    /// grows, and still finds every name.
    #[test]
    fn the_headroom_runs_out_and_growth_still_works() {
        let mut p = NamePool::new();
        for i in 0..1_000 {
            p.intern(format!("a-{i}").as_bytes());
        }
        let (raw_arena, raw_spans) = p.raw_parts();
        let mut loaded = NamePool::from_raw(raw_arena.to_vec(), raw_spans.to_vec());
        for i in 0..2_000 {
            let n = format!("b-{i}");
            let id = loaded.intern(n.as_bytes());
            assert_eq!(loaded.get_str(id), n);
        }
        assert_eq!(loaded.len(), 3_000);
        for i in 0..1_000 {
            assert!(loaded.lookup(format!("a-{i}").as_bytes()).is_some());
        }
        for i in 0..2_000 {
            assert!(loaded.lookup(format!("b-{i}").as_bytes()).is_some());
        }
    }
}
