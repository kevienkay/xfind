//! Name index: the structure that makes `chrome` return in microseconds over
//! 10 million files instead of scanning them.
//!
//! Three cooperating structures:
//!
//! 1. `by_name` — CSR `name_id -> [node_id]`. The postings list. Without it a
//!    match on a name id still needs a full table scan to find the files.
//! 2. `sorted` — all name ids ordered by their bytes. Turns `exact` and `prefix`
//!    into two binary searches (`partition_point`), no hashing involved.
//! 3. `tri` — CSR `trigram -> [name_id]`, built over the whole name. A substring
//!    query intersects the postings of its rarest trigram, so cost scales with
//!    the *match set*, not the corpus.
//!
//! Everything ships roughly the same shape. The difference between a 1 ms and a
//! 200 ms substring search lives entirely in structure 3.
//!
//! # Why the postings are not `Vec<u32>`
//!
//! They were, and on a full disk that was 148 MB — a third of the resident set.
//! Name ids within a trigram's list are sorted, so the *gaps* are small and the
//! list is a delta stream: 38.7M postings become 47 MB of LEB128. The price is
//! a decode on the query path, which is why `substring_candidates` still starts
//! by materialising the rarest list once and then streams the rest into an
//! intersection — the merge is linear either way, and the decode is sequential.
//! Dense lists use a bitmap when it is smaller; intersecting those is a bit
//! membership test per candidate, without scanning or decoding the dense list.

use crate::model::{NameId, NodeId};
use crate::namepool::NamePool;
use crate::query::{eq_fold, starts_with_fold};
use crate::table::FileTable;

/// Mapped posting bytes are immutable. The service uses an owned anonymous
/// backing file, so replacing or truncating a snapshot cannot invalidate them.
pub(crate) enum PostingBytes {
    Owned(Vec<u8>),
    #[cfg(feature = "mmap")]
    Mapped {
        map: memmap2::Mmap,
        file: std::fs::File,
        offset: u64,
    },
}

impl From<Vec<u8>> for PostingBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Owned(bytes)
    }
}
impl std::ops::Deref for PostingBytes {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            #[cfg(feature = "mmap")]
            Self::Mapped { map, .. } => map,
        }
    }
}
impl PostingBytes {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Owned(bytes) => bytes.capacity(),
            #[cfg(feature = "mmap")]
            Self::Mapped { .. } => 0,
        }
    }
    fn shrink(&mut self) {
        match self {
            Self::Owned(bytes) => bytes.shrink_to_fit(),
            #[cfg(feature = "mmap")]
            Self::Mapped { .. } => {}
        }
    }
    fn adapt(&mut self, rows: &mut [TriEntry], names: usize) {
        match self {
            Self::Owned(bytes) => adapt_postings(rows, bytes, names),
            #[cfg(feature = "mmap")]
            Self::Mapped { .. } => {}
        }
    }
    #[cfg(feature = "mmap")]
    fn remap(&mut self) -> std::io::Result<()> {
        if let Self::Mapped { map, file, offset } = self {
            // SAFETY: the backing remains private to this index, or is covered
            // by the unsafe loader's immutability contract. &mut self excludes
            // any outstanding slice borrow.
            let fresh = unsafe {
                memmap2::MmapOptions::new()
                    .offset(*offset)
                    .len(map.len())
                    .map(&*file)?
            };
            *map = fresh;
        }
        Ok(())
    }
}

