//! Name index: the structure that makes `chrome` return in microseconds over
//! 10 million files instead of scanning them.
//!
//! Three cooperating structures:
//!
//! 1. `by_name` — CSR `name_id -> [node_id]`. The postings list. Without it a
//!    match on a name id still needs a full table scan to find the files.
//! 2. `sorted` — all name ids ordered by their bytes. Turns `exact` and `prefix`
//!    into two binary searches (`partition_point`), no hashing involved.
//! 3. `trigram` — CSR `trigram -> [name_id]`, built over the first 48 bytes of
//!    each name. A substring query intersects the postings of its rarest
//!    trigram, so cost scales with the *match set*, not the corpus.
//!
//! Everything ships roughly the same shape. The difference between a 1 ms and a
//! 200 ms substring search lives entirely in structure 3.

use crate::model::{NameId, NodeId};
use crate::namepool::NamePool;
use crate::query::{eq_fold, starts_with_fold};
use crate::table::FileTable;

/// Trigrams are indexed over the **whole** name, not a prefix.
///
/// An earlier version capped this at 48 bytes to keep the index bounded, which
/// made the candidate set stop being a superset: a 60-byte name with the needle
/// at offset 50 had no posting for it, so the query returned nothing. Names are
/// bounded by the OS anyway (255 bytes on APFS/ext4), so the worst case is 253
/// postings for one name — and only for names that are actually that long.
/// `a_needle_past_the_trigram_prefix_is_still_found` in tests/engine.rs pins it.
const TRIGRAM_MIN_NAME: usize = 3;

/// How many of a needle's trigrams to intersect. Every extra list shrinks the
/// candidate set, so this trades lookup time for candidate count; capping it
/// keeps a 200-byte query from intersecting 200 posting lists.
const MAX_NEEDLE_TRIGRAMS: usize = 48;

#[inline]
fn trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
}

pub struct NameIndex {
    /// name_id -> node_ids, CSR.
    by_name_offsets: Vec<u32>,
    by_name_ids: Vec<NodeId>,
    /// name ids sorted by name bytes.
    sorted: Vec<NameId>,
    /// trigram -> name_ids, CSR.
    tri_keys: Vec<u32>,
    tri_offsets: Vec<u32>,
    tri_ids: Vec<u32>,
}

impl NameIndex {
    pub fn build(names: &NamePool, table: &FileTable) -> Self {
        let n_names = names.len();

        // ---- name_id -> nodes ----
        let (by_name_offsets, by_name_ids) = build_by_name(table, n_names);

        // ---- sorted name ids ----
        // Ordered by case-folded bytes, so prefix lookup is case-insensitive.
        let mut sorted: Vec<NameId> = (0..n_names as NameId).collect();
        sorted.sort_unstable_by(|&a, &b| crate::model::cmp_fold(names.get(a), names.get(b)));

        // ---- trigram postings ----
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for nid in 0..n_names as NameId {
            let raw = names.get(nid);
            if raw.len() < TRIGRAM_MIN_NAME {
                continue;
            }
            let f = crate::model::fold_bytes(raw);
            for w in 0..=f.len() - 3 {
                pairs.push((trigram(f[w], f[w + 1], f[w + 2]), nid));
            }
        }
        pairs.sort_unstable();
        pairs.dedup();

        let mut tri_keys = Vec::with_capacity(pairs.len() / 4);
        let mut tri_offsets = Vec::with_capacity(pairs.len() / 4 + 1);
        let mut tri_ids = Vec::with_capacity(pairs.len());
        tri_offsets.push(0u32);
        let mut i = 0;
        while i < pairs.len() {
            let key = pairs[i].0;
            tri_keys.push(key);
            while i < pairs.len() && pairs[i].0 == key {
                tri_ids.push(pairs[i].1);
                i += 1;
            }
            tri_offsets.push(tri_ids.len() as u32);
        }

        let mut me = Self {
            by_name_offsets,
            by_name_ids,
            sorted,
            tri_keys,
            tri_offsets,
            tri_ids,
        };
        // The trigram table was sized by a guess; make it exact before this
        // becomes the index everyone lives with.
        me.shrink();
        me
    }

    /// Rebuild from persisted parts. Only the `name_id -> nodes` CSR is
    /// recomputed; it is cheaper to derive than to store.
    pub(crate) fn rebuild(
        names: &NamePool,
        table: &FileTable,
        sorted: Vec<NameId>,
        tri_keys: Vec<u32>,
        tri_offsets: Vec<u32>,
        tri_ids: Vec<u32>,
    ) -> Self {
        let (by_name_offsets, by_name_ids) = build_by_name(table, names.len());
        Self {
            by_name_offsets,
            by_name_ids,
            sorted,
            tri_keys,
            tri_offsets,
            tri_ids,
        }
    }

