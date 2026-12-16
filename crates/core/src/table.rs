//! File table — struct-of-arrays storage for every indexed node.
//!
//! Why SoA and not `Vec<FileEntry>`: the search hot loop only touches `name`,
//! `parent`, `attrs` and `flags`. Keeping those in separate dense arrays means a
//! predicate scan streams 13 bytes per file instead of 56, which is roughly a
//! 4x reduction in memory bandwidth — the dominant cost of a substring scan.
//!
//! Per node: 8 (frn) + 4 (parent) + 4 (name) + 4 (size) + 4 (mtime) + 4 (ctime)
//! + 2 (attrs) + 1 (flags) + 1 (depth) = 32 bytes, plus overflow sizes and the interned name
//! amortized once per *unique* name. Times are seconds since the epoch in a
//! u32 (1970..2106); attributes are the low 16 bits.

use crate::model::*;

/// Open-addressed `u64 FRN -> NodeId` map.
///
/// `std::collections::HashMap` costs ~48 bytes/entry including control bytes and
/// SipHash. With 10M files that is 500 MB we cannot afford.
///
/// # Where the 96 MB went
///
/// The first version stored the FRN next to the NodeId — 12 bytes per slot —
/// and sized itself at `1.5n` rounded up to a power of two. For 3.08M nodes
/// that is 4.6M slots rounded to 8.39M, i.e. 2.7 slots per entry, i.e. 96 MB.
///
/// Two changes, and neither costs anything at query time because no query
/// touches this structure:
///
/// 1. **The FRN is not stored.** A slot holds only the NodeId, and a probe
///    confirms the hit by reading `frn[node]` out of the table's own column.
///    That column exists and is already paid for; the map was keeping a second
///    copy of 3M u64s.
/// 2. **Capacity is not a power of two.** Rounding 4.6M up to 8.4M was most of
///    the waste. Slot selection uses Lemire's multiply-shift instead of a mask,
///    so any capacity works.
///
/// 96 MB becomes ~15 MB. The cost is one extra cache line per probe, and the
/// probe and the node are usually created together so it is warm.
#[derive(Clone, Default)]
pub struct FrnMap {
    /// NodeId per slot, or `NO_SLOT`.
    ///
    /// The FRN lives in `FileTable::frn`, which is why every method here takes
    /// that column as an argument.
    slots: Vec<NodeId>,
    /// Slot count as `u64` for the multiply-shift. Zero means "not allocated".
    cap: u64,
    len: usize,
}

/// An empty slot. A real NodeId can only reach this after 4 billion nodes, and
/// the table would have run out of address space first.
const NO_SLOT: NodeId = u32::MAX;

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
    /// Lemire's fastrange: `hash % cap` without the division, and without
    /// requiring `cap` to be a power of two.
    #[inline]
    fn slot(key: u64, cap: u64) -> u64 {
        ((mix(key) as u128 * cap as u128) >> 64) as u64
    }

    pub fn with_capacity(n: usize) -> Self {
        // 0.75 load, not 0.8: `insert` grows as soon as the table passes 0.8,
        // and a table sized for exactly `n` entries sits *at* 0.8 when the nth
        // one lands — so the last insert of a 3M-node rebuild doubled the whole
        // map and then threw the old one away. A third more slots than entries
        // leaves the headroom that costs 1 MB instead of 15.
        let cap = (n.max(16) as u64 * 4 / 3).max(16);
        Self {
            slots: vec![NO_SLOT; cap as usize],
            cap,
            len: 0,
        }
    }

    #[inline]
    pub fn get(&self, frn_col: &[u64], frn: u64) -> Option<NodeId> {
        if self.cap == 0 || frn == 0 {
            return None;
        }
        let mut idx = Self::slot(frn, self.cap);
        loop {
            let node = self.slots[idx as usize];
            if node == NO_SLOT {
                return None;
            }
            if frn_col[node as usize] == frn {
                return Some(node);
            }
            idx += 1;
            if idx == self.cap {
                idx = 0;
            }
        }
    }

    pub fn insert(&mut self, frn_col: &[u64], frn: u64, node: NodeId) {
        if frn == 0 {
            return;
        }
        if self.cap == 0 {
            *self = Self::with_capacity(1024);
        }
        let mut idx = Self::slot(frn, self.cap);
        loop {
            let at = self.slots[idx as usize];
            if at == NO_SLOT {
                self.slots[idx as usize] = node;
                self.len += 1;
                if self.len * 10 > self.slots.len() * 8 {
                    self.grow(frn_col);
                }
                return;
            }
            if frn_col[at as usize] == frn {
                self.slots[idx as usize] = node;
                return;
            }
            idx += 1;
            if idx == self.cap {
                idx = 0;
            }
        }
    }

    fn grow(&mut self, frn_col: &[u64]) {
        // Doubling leaves the new table at 0.4 load, so a steady drip of
        // inserts does not rehash on every batch.
        let cap = (self.len as u64 * 2 * 5 / 4).max(16);
        let mut slots = vec![NO_SLOT; cap as usize];
        for i in 0..self.slots.len() {
            let node = self.slots[i];
            if node == NO_SLOT {
                continue;
            }
            let mut idx = Self::slot(frn_col[node as usize], cap);
            while slots[idx as usize] != NO_SLOT {
                idx += 1;
                if idx == cap {
                    idx = 0;
                }
            }
            slots[idx as usize] = node;
        }
        self.slots = slots;
        self.cap = cap;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn heap_bytes(&self) -> usize {
        self.slots.capacity() * 4
    }
}