/// Trigrams are indexed over the **whole** name, not a prefix.
///
/// An earlier version capped this at 48 bytes to keep the index bounded, which
/// made the candidate set stop being a superset: a 60-byte name with the needle
/// at offset 50 had no posting for it, so the query returned nothing. Names are
/// bounded by the OS anyway (255 bytes on APFS/ext4), so the worst case is 253
/// postings for one name — and only for names that are actually that long.
/// `a_needle_past_the_trigram_prefix_is_still_found` in tests/engine.rs pins it.
///
/// The same reasoning is why there is no `n`-gram length cap: an n-gram table
/// is only useful if it is complete, and a partial one is worse than none.
fn build_ngram(names: &NamePool, n: usize) -> (Vec<TriEntry>, Vec<u8>, u32) {
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    for nid in 0..names.len() as NameId {
        let raw = names.get(nid);
        if raw.len() < n {
            continue;
        }
        let f = crate::model::fold_bytes(raw);
        for w in 0..=f.len() - n {
            let mut key = 0u32;
            for k in 0..n {
                key = (key << 8) | f[w + k] as u32;
            }
            pairs.push((key, nid));
        }
    }
    pairs.sort_unstable();
    pairs.dedup();

    // Encoding is ~3x narrower than the sorted pairs it replaces, so the
    // estimate does not need to be clever — and unlike the old table, the
    // result is exact, so `shrink` is only a safety net here.
    let mut rows: Vec<TriEntry> = Vec::with_capacity(4096);
    let mut bytes: Vec<u8> = Vec::with_capacity(pairs.len());
    let mut postings = 0u32;
    let mut i = 0;
    while i < pairs.len() {
        let key = pairs[i].0;
        let at = bytes.len() as u32;
        let mut count = 0u32;
        let mut prev = 0u32;
        while i < pairs.len() && pairs[i].0 == key {
            let v = pairs[i].1;
            write_varint(&mut bytes, v - prev);
            prev = v;
            count += 1;
            i += 1;
        }
        postings += count;
        rows.push(TriEntry { key, count, at });
    }
    adapt_postings(&mut rows, &mut bytes, names.len());
    (rows, bytes, postings)
}

/// How many of a needle's trigrams to intersect. Every extra list shrinks the
/// candidate set, so this trades lookup time for candidate count; capping it
/// keeps a 200-byte query from intersecting 200 posting lists.
const MAX_NEEDLE_TRIGRAMS: usize = 48;

#[inline]
fn trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
}

#[inline]
fn bigram(b0: u8, b1: u8) -> u32 {
    ((b0 as u32) << 8) | (b1 as u32)
}

/// Where the posting list for row `i` ends: the next row's offset, or the end
/// of the arena. Shared by both n-gram tables.
#[inline]
fn end_of(rows: &[TriEntry], arena: &[u8], i: usize) -> usize {
    match rows.get(i + 1) {
        Some(n) => n.at as usize,
        None => arena.len(),
    }
}

/// One n-gram and where its postings are.
///
/// Three `u32`s in one row rather than three parallel arrays: they are read
/// together on every lookup, and 12 bytes per entry is 0.8 MB for a corpus
/// this size either way. The `key` is n bytes wide, big-endian, so both tables
/// can share the row type — 3 bytes for trigrams, 2 for bigrams.
#[derive(Clone, Copy)]
pub(crate) struct TriEntry {
    pub key: u32,
    /// Number of name ids in the list. Kept explicitly because the encoded list
    /// has no length of its own, and `substring_candidates` sorts by it to pick
    /// the rarest trigram before decoding anything.
    pub count: u32,
    /// Byte offset into `tri_bytes`. The list ends at the next entry's `at`, or
    /// at the end of the arena.
    ///
    /// `u32` because the arena is 47 MB now and would need 4 GB of postings to
    /// overflow — an index that large would have run out of `NodeId` first.
    pub at: u32,
}

// N-gram keys use at most 24 bits. The high bit tags a dense bitmap without
// widening every row or restricting the number of names to 31 bits.
pub(crate) const BITMAP: u32 = 1 << 31;
impl TriEntry {
    pub(crate) fn gram(&self) -> u32 {
        self.key & !BITMAP
    }
    pub(crate) fn is_bitmap(&self) -> bool {
        self.key & BITMAP != 0
    }
}