    pub fn names_indexed(&self) -> usize {
        self.sorted.len()
    }

    pub fn trigram_count(&self) -> usize {
        self.tri_keys.len()
    }

    pub fn postings_len(&self) -> usize {
        self.tri_ids.len()
    }

    /// Every trigram's posting-list length, for diagnostics.
    ///
    /// The interesting question about this index is not how many postings it
    /// has but how they are *distributed*: a trigram that appears in a third of
    /// all names cannot narrow a query, so its list is 155 MB of memory earning
    /// nothing. This is what makes that measurable instead of arguable.
    pub fn posting_lengths(&self) -> impl Iterator<Item = u32> + '_ {
        self.tri_offsets.windows(2).map(|w| w[1] - w[0])
    }

    /// The trigram key at position `i`, for diagnostics.
    pub fn trigram_at(&self, i: usize) -> u32 {
        self.tri_keys[i]
    }

    /// The posting list at position `i`, for diagnostics.
    pub fn posting_list(&self, i: usize) -> &[u32] {
        let lo = self.tri_offsets[i] as usize;
        let hi = self.tri_offsets[i + 1] as usize;
        &self.tri_ids[lo..hi]
    }

    /// Release the trigram table's over-allocation.
    ///
    /// `build` sizes `tri_keys` at `pairs.len() / 4` before it knows how many
    /// *distinct* trigrams there are, and that guess is 138x too big on a real
    /// corpus: 38.7M postings over 70,138 trigrams. The difference is 77 MB of
    /// capacity that holds nothing, which `Stats` faithfully reports as resident
    /// memory until something shrinks it — so a freshly built index looked 73 MB
    /// heavier than the same index loaded from disk, where every array is
    /// allocated to its exact length.
    pub fn shrink(&mut self) {
        self.by_name_offsets.shrink_to_fit();
        self.by_name_ids.shrink_to_fit();
        self.sorted.shrink_to_fit();
        self.tri_keys.shrink_to_fit();
        self.tri_offsets.shrink_to_fit();
        self.tri_ids.shrink_to_fit();
    }

    pub fn heap_bytes(&self) -> usize {
        (self.by_name_offsets.capacity()
            + self.by_name_ids.capacity()
            + self.sorted.capacity()
            + self.tri_keys.capacity()
            + self.tri_offsets.capacity()
            + self.tri_ids.capacity())
            * 4
    }

    // ---- raw access (snapshot.rs) ----

    pub(crate) fn raw(&self) -> (&[u32], &[NodeId], &[NameId], &[u32], &[u32], &[u32]) {
        (
            &self.by_name_offsets,
            &self.by_name_ids,
            &self.sorted,
            &self.tri_keys,
            &self.tri_offsets,
            &self.tri_ids,
        )
    }

    /// Nodes carrying exactly this name id.
    #[inline]
    pub fn nodes_with_name(&self, nid: NameId) -> &[NodeId] {
        let i = nid as usize;
        if i + 1 >= self.by_name_offsets.len() {
            return &[];
        }
        let s = self.by_name_offsets[i] as usize;
        let e = self.by_name_offsets[i + 1] as usize;
        &self.by_name_ids[s..e]
    }

    /// First index in `sorted` whose folded name is >= `key` (key must already
    /// be folded).
    fn lower_bound(&self, names: &NamePool, key: &[u8]) -> usize {
        self.sorted
            .partition_point(|&nid| crate::model::cmp_fold(names.get(nid), key).is_lt())
    }

    /// First index in `sorted` whose folded name does not start with `prefix`.
    fn prefix_end(&self, names: &NamePool, prefix: &[u8]) -> usize {
        let start = self.lower_bound(names, prefix);
        start
            + self.sorted[start..].partition_point(|&nid| starts_with_fold(names.get(nid), prefix))
    }

    /// Every name id, in folded order. Used as a cheaper scan domain than the
    /// node table when a needle is too short for the trigram index.
    pub fn all_names(&self) -> &[NameId] {
        &self.sorted
    }

    /// All name ids in `[start, end)`.
    pub fn name_range(&self, start: usize, end: usize) -> &[NameId] {
        &self.sorted[start..end]
    }

    pub fn prefix_range(&self, names: &NamePool, prefix: &[u8]) -> (usize, usize) {
        (
            self.lower_bound(names, prefix),
            self.prefix_end(names, prefix),
        )
    }

    pub fn exact(&self, names: &NamePool, key: &[u8]) -> Option<NameId> {
        let (s, e) = self.prefix_range(names, key);
        self.sorted[s..e]
            .iter()
            .copied()
            .find(|&nid| eq_fold(names.get(nid), key))
    }

    #[inline]
    fn postings(&self, key: u32) -> Option<&[u32]> {
        match self.tri_keys.binary_search(&key) {
            Ok(i) => {
                Some(&self.tri_ids[self.tri_offsets[i] as usize..self.tri_offsets[i + 1] as usize])
            }
            Err(_) => None,
        }
    }

    /// Candidate name ids for a substring needle, sorted ascending.
    ///
    /// Returns `None` when the needle is too short to use the trigram index —
    /// the caller then falls back to a linear scan. The result is always a
    /// superset of the names that actually contain the needle: at most
    /// `MAX_NEEDLE_TRIGRAMS` of the needle's trigrams are intersected, and using
    /// fewer lists can only make the set larger.
    pub fn substring_candidates(&self, needle: &[u8]) -> Option<Vec<NameId>> {
        if needle.len() < 3 {
            return None;
        }
        let limit = needle.len().min(MAX_NEEDLE_TRIGRAMS);
        let mut lists: Vec<&[u32]> = Vec::with_capacity(limit - 2);
        for w in 0..=limit - 3 {
            let key = trigram(needle[w], needle[w + 1], needle[w + 2]);
            match self.postings(key) {
                Some(p) => lists.push(p),
                None => return Some(Vec::new()), // a trigram absent from the
                                                 // corpus proves zero matches
            }
        }
        lists.sort_unstable_by_key(|l| l.len());
        let mut acc: Vec<u32> = lists[0].to_vec();
        for list in &lists[1..] {
            if acc.is_empty() {
                break;
            }
            acc = intersect(&acc, list);
        }
        Some(acc)
    }

    /// Union of node postings for a set of name ids.
    pub fn collect_nodes(&self, name_ids: &[NameId], out: &mut Vec<NodeId>) {
        self.collect_nodes_unsorted(name_ids, out);
        out.sort_unstable();
        out.dedup();
    }

    /// Same, without the sort. Only the delta merge binary-searches the result,
    /// so a query on a fresh snapshot does not have to pay for ordering — and on
    /// a one-character needle that ordering was 350k elements.
    pub fn collect_nodes_unsorted(&self, name_ids: &[NameId], out: &mut Vec<NodeId>) {
        for &nid in name_ids {
            out.extend_from_slice(self.nodes_with_name(nid));
        }
    }
}

