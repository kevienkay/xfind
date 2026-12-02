//! File table — struct-of-arrays storage for every indexed node.
//!
//! Why SoA and not `Vec<FileEntry>`: the search hot loop only touches `name`,
//! `parent`, `attrs` and `flags`. Keeping those in separate dense arrays means a
//! predicate scan streams 13 bytes per file instead of 56, which is roughly a
//! 4x reduction in memory bandwidth — the dominant cost of a substring scan.
//!
//! Per node: 8 (frn) + 4 (parent) + 4 (name) + 8 (size) + 8 (mtime) + 8 (ctime)
//! + 4 (attrs) + 1 (flags) = 45 bytes, plus the interned name amortized once per
//! *unique* name.

use crate::model::*;

/// Open-addressed `u64 FRN -> NodeId` map.
///
/// `std::collections::HashMap` costs ~48 bytes/entry including control bytes and
/// SipHash. With 10M files that is 500 MB we cannot afford; this is 12 bytes per
/// slot at 0.7 load factor.
#[derive(Clone, Default)]
pub struct FrnMap {
    keys: Vec<u64>,
    vals: Vec<u32>,
    mask: usize,
    len: usize,
}

/// splitmix64 finalizer.
///
/// Masking the raw key is a trap: NTFS MFT record numbers are near-sequential
/// and APFS inode numbers are heavily aligned, so `frn & mask` collapses into a
/// handful of buckets and linear probing degrades to O(n^2). Mixing first costs
/// one multiply chain and keeps the map at O(1).
#[inline]
fn mix(z: u64) -> u64 {
    let mut z = z;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl FrnMap {
    #[inline]
    fn slot(key: u64, mask: usize) -> usize {
        (mix(key) as usize) & mask
    }

    pub fn with_capacity(n: usize) -> Self {
        let cap = (n.max(16) * 2).next_power_of_two();
        Self {
            keys: vec![0; cap],
            vals: vec![0; cap],
            mask: cap - 1,
            len: 0,
        }
    }

    #[inline]
    pub fn get(&self, frn: u64) -> Option<NodeId> {
        if self.keys.is_empty() || frn == 0 {
            return None;
        }
        let mut idx = Self::slot(frn, self.mask);
        loop {
            let k = self.keys[idx];
            if k == 0 {
                return None;
            }
            if k == frn {
                return Some(self.vals[idx]);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    pub fn insert(&mut self, frn: u64, node: NodeId) {
        if frn == 0 {
            return;
        }
        if self.keys.is_empty() {
            *self = Self::with_capacity(1024);
        }
        let mut idx = Self::slot(frn, self.mask);
        loop {
            let k = self.keys[idx];
            if k == 0 {
                self.keys[idx] = frn;
                self.vals[idx] = node;
                self.len += 1;
                if self.len * 10 > self.keys.len() * 7 {
                    self.grow();
                }
                return;
            }
            if k == frn {
                self.vals[idx] = node;
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn grow(&mut self) {
        let cap = (self.len * 2).next_power_of_two();
        let mut keys = vec![0u64; cap];
        let mut vals = vec![0u32; cap];
        let mask = cap - 1;
        for i in 0..self.keys.len() {
            let k = self.keys[i];
            if k == 0 {
                continue;
            }
            let mut idx = Self::slot(k, mask);
            while keys[idx] != 0 {
                idx = (idx + 1) & mask;
            }
            keys[idx] = k;
            vals[idx] = self.vals[i];
        }
        self.keys = keys;
        self.vals = vals;
        self.mask = mask;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn heap_bytes(&self) -> usize {
        (self.keys.capacity() + self.vals.capacity()) * 8
    }
}

#[derive(Clone, Default)]
pub struct FileTable {
    pub frn: Vec<u64>,
    pub parent: Vec<NodeId>,
    pub name: Vec<NameId>,
    pub size: Vec<u64>,
    pub mtime: Vec<i64>,
    pub ctime: Vec<i64>,
    pub attrs: Vec<u32>,
    pub flags: Vec<u8>,
    pub frn_map: FrnMap,
}

impl FileTable {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            frn: Vec::with_capacity(n),
            parent: Vec::with_capacity(n),
            name: Vec::with_capacity(n),
            size: Vec::with_capacity(n),
            mtime: Vec::with_capacity(n),
            ctime: Vec::with_capacity(n),
            attrs: Vec::with_capacity(n),
            flags: Vec::with_capacity(n),
            frn_map: FrnMap::with_capacity(n),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.frn.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frn.is_empty()
    }

    #[inline]
    pub fn is_deleted(&self, n: NodeId) -> bool {
        self.flags[n as usize] & FLAG_DELETED != 0
    }

    #[inline]
    pub fn is_root(&self, n: NodeId) -> bool {
        self.flags[n as usize] & FLAG_ROOT != 0
    }

    #[inline]
    pub fn attrs_of(&self, n: NodeId) -> u32 {
        self.attrs[n as usize]
    }

    #[inline]
    pub fn is_dir_node(&self, n: NodeId) -> bool {
        is_dir(self.attrs[n as usize])
    }

    #[inline]
    pub fn name_of(&self, n: NodeId) -> NameId {
        self.name[n as usize]
    }

    #[inline]
    pub fn parent_of(&self, n: NodeId) -> NodeId {
        self.parent[n as usize]
    }

    pub fn push(
        &mut self,
        frn: u64,
        parent: NodeId,
        name: NameId,
        size: u64,
        mtime: i64,
        ctime: i64,
        attrs: u32,
        flags: u8,
    ) -> NodeId {
        let node = self.frn.len() as NodeId;
        self.frn.push(frn);
        self.parent.push(parent);
        self.name.push(name);
        self.size.push(size);
        self.mtime.push(mtime);
        self.ctime.push(ctime);
        self.attrs.push(attrs);
        self.flags.push(flags);
        self.frn_map.insert(frn, node);
        node
    }

    pub fn mark_deleted(&mut self, n: NodeId) {
        self.flags[n as usize] |= FLAG_DELETED;
    }

    pub fn heap_bytes(&self) -> usize {
        (self.frn.capacity() * 8)
            + (self.parent.capacity() * 4)
            + (self.name.capacity() * 4)
            + (self.size.capacity() * 8)
            + (self.mtime.capacity() * 8)
            + (self.ctime.capacity() * 8)
            + (self.attrs.capacity() * 4)
            + self.flags.capacity()
            + self.frn_map.heap_bytes()
    }

    /// Release growth overshoot. `Vec` doubling leaves up to 2x slack, which at
    /// 10M files is hundreds of megabytes of resident memory doing nothing.
    pub fn shrink(&mut self) {
        self.frn.shrink_to_fit();
        self.parent.shrink_to_fit();
        self.name.shrink_to_fit();
        self.size.shrink_to_fit();
        self.mtime.shrink_to_fit();
        self.ctime.shrink_to_fit();
        self.attrs.shrink_to_fit();
        self.flags.shrink_to_fit();
    }

    /// Reserve headroom for incremental inserts.
    ///
    /// `read_snapshot` builds with `capacity == len`, so the first insert after
    /// a load reallocates every column — a ~1 ms stall on the first filesystem
    /// event, for a 40 MB copy. A small over-allocation (1.5%) removes it.
    pub fn reserve(&mut self, extra: usize) {
        self.frn.reserve(extra);
        self.parent.reserve(extra);
        self.name.reserve(extra);
        self.size.reserve(extra);
        self.mtime.reserve(extra);
        self.ctime.reserve(extra);
        self.attrs.reserve(extra);
        self.flags.reserve(extra);
    }

    /// Rebuild the FRN map from the `frn` column (after deserialization).
    pub fn rebuild_frn_map(&mut self) {
        let mut map = FrnMap::with_capacity(self.len());
        for n in 0..self.len() {
            let frn = self.frn[n];
            if frn != 0 {
                map.insert(frn, n as NodeId);
            }
        }
        self.frn_map = map;
    }
}

/// CSR child lists, built on demand.
///
/// Used for subtree deletes (a directory delete invalidates every descendant)
/// and for `path:` prefix pruning. Rebuilding is a single O(n) counting sort, so
/// we do it once per USN batch rather than maintaining `Vec<Vec<NodeId>>`
/// (which would cost ~24 bytes of slack per directory).
pub struct ChildrenIndex {
    offsets: Vec<u32>,
    ids: Vec<NodeId>,
}

impl ChildrenIndex {
    pub fn build(table: &FileTable) -> Self {
        let n = table.len();
        let mut counts = vec![0u32; n + 1];
        for node in 0..n {
            let p = table.parent[node];
            if p != NODE_NONE && (p as usize) < n {
                counts[p as usize + 1] += 1;
            }
        }
        for i in 0..n {
            counts[i + 1] += counts[i];
        }
        let mut cursor = counts.clone();
        let mut ids = vec![0u32; counts[n] as usize];
        for node in 0..n {
            let p = table.parent[node];
            if p != NODE_NONE && (p as usize) < n {
                let slot = &mut cursor[p as usize];
                ids[*slot as usize] = node as NodeId;
                *slot += 1;
            }
        }
        Self {
            offsets: counts,
            ids,
        }
    }

    pub fn children(&self, node: NodeId) -> &[NodeId] {
        let s = self.offsets[node as usize] as usize;
        let e = self.offsets[node as usize + 1] as usize;
        &self.ids[s..e]
    }

    pub fn heap_bytes(&self) -> usize {
        (self.offsets.capacity() + self.ids.capacity()) * 4
    }
}

/// Resolve parent FRNs into `NodeId`s after a bulk enumeration.
///
/// Enumeration order is arbitrary: a child can be seen before its parent. So we
/// store `parent_frn` during the scan and link afterwards in one pass.
pub fn link_parents(table: &mut FileTable, parent_frn: &[u64], roots: &mut Vec<NodeId>) {
    roots.clear();
    for node in 0..table.len() {
        let pfrn = parent_frn[node];
        let parent = table.frn_map.get(pfrn);
        match parent {
            Some(p) if p != node as NodeId => {
                table.parent[node] = p;
            }
            _ => {
                table.parent[node] = NODE_NONE;
                table.flags[node] |= FLAG_ROOT;
                roots.push(node as NodeId);
            }
        }
    }
    // Self-referential roots (parent_frn == own frn) are volume roots.
    for node in 0..table.len() {
        if table.frn[node] == parent_frn[node] {
            table.parent[node] = NODE_NONE;
            table.flags[node] |= FLAG_ROOT;
            if !roots.contains(&(node as NodeId)) {
                roots.push(node as NodeId);
            }
        }
    }
}

/// Drop tombstones and any node whose ancestor chain is deleted.
///
/// Called after a batch of USN changes. Returns `(old_node -> new_node)` mapping
/// so the caller can keep its own references (e.g. roots) valid.
pub fn compact(table: &mut FileTable, roots: &[NodeId]) -> (FileTable, Vec<Option<NodeId>>) {
    let n = table.len();
    let mut alive = vec![false; n];
    let children = ChildrenIndex::build(table);
    let mut stack: Vec<NodeId> = roots.to_vec();
    while let Some(node) = stack.pop() {
        if alive[node as usize] || table.is_deleted(node) {
            continue;
        }
        alive[node as usize] = true;
        for &c in children.children(node) {
            if !alive[c as usize] {
                stack.push(c);
            }
        }
    }

    let mut remap = vec![None; n];
    let mut out = FileTable::with_capacity(n);
    for node in 0..n {
        if !alive[node] {
            continue;
        }
        let new_id = out.push(
            table.frn[node],
            NODE_NONE,
            table.name[node],
            table.size[node],
            table.mtime[node],
            table.ctime[node],
            table.attrs[node],
            table.flags[node] & !FLAG_ROOT,
        );
        remap[node] = Some(new_id);
    }
    for node in 0..n {
        if let Some(new_id) = remap[node] {
            let p = table.parent[node];
            out.parent[new_id as usize] = remap
                .get(p as usize)
                .copied()
                .flatten()
                .unwrap_or(NODE_NONE);
        }
    }
    (out, remap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::namepool::NamePool;

    #[test]
    fn frn_map_roundtrip() {
        let mut m = FrnMap::with_capacity(8);
        for i in 1..5000u64 {
            m.insert(i * 7, i as NodeId);
        }
        for i in 1..5000u64 {
            assert_eq!(m.get(i * 7), Some(i as NodeId));
        }
        assert_eq!(m.get(3), None);
    }

    #[test]
    fn link_and_compact() {
        let mut names = NamePool::new();
        let mut t = FileTable::with_capacity(8);
        let root_name = names.intern(b"root");
        let a_name = names.intern(b"a");
        let b_name = names.intern(b"b");
        let root = t.push(1, NODE_NONE, root_name, 0, 0, 0, ATTR_DIRECTORY, 0);
        let a = t.push(2, NODE_NONE, a_name, 10, 0, 0, ATTR_DIRECTORY, 0);
        let b = t.push(3, NODE_NONE, b_name, 20, 0, 0, 0, 0);
        let parent_frn = vec![1u64, 1, 2];
        let mut roots = Vec::new();
        link_parents(&mut t, &parent_frn, &mut roots);
        assert_eq!(t.parent[a as usize], root);
        assert_eq!(t.parent[b as usize], a);
        assert_eq!(roots, vec![root]);

        // Delete `a`: `b` must disappear too, because it lived under `a`.
        t.mark_deleted(a);
        let (compacted, _) = compact(&mut t, &roots);
        assert_eq!(compacted.len(), 1);
        assert_eq!(compacted.name_of(0), root_name);
    }
}