/// Compact in place, so converting an old snapshot never keeps a second copy
/// of its entire posting arena. Only lists smaller as a bitmap are converted.
fn adapt_postings(rows: &mut [TriEntry], bytes: &mut Vec<u8>, names: usize) {
    let bitmap_len = names.div_ceil(8);
    let mut write = 0;
    for i in 0..rows.len() {
        let start = rows[i].at as usize;
        let end = end_of(rows, bytes, i);
        let bitmap = if !rows[i].is_bitmap() && bitmap_len < end - start {
            bitmap_from_varints(&bytes[start..end], bitmap_len, names, rows[i].count)
        } else {
            None
        };
        rows[i].at = write as u32;
        if let Some(bitmap) = bitmap {
            bytes[write..write + bitmap_len].copy_from_slice(&bitmap);
            rows[i].key |= BITMAP;
            write += bitmap_len;
        } else {
            bytes.copy_within(start..end, write);
            write += end - start;
        }
    }
    bytes.truncate(write);
    bytes.shrink_to_fit();
}

fn bitmap_from_varints(bytes: &[u8], len: usize, names: usize, count: u32) -> Option<Vec<u8>> {
    let mut bitmap = vec![0u8; len];
    visit_varints(bytes, names, count, |node| {
        bitmap[node as usize / 8] |= 1 << (node % 8);
    })
    .then_some(bitmap)
}

/// Validate complete, increasing, in-range u32 postings without allocating a
/// decoded list. Shared with bitmap conversion; queries can then use the fast
/// decoder under the snapshot's immutable-backing contract.
pub(crate) fn valid_varints(bytes: &[u8], names: usize, count: u32) -> bool {
    visit_varints(bytes, names, count, |_| {})
}

fn visit_varints(bytes: &[u8], names: usize, count: u32, mut visit: impl FnMut(u32)) -> bool {
    let (mut p, mut prev, mut seen) = (0, 0u32, 0u32);
    while p < bytes.len() {
        if seen == count {
            return false;
        }
        let (mut delta, mut shift) = (0u32, 0u32);
        loop {
            let Some(&b) = bytes.get(p) else {
                return false;
            };
            p += 1;
            if shift > 28 || (shift == 28 && b > 15) {
                return false;
            }
            delta |= ((b & 127) as u32) << shift;
            if b < 128 {
                break;
            }
            shift += 7;
        }
        let Some(node) = prev.checked_add(delta) else {
            return false;
        };
        if node as usize >= names || (seen > 0 && node <= prev) {
            return false;
        }
        visit(node);
        prev = node;
        seen += 1;
    }
    seen == count
}

#[derive(Clone, Copy)]
struct Posting<'a> {
    count: u32,
    bytes: &'a [u8],
    bitmap: bool,
}
impl Posting<'_> {
    fn decode(self) -> Vec<u32> {
        if !self.bitmap {
            return decode_list(self.bytes, self.count);
        }
        let mut out = Vec::with_capacity(self.count as usize);
        for (i, &byte) in self.bytes.iter().enumerate() {
            let mut bits = byte;
            while bits != 0 {
                out.push((i * 8 + bits.trailing_zeros() as usize) as u32);
                bits &= bits - 1;
            }
        }
        out
    }
    fn intersect(self, acc: &[u32]) -> Vec<u32> {
        if !self.bitmap {
            return intersect_stream(acc, self.bytes);
        }
        acc.iter()
            .copied()
            .filter(|&n| self.bytes[n as usize / 8] & (1 << (n % 8)) != 0)
            .collect()
    }
}

#[inline]
fn write_varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Decode one LEB128 value. Builders produce valid streams and snapshot loading
/// validates every stream before publishing it. Mapped backing must remain
/// immutable for that guarantee to hold throughout queries.
#[inline]
fn read_varint(b: &[u8], mut p: usize) -> (u32, usize) {
    let mut v = 0u32;
    let mut shift = 0;
    loop {
        let x = b[p];
        p += 1;
        v |= ((x & 0x7f) as u32) << shift;
        if x & 0x80 == 0 {
            return (v, p);
        }
        shift += 7;
    }
}