/// CSR `name_id -> [node_id]` via a counting sort. O(n), no allocation churn.
fn build_by_name(table: &FileTable, n_names: usize) -> (Vec<u32>, Vec<NodeId>) {
    let n_nodes = table.len();
    let mut offsets = vec![0u32; n_names + 1];
    for node in 0..n_nodes {
        let nid = table.name[node];
        if (nid as usize) < n_names {
            offsets[nid as usize + 1] += 1;
        }
    }
    for i in 0..n_names {
        offsets[i + 1] += offsets[i];
    }
    let mut cursor = offsets.clone();
    let mut ids = vec![0u32; n_nodes];
    for node in 0..n_nodes {
        let nid = table.name[node];
        if (nid as usize) < n_names {
            let slot = &mut cursor[nid as usize];
            ids[*slot as usize] = node as NodeId;
            *slot += 1;
        }
    }
    (offsets, ids)
}

/// Sorted-set intersection of two ascending slices.
fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ATTR_DIRECTORY;

    fn fixture() -> (NamePool, FileTable, NameIndex) {
        let mut names = NamePool::new();
        let mut t = FileTable::with_capacity(8);
        for (i, n) in [
            "chrome.exe",
            "chrome.dll",
            "chromedriver.exe",
            "firefox.exe",
            "test.txt",
        ]
        .iter()
        .enumerate()
        {
            let nid = names.intern(n.as_bytes());
            t.push(
                i as u64 + 1,
                0,
                nid,
                100,
                0,
                0,
                if i == 0 { ATTR_DIRECTORY } else { 0 },
                0,
            );
        }
        let idx = NameIndex::build(&names, &t);
        (names, t, idx)
    }

    #[test]
    fn exact_lookup() {
        let (names, _t, idx) = fixture();
        let nid = idx.exact(&names, b"chrome.exe").unwrap();
        assert_eq!(idx.nodes_with_name(nid).len(), 1);
        assert!(idx.exact(&names, b"nope").is_none());
    }

    #[test]
    fn prefix_range() {
        let (names, _t, idx) = fixture();
        let (s, e) = idx.prefix_range(&names, b"chrome");
        assert_eq!(e - s, 3);
        let (s2, e2) = idx.prefix_range(&names, b"zzz");
        assert_eq!(s2, e2);
    }

    #[test]
    fn substring_trigram() {
        let (names, _t, idx) = fixture();
        let cands = idx.substring_candidates(b"romed").unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(names.get_str(cands[0]), "chromedriver.exe");

        let none = idx.substring_candidates(b"xyz").unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn short_needle_falls_back() {
        let (_names, _t, idx) = fixture();
        assert!(idx.substring_candidates(b"ch").is_none());
    }
}