#[derive(Clone, Default)]
pub struct FileTable {
    pub frn: Vec<u64>,
    pub parent: Vec<NodeId>,
    pub name: Vec<NameId>,
    pub size: crate::sizes::SizeColumn,
    /// Stored as seconds since the epoch; see [`crate::model::encode_time`].
    /// A timestamp outside 1970..2106 is stored as unknown.
    pub mtime: Vec<u32>,
    pub ctime: Vec<u32>,
    /// The low 16 bits of the file attributes. Everything the engine queries
    /// (directory, hidden, system, reparse point) lives there.
    pub attrs: Vec<u16>,
    pub flags: Vec<u8>,
    /// Distance from the root, saturating at 255.
    ///
    /// Stored rather than walked because ranking needs it for *every* candidate:
    /// a parent-chain walk is ~10 dependent loads, and on a query that matches a
    /// third of the corpus that is the entire query budget. One byte per node is
    /// 519 KB at 500k and buys an O(1) `depth_of`.
    ///
    /// It is also what makes the ranking independent of `--limit`. The depth
    /// bonus used to be added to the survivors only, so `--limit 1` could return
    /// a different file than the first of `--limit 10`.
    pub depth: Vec<u8>,
    pub frn_map: FrnMap,
}

impl FileTable {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            frn: Vec::with_capacity(n),
            parent: Vec::with_capacity(n),
            name: Vec::with_capacity(n),
            size: crate::sizes::SizeColumn::with_capacity(n),
            mtime: Vec::with_capacity(n),
            ctime: Vec::with_capacity(n),
            attrs: Vec::with_capacity(n),
            flags: Vec::with_capacity(n),
            depth: Vec::with_capacity(n),
            frn_map: FrnMap::with_capacity(n),
        }
    }

    /// A table with nothing allocated, for a caller that is about to fill every
    /// column from somewhere else.
    ///
    /// `with_capacity` sizes nine vectors and a map. A loader then replaces all
    /// ten with data read from the file, so sizing them first means holding a
    /// second copy of the whole table for exactly as long as it takes to throw
    /// it away — 49 bytes a node, 148 MB on a three-million-node index, and it
    /// showed up as the entire remaining gap in the load peak.
    pub fn empty() -> Self {
        Self {
            frn: Vec::new(),
            parent: Vec::new(),
            name: Vec::new(),
            size: crate::sizes::SizeColumn::new(),
            mtime: Vec::new(),
            ctime: Vec::new(),
            attrs: Vec::new(),
            flags: Vec::new(),
            depth: Vec::new(),
            frn_map: FrnMap::with_capacity(0),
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
        self.attrs[n as usize] as u32
    }

    /// Decoded timestamp for a node, with `TIME_UNKNOWN` for a missing one.
    #[inline]
    pub fn mtime_at(&self, n: NodeId) -> i64 {
        decode_time(self.mtime[n as usize])
    }

    #[inline]
    pub fn ctime_at(&self, n: NodeId) -> i64 {
        decode_time(self.ctime[n as usize])
    }

    #[inline]
    pub fn set_mtime(&mut self, n: NodeId, ts: i64) {
        self.mtime[n as usize] = encode_time(ts);
    }

    #[inline]
    pub fn set_ctime(&mut self, n: NodeId, ts: i64) {
        self.ctime[n as usize] = encode_time(ts);
    }

    #[inline]
    pub fn set_attrs(&mut self, n: NodeId, attrs: u32) {
        self.attrs[n as usize] = attrs as u16;
    }

    #[inline]
    pub fn is_dir_node(&self, n: NodeId) -> bool {
        is_dir(self.attrs_of(n))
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
        self.mtime.push(encode_time(mtime));
        self.ctime.push(encode_time(ctime));
        self.attrs.push(attrs as u16);
        self.flags.push(flags);
        // Callers that know the parent fix this up (`Mutator::upsert`); the DFS
        // layout recomputes the whole column.
        self.depth.push(0);
        self.frn_map.insert(&self.frn, frn, node);
        node
    }

    pub fn mark_deleted(&mut self, n: NodeId) {
        self.flags[n as usize] |= FLAG_DELETED;
    }

    pub fn heap_bytes(&self) -> usize {
        (self.frn.capacity() * 8)
            + (self.parent.capacity() * 4)
            + (self.name.capacity() * 4)
            + self.size.heap_bytes()
            + (self.mtime.capacity() * 4)
            + (self.ctime.capacity() * 4)
            + (self.attrs.capacity() * 2)
            + self.flags.capacity()
            + self.depth.capacity()
            + self.frn_map.heap_bytes()
    }

    /// The per-node columns alone, without the derived `frn_map`.
    ///
    /// Split out because the two have opposite characters: the columns are the
    /// index, and `frn_map` is a maintenance aid that no query touches. A single
    /// "table" number hides that a fifth of the resident set exists only so that
    /// `apply` can find a node by FRN.
    pub fn column_bytes(&self) -> usize {
        self.heap_bytes() - self.frn_map.heap_bytes()
    }

    pub fn frn_map_bytes(&self) -> usize {
        self.frn_map.heap_bytes()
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
        self.depth.shrink_to_fit();
    }

    /// Reserve headroom for incremental inserts.
    ///
    /// `read_snapshot` builds with `capacity == len`, so the first insert after
    /// a load reallocates every column — a ~1 ms stall on the first filesystem
    /// event, for a 40 MB copy. A small over-allocation (1.5%) removes it.
    ///
    /// `reserve_exact` and not `reserve`: the latter is allowed to double, and
    /// doubling a 519k-row table costs 30 MB of resident memory for 365 KB of
    /// headroom. The 8,118th insert reallocates instead, which is the right
    /// trade — the point is to avoid a stall on the *first* event, not to
    /// promise zero reallocations forever.
    pub fn reserve(&mut self, extra: usize) {
        self.frn.reserve_exact(extra);
        self.parent.reserve_exact(extra);
        self.name.reserve_exact(extra);
        self.size.reserve_exact(extra);
        self.mtime.reserve_exact(extra);
        self.ctime.reserve_exact(extra);
        self.attrs.reserve_exact(extra);
        self.flags.reserve_exact(extra);
        self.depth.reserve_exact(extra);
    }

    /// The node carrying this filesystem id, if it is in the table.
    ///
    /// This is the only way in: the map stores NodeIds and reads the FRN back
    /// out of the `frn` column to confirm a hit, so it cannot be queried on its
    /// own. A tombstoned node is still returned — callers check `is_deleted`,
    /// because "the FRN is known but the file is gone" and "the FRN is unknown"
    /// are different answers.
    #[inline]
    pub fn node_for_frn(&self, frn: u64) -> Option<NodeId> {
        self.frn_map.get(&self.frn, frn)
    }

    /// Rebuild the FRN map from the `frn` column (after deserialization).
    pub fn rebuild_frn_map(&mut self) {
        let mut map = FrnMap::with_capacity(self.len());
        for n in 0..self.len() {
            let frn = self.frn[n];
            if frn != 0 {
                map.insert(&self.frn, frn, n as NodeId);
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

/// Result of laying the table out in depth-first order.
///
/// The point of this renumbering: after a pre-order DFS, **a directory's entire
/// subtree is a contiguous range of `NodeId`s starting at the directory
/// itself**. `path:` queries stop being a full scan and become
/// `dir..dir_end(dir)` — a slice, not a walk.
///
/// The alternative (storing `tin`/`tout` per node) costs 8 bytes per *node*;
/// this costs 8 bytes per *directory*, and directories are ~5% of a corpus. At
/// 10M files that is 4 MB instead of 80 MB.
pub struct DfsLayout {
    /// New index -> old node.
    pub order: Vec<NodeId>,
    /// Old node -> new id.
    pub new_id: Vec<NodeId>,
    /// New index -> new parent.
    pub parent: Vec<NodeId>,
    /// `(dir, end_exclusive)` for every directory, ascending.
    pub dir_end: Vec<(NodeId, u32)>,
    /// New ids of the roots, in the same order as the input.
    pub roots: Vec<NodeId>,
}

/// Compute a pre-order DFS layout without touching the table.
///
/// Iterative on purpose: a 10M-node tree can be deeper than any sane stack.
/// Unreachable nodes (a cycle, or an orphan whose parent vanished) are appended
/// afterwards rather than dropped — losing a file because the parent chain is
/// broken would be worse than an unreachable node.
pub fn dfs_layout(table: &FileTable, roots: &[NodeId]) -> DfsLayout {
    let n = table.len();
    let children = ChildrenIndex::build(table);
    let mut new_id = vec![NODE_NONE; n];
    let mut order: Vec<NodeId> = Vec::with_capacity(n);
    let mut dir_end: Vec<(NodeId, u32)> = Vec::with_capacity(n / 16 + 16);
    let mut root_ids: Vec<NodeId> = Vec::with_capacity(roots.len());

    for &r in roots {
        if (r as usize) < n && new_id[r as usize] == NODE_NONE {
            new_id[r as usize] = order.len() as NodeId;
            root_ids.push(new_id[r as usize]);
            dfs_from(table, &children, r, &mut new_id, &mut order, &mut dir_end);
        }
    }
    // Anything the DFS did not reach: treat each as an extra root so its own
    // subtree still ends up contiguous.
    for node in 0..n as NodeId {
        if new_id[node as usize] == NODE_NONE {
            new_id[node as usize] = order.len() as NodeId;
            root_ids.push(new_id[node as usize]);
            dfs_from(
                table,
                &children,
                node,
                &mut new_id,
                &mut order,
                &mut dir_end,
            );
        }
    }

    let mut parent = vec![NODE_NONE; n];
    for (new, &old) in order.iter().enumerate() {
        let p = table.parent[old as usize];
        parent[new] = if p == NODE_NONE || p == old || p as usize >= n {
            NODE_NONE
        } else {
            new_id[p as usize]
        };
    }
    dir_end.sort_unstable_by_key(|&(d, _)| d);

    DfsLayout {
        order,
        new_id,
        parent,
        dir_end,
        roots: root_ids,
    }
}

/// Iterative pre-order walk from `start`, appending to `order`.
///
/// `new_id[start]` must already be set; `start` is appended here. A directory's
/// `dir_end` is recorded on pop, when `order.len()` is by construction the end
/// of its subtree.
fn dfs_from(
    table: &FileTable,
    children: &ChildrenIndex,
    start: NodeId,
    new_id: &mut [NodeId],
    order: &mut Vec<NodeId>,
    dir_end: &mut Vec<(NodeId, u32)>,
) {
    let mut stack: Vec<(NodeId, usize)> = Vec::with_capacity(32);
    order.push(start);
    stack.push((start, 0));
    loop {
        let Some(&(node, pos)) = stack.last() else {
            break;
        };
        let ch = children.children(node);
        if pos < ch.len() {
            let c = ch[pos];
            stack.last_mut().unwrap().1 += 1;
            if new_id[c as usize] == NODE_NONE {
                new_id[c as usize] = order.len() as NodeId;
                order.push(c);
                stack.push((c, 0));
            }
            continue;
        }
        if table.is_dir_node(node) {
            dir_end.push((new_id[node as usize], order.len() as u32));
        }
        stack.pop();
    }
}

/// Rewrite the table into the layout's order. Rebuilds the FRN map and the
/// root flags, because both are keyed by node id.
pub fn apply_layout(table: &mut FileTable, layout: &DfsLayout) -> Vec<(NodeId, u32)> {
    let n = layout.order.len();
    let mut out = FileTable::with_capacity(n);
    for (new, &old) in layout.order.iter().enumerate() {
        let i = old as usize;
        out.push(
            table.frn[i],
            layout.parent[new],
            table.name[i],
            table.size.get(i),
            table.mtime_at(old),
            table.ctime_at(old),
            table.attrs_of(old),
            table.flags[i] & !FLAG_ROOT,
        );
    }
    for &r in &layout.roots {
        out.flags[r as usize] |= FLAG_ROOT;
    }
    // Depth in one forward pass: `order` is pre-order, so a parent is always
    // laid down before its children and `depth[parent]` is already final.
    for new in 0..n {
        let p = layout.parent[new];
        out.depth[new] = if p == NODE_NONE || p as usize >= new {
            0
        } else {
            out.depth[p as usize].saturating_add(1)
        };
    }
    *table = out;
    layout.dir_end.clone()
}

/// Resolve parent FRNs into `NodeId`s after a bulk enumeration.
///
/// Enumeration order is arbitrary: a child can be seen before its parent. So we
/// store `parent_frn` during the scan and link afterwards in one pass.
pub fn link_parents(table: &mut FileTable, parent_frn: &[u64], roots: &mut Vec<NodeId>) {
    roots.clear();
    for node in 0..table.len() {
        let pfrn = parent_frn[node];
        let parent = table.node_for_frn(pfrn);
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
            table.size.get(node),
            table.mtime_at(node as NodeId),
            table.ctime_at(node as NodeId),
            table.attrs_of(node as NodeId),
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
        // The map stores NodeIds and reads the FRN back out of this column, so
        // the column has to exist alongside it. NodeId `i` carries FRN `i*7`.
        let frn_col: Vec<u64> = (0..5000u64).map(|i| i * 7).collect();
        let mut m = FrnMap::with_capacity(8);
        for i in 1..5000u64 {
            m.insert(&frn_col, i * 7, i as NodeId);
        }
        for i in 1..5000u64 {
            assert_eq!(m.get(&frn_col, i * 7), Some(i as NodeId));
        }
        assert_eq!(m.get(&frn_col, 3), None);
        // FRN 0 is "unknown" on every backend and must never be stored.
        assert_eq!(m.get(&frn_col, 0), None);
    }

    #[test]
    fn the_frn_map_stays_small() {
        // The whole point of the rewrite: 4 bytes per slot at 0.75 load, not
        // 12 bytes per slot at 2.7 slots per entry. 3M nodes used to cost
        // 96 MB; the budget here is 17.
        let n = 3_000_000usize;
        let m = FrnMap::with_capacity(n);
        assert!(
            m.heap_bytes() <= 17 << 20,
            "{} bytes for {n} nodes",
            m.heap_bytes()
        );
    }

    #[test]
    fn dfs_layout_makes_subtrees_contiguous() {
        let mut names = NamePool::new();
        let mut t = FileTable::with_capacity(8);
        let n_root = names.intern(b"/");
        let n_a = names.intern(b"a");
        let n_b = names.intern(b"b.txt");
        let n_c = names.intern(b"c.txt");
        t.push(1, NODE_NONE, n_root, 0, 0, 0, ATTR_DIRECTORY, 0);
        t.push(2, NODE_NONE, n_a, 0, 0, 0, ATTR_DIRECTORY, 0);
        t.push(3, NODE_NONE, n_b, 10, 0, 0, 0, 0);
        t.push(4, NODE_NONE, n_c, 20, 0, 0, 0, 0);
        let parent_frn = vec![1u64, 1, 2, 1];
        let mut roots = Vec::new();
        link_parents(&mut t, &parent_frn, &mut roots);
        assert_eq!(roots, vec![0]);

        let layout = dfs_layout(&t, &roots);
        assert_eq!(layout.order, vec![0, 1, 2, 3], "pre-order: / a b.txt c.txt");
        // `/` covers everything, `a` covers itself plus b.txt.
        assert_eq!(layout.dir_end, vec![(0, 4), (1, 3)]);

        let dir_end = apply_layout(&mut t, &layout);
        assert_eq!(dir_end, vec![(0, 4), (1, 3)]);
        assert_eq!(t.parent[2], 1, "b.txt now points at a's new id");
        assert_eq!(t.frn[2], 3, "identity follows the node, not the position");
        assert!(t.is_root(0));
        assert_eq!(t.node_for_frn(4), Some(3));
    }

    #[test]
    fn dfs_layout_keeps_unreachable_nodes() {
        let mut names = NamePool::new();
        let mut t = FileTable::with_capacity(4);
        let n = names.intern(b"orphan");
        // Parent points at a node that no longer exists: unreachable but must
        // not be dropped.
        t.push(9, 7, n, 1, 0, 0, 0, 0);
        let layout = dfs_layout(&t, &[]);
        assert_eq!(layout.order.len(), 1);
        assert_eq!(layout.parent[0], NODE_NONE);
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