/// Materialise one delta-encoded list.
fn decode_list(bytes: &[u8], count: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(count as usize);
    let mut prev = 0u32;
    let mut p = 0;
    while p < bytes.len() {
        let (d, np) = read_varint(bytes, p);
        p = np;
        prev = prev.wrapping_add(d);
        out.push(prev);
    }
    out
}

/// Intersect a sorted accumulator with a still-encoded list.
///
/// One pass over both, decoding as it goes. Returns the smaller of the two so
/// the accumulator keeps shrinking as the query narrows.
///
/// This is where the whole 100 MB of savings is paid for: the merge costs ~1.3 ns
/// per posting against ~0.5 ns when the list was a `&[u32]`, and that ~0.8 ns is
/// the entire regression measured on `chrome` (9,227 postings, +7.7 µs). A
/// single-byte fast path was tried and moved nothing — the branch predictor
/// already handles the continuation bit — so the cost is the decode itself, not
/// the branch around it.
fn intersect_stream(acc: &[u32], bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(acc.len().min(bytes.len()));
    let (mut i, mut p, mut prev) = (0usize, 0usize, 0u32);
    while i < acc.len() && p < bytes.len() {
        let (d, np) = read_varint(bytes, p);
        p = np;
        let v = prev.wrapping_add(d);
        prev = v;
        while i < acc.len() && acc[i] < v {
            i += 1;
        }
        if i < acc.len() && acc[i] == v {
            out.push(v);
            i += 1;
        }
    }
    out
}

pub struct NameIndex {
    /// name_id -> node_ids, CSR.
    by_name_offsets: Vec<u32>,
    by_name_ids: Vec<NodeId>,
    /// name ids sorted by name bytes.
    sorted: Vec<NameId>,
    /// trigram -> (count, byte range), sorted by key.
    tri: Vec<TriEntry>,
    /// Delta-encoded name ids for every trigram, back to back.
    tri_bytes: PostingBytes,
    /// Total trigram postings. `tri_bytes.len()` cannot answer this any more.
    postings: u32,
    /// bigram -> (count, byte range), sorted by key.
    ///
    /// A separate table rather than a prefix of `tri`: a bigram key is two
    /// bytes and a trigram key is three, so sharing one table would need a
    /// length marker per row and a two-way compare on every lookup, to save
    /// nothing. What it buys is the first two keystrokes of every query —
    /// without it those fall back to reading every name in the corpus.
    bi: Vec<TriEntry>,
    /// Delta-encoded name ids for every bigram, back to back.
    bi_bytes: PostingBytes,
    /// Total bigram postings.
    bi_postings: u32,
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

        // ---- n-gram postings ----
        //
        // Two tables, built one after the other rather than together: each pass
        // holds roughly `names × average length` (key, id) pairs — about 17
        // million for this corpus — and keeping both alive would double a build
        // peak that is already the largest allocation this program makes. The
        // second pass costs a re-fold of every name, which is nothing next to
        // the sort.
        let (tri, tri_bytes, postings) = build_ngram(names, 3);
        let (bi, bi_bytes, bi_postings) = build_ngram(names, 2);

        let mut me = Self {
            by_name_offsets,
            by_name_ids,
            sorted,
            tri,
            tri_bytes: tri_bytes.into(),
            postings,
            bi,
            bi_bytes: bi_bytes.into(),
            bi_postings,
        };
        me.shrink();
        me
    }

    /// Rebuild from persisted parts. Only the `name_id -> nodes` CSR is
    /// recomputed; it is cheaper to derive than to store.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rebuild(
        names: &NamePool,
        table: &FileTable,
        sorted: Vec<NameId>,
        mut tri: Vec<TriEntry>,
        mut tri_bytes: PostingBytes,
        postings: u32,
        mut bi: Vec<TriEntry>,
        mut bi_bytes: PostingBytes,
        bi_postings: u32,
    ) -> Self {
        let (by_name_offsets, by_name_ids) = build_by_name(table, names.len());
        tri_bytes.adapt(&mut tri, sorted.len());
        bi_bytes.adapt(&mut bi, sorted.len());
        Self {
            by_name_offsets,
            by_name_ids,
            sorted,
            tri,
            tri_bytes,
            postings,
            bi,
            bi_bytes,
            bi_postings,
        }
    }

    pub fn names_indexed(&self) -> usize {
        self.sorted.len()
    }

    pub fn trigram_count(&self) -> usize {
        self.tri.len()
    }

    pub fn postings_len(&self) -> usize {
        self.postings as usize
    }

    /// Every trigram's posting-list length, for diagnostics.
    ///
    /// The interesting question about this index is not how many postings it
    /// has but how they are *distributed*: a trigram that appears in a third of
    /// all names cannot narrow a query, so its list is memory earning nothing.
    /// This is what makes that measurable instead of arguable.
    pub fn posting_lengths(&self) -> impl Iterator<Item = u32> + '_ {
        self.tri.iter().map(|t| t.count)
    }

    /// The trigram key at position `i`, for diagnostics.
    pub fn trigram_at(&self, i: usize) -> u32 {
        self.tri[i].gram()
    }

    /// The decoded posting list at position `i`, for diagnostics.
    pub fn posting_list(&self, i: usize) -> Vec<u32> {
        let e = &self.tri[i];
        Posting {
            count: e.count,
            bytes: &self.tri_bytes[e.at as usize..end_of(&self.tri, &self.tri_bytes, i)],
            bitmap: e.is_bitmap(),
        }
        .decode()
    }

    /// Encoded size of the posting list at position `i`, for diagnostics.
    pub fn posting_bytes(&self, i: usize) -> usize {
        end_of(&self.tri, &self.tri_bytes, i) - self.tri[i].at as usize
    }

    /// Bytes actually spent on encoded postings.
    pub fn encoded_bytes(&self) -> usize {
        self.tri_bytes.len()
    }

    /// Release growth overshoot.
    pub fn shrink(&mut self) {
        self.by_name_offsets.shrink_to_fit();
        self.by_name_ids.shrink_to_fit();
        self.sorted.shrink_to_fit();
        self.tri.shrink_to_fit();
        self.tri_bytes.shrink();
        self.bi.shrink_to_fit();
        self.bi_bytes.shrink();
    }

    pub fn heap_bytes(&self) -> usize {
        (self.by_name_offsets.capacity() + self.by_name_ids.capacity() + self.sorted.capacity()) * 4
            + (self.tri.capacity() + self.bi.capacity()) * std::mem::size_of::<TriEntry>()
            + self.tri_bytes.heap_bytes()
            + self.bi_bytes.heap_bytes()
    }

    /// Move posting arenas into an OS-cleaned, immutable backing file. No path
    /// or writable handle is exposed. Prepare both maps before replacing either
    /// arena, so any I/O failure leaves the existing index usable.
    #[cfg(feature = "mmap")]
    pub fn map_postings_in(&mut self, directory: &std::path::Path) -> std::io::Result<usize> {
        use std::io::Write;
        let already_mapped =
            |bytes: &PostingBytes| bytes.is_empty() || matches!(bytes, PostingBytes::Mapped { .. });
        if already_mapped(&self.tri_bytes) && already_mapped(&self.bi_bytes) {
            return Ok(self.mapped_postings_bytes());
        }
        // Placed on the index filesystem, not an arbitrary /tmp tmpfs. The OS
        // removes the file when its last handle closes, including after a crash.
        let mut file = tempfile::tempfile_in(directory)?;
        file.write_all(&self.tri_bytes)?;
        file.write_all(&self.bi_bytes)?;
        file.flush()?;
        let map = |bytes: &[u8], offset: u64| -> std::io::Result<PostingBytes> {
            if bytes.is_empty() {
                return Ok(Vec::new().into());
            }
            let handle = file.try_clone()?;
            // SAFETY: these completed bytes belong only to this index. All
            // subsequent access is read-only, and the file has no public path
            // or handle through which a caller could truncate or modify it.
            let view = unsafe {
                memmap2::MmapOptions::new()
                    .offset(offset)
                    .len(bytes.len())
                    .map(&handle)?
            };
            Ok(PostingBytes::Mapped {
                map: view,
                file: handle,
                offset,
            })
        };
        let tri = map(&self.tri_bytes, 0)?;
        let bi = map(&self.bi_bytes, self.tri_bytes.len() as u64)?;
        self.tri_bytes = tri;
        self.bi_bytes = bi;
        Ok(self.mapped_postings_bytes())
    }

    /// Mapped byte capacity is distinct from private heap allocation and RSS.
    pub fn mapped_postings_bytes(&self) -> usize {
        #[cfg(feature = "mmap")]
        {
            self.mapped_postings().map(|v| v.len()).sum()
        }
        #[cfg(not(feature = "mmap"))]
        {
            0
        }
    }

    /// File-backed bytes, reported separately from heap allocations.
    #[cfg(feature = "mmap")]
    pub fn mapped_postings(&self) -> impl Iterator<Item = &[u8]> {
        [&self.tri_bytes, &self.bi_bytes]
            .into_iter()
            .filter_map(|bytes| match bytes {
                PostingBytes::Mapped { map, .. } => Some(&map[..]),
                _ => None,
            })
    }

    /// Recreate only the posting mappings to measure first-touch page faults.
    /// This does not evict the operating system's file cache.
    #[cfg(feature = "mmap")]
    pub fn remap_postings(&mut self) -> std::io::Result<()> {
        self.tri_bytes.remap()?;
        self.bi_bytes.remap()
    }

    // ---- raw access (snapshot.rs) ----

    pub(crate) fn sorted_ids(&self) -> &[NameId] {
        &self.sorted
    }

    pub(crate) fn tri_entries(&self) -> &[TriEntry] {
        &self.tri
    }

    pub(crate) fn tri_bytes(&self) -> &[u8] {
        &self.tri_bytes
    }

    pub(crate) fn bigram_entries(&self) -> &[TriEntry] {
        &self.bi
    }

    pub(crate) fn bigram_bytes(&self) -> &[u8] {
        &self.bi_bytes
    }

    pub fn bigram_count(&self) -> usize {
        self.bi.len()
    }

    pub fn bigram_postings_len(&self) -> usize {
        self.bi_postings as usize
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

    /// Every name id, ordered by folded name bytes.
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

    /// The encoded list for a trigram, or `None` when the trigram is absent.
    ///
    /// Absent means *absent from every name in the corpus*, which is a proof of
    /// zero matches rather than a miss. That distinction is why the lists are
    /// never truncated or dropped to save memory: doing so would turn a query
    /// into a false negative, not a slow answer.
    #[inline]
    fn postings(&self, key: u32) -> Option<Posting<'_>> {
        let i = self.tri.binary_search_by(|t| t.gram().cmp(&key)).ok()?;
        let e = &self.tri[i];
        Some(Posting {
            count: e.count,
            bytes: &self.tri_bytes[e.at as usize..end_of(&self.tri, &self.tri_bytes, i)],
            bitmap: e.is_bitmap(),
        })
    }

    /// The same lookup against the bigram table.
    #[inline]
    fn bigram_posting(&self, key: u32) -> Option<Posting<'_>> {
        let i = self.bi.binary_search_by(|t| t.gram().cmp(&key)).ok()?;
        let e = &self.bi[i];
        Some(Posting {
            count: e.count,
            bytes: &self.bi_bytes[e.at as usize..end_of(&self.bi, &self.bi_bytes, i)],
            bitmap: e.is_bitmap(),
        })
    }

    /// Candidate name ids for a substring needle, sorted ascending.
    ///
    /// Returns `None` when the needle is too short to use the trigram index —
    /// the caller then falls back to a linear scan. The result is always a
    /// superset of the names that actually contain the needle: at most
    /// `MAX_NEEDLE_TRIGRAMS` of the needle's trigrams are intersected, and using
    /// fewer lists can only make the set larger.
    ///
    /// Intersecting every list is worth it even though it is the expensive half
    /// of this function. Measured on 3.08M nodes, `chrome` streams 9,227
    /// postings to cut 1,308 candidates down to 1,031 names (3,176 nodes to
    /// 1,031); skipping the later lists when they are larger than the
    /// accumulator saves the 9 µs of streaming and adds 38 µs of verification,
    /// because a candidate costs ~18 ns downstream and a posting ~1.3 ns here.
    pub fn substring_candidates(&self, needle: &[u8]) -> Option<Vec<NameId>> {
        if needle.len() < 2 {
            return None;
        }
        if needle.len() == 2 {
            // One bigram, so no intersection to do: its posting list *is* the
            // answer. This is the whole point of the second table — a
            // two-byte needle used to fall back to reading every name in the
            // corpus, which is 52 ms on a full disk and the first thing anyone
            // types.
            return Some(match self.bigram_posting(bigram(needle[0], needle[1])) {
                Some(posting) => posting.decode(),
                // Absent from the corpus, which proves zero matches the same
                // way a missing trigram does.
                None => Vec::new(),
            });
        }
        let limit = needle.len().min(MAX_NEEDLE_TRIGRAMS);
        let mut lists: Vec<Posting<'_>> = Vec::with_capacity(limit - 2);
        for w in 0..=limit - 3 {
            let key = trigram(needle[w], needle[w + 1], needle[w + 2]);
            match self.postings(key) {
                Some(p) => lists.push(p),
                None => return Some(Vec::new()), // a trigram absent from the
                                                 // corpus proves zero matches
            }
        }
        // Rarest first: the accumulator starts as small as the corpus allows,
        // and every later intersection can only shrink it. This is the one
        // place `count` has to be exact, and it is.
        lists.sort_unstable_by_key(|p| p.count);
        let mut acc = lists[0].decode();
        for posting in &lists[1..] {
            if acc.is_empty() {
                break;
            }
            acc = posting.intersect(&acc);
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

/// CSR `name_id -> [node_id]`: counting sort over the table's name column.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ATTR_DIRECTORY;

    #[test]
    fn dense_postings_preserve_decoding_intersection_and_repeated_compaction() {
        let mut bytes = Vec::new();
        let mut rows = Vec::new();
        let lists = [vec![0, 17, 63], (0..65).collect(), vec![2, 64]];
        for (key, list) in lists.iter().enumerate() {
            rows.push(TriEntry {
                key: key as u32,
                count: list.len() as u32,
                at: bytes.len() as u32,
            });
            let mut prev = 0;
            for &v in list {
                write_varint(&mut bytes, v - prev);
                prev = v;
            }
        }
        let before = bytes.len();
        adapt_postings(&mut rows, &mut bytes, 65);
        assert!(rows[1].is_bitmap());
        assert!(!rows[0].is_bitmap());
        assert!(bytes.len() < before);
        for _ in 0..2 {
            for (i, expected) in lists.iter().enumerate() {
                let posting = Posting {
                    count: rows[i].count,
                    bytes: &bytes[rows[i].at as usize..end_of(&rows, &bytes, i)],
                    bitmap: rows[i].is_bitmap(),
                };
                assert_eq!(&posting.decode(), expected);
                let acc = [0, 2, 17, 63, 64];
                let want: Vec<_> = acc.into_iter().filter(|v| expected.contains(v)).collect();
                assert_eq!(posting.intersect(&acc), want);
            }
            adapt_postings(&mut rows, &mut bytes, 65);
        }
    }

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
    fn a_two_byte_needle_is_answered_by_the_bigram_table() {
        let (names, _t, idx) = fixture();
        let cands = idx.substring_candidates(b"ch").unwrap();
        let mut got: Vec<&str> = cands.iter().map(|&n| names.get_str(n)).collect();
        got.sort_unstable();
        assert_eq!(
            got,
            ["chrome.dll", "chrome.exe", "chromedriver.exe"],
            "the bigram table has to answer exactly what the name scan would"
        );

        // Absent bigram: an empty answer, not `None`. The difference matters —
        // `None` means "ask the scan", and a corpus that provably lacks these
        // two bytes has nothing for the scan to find.
        assert_eq!(idx.substring_candidates(b"qx").unwrap(), Vec::new());
    }

    #[test]
    fn a_one_byte_needle_still_falls_back() {
        let (_names, _t, idx) = fixture();
        assert!(idx.substring_candidates(b"c").is_none());
    }

    /// The two tables have to agree with the scan on every needle they answer,
    /// which is the property the whole query path leans on. A superset would be
    /// a correctness bug the moment `by_construction` says otherwise.
    #[test]
    fn indexed_needles_agree_with_the_scan() {
        let (names, _t, idx) = fixture();
        let needles: Vec<Vec<u8>> = (b'a'..=b'z')
            .flat_map(|a| (b'a'..=b'z').map(move |b| vec![a, b]))
            .collect();
        for needle in &needles {
            let cands = idx.substring_candidates(needle).unwrap();
            let mut got: Vec<&str> = cands.iter().map(|&n| names.get_str(n)).collect();
            got.sort_unstable();
            let mut want: Vec<&str> = (0..names.len() as NameId)
                .map(|n| names.get_str(n))
                .filter(|s| crate::query::contains_fold(s.as_bytes(), needle))
                .collect();
            want.sort_unstable();
            assert_eq!(got, want, "needle {:?}", String::from_utf8_lossy(needle));
        }
    }

    #[test]
    fn varints_round_trip_at_every_width() {
        // 1, 2, 3 and 4-byte LEB128 values, since a delta can be any of them.
        for v in [
            0u32,
            1,
            0x7f,
            0x80,
            0x3fff,
            0x4000,
            0x1f_ffff,
            0x20_0000,
            u32::MAX / 2,
        ] {
            let mut buf = Vec::new();
            write_varint(&mut buf, v);
            let (back, end) = read_varint(&buf, 0);
            assert_eq!(back, v, "{v} did not round trip");
            assert_eq!(end, buf.len());
        }
    }

    #[test]
    fn a_decoded_list_is_the_list_that_was_encoded() {
        // Sparse and dense, because the deltas are what the encoding depends on.
        let (names, t, idx) = fixture();
        for i in 0..idx.trigram_count() {
            let list = idx.posting_list(i);
            assert!(list.windows(2).all(|w| w[0] < w[1]), "not ascending");
            // Every name id in the list must actually contain the trigram.
            let key = idx.trigram_at(i);
            let tri = [
                ((key >> 16) & 0xff) as u8,
                ((key >> 8) & 0xff) as u8,
                (key & 0xff) as u8,
            ];
            for nid in &list {
                let name = crate::model::fold_bytes(names.get(*nid as NameId));
                assert!(
                    name.windows(3).any(|w| w == tri),
                    "{:?} claims to contain {:?}",
                    names.get_str(*nid as NameId),
                    std::str::from_utf8(&tri).unwrap()
                );
            }
        }
        let _ = t;
    }
}
