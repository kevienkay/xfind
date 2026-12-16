//! Snapshot = the immutable searchable state, plus the builder that produces it.
//!
//! Concurrency model (see docs/PHASE0.md §8): the UI holds `Arc<Snapshot>`,
//! search takes no locks at all, and the indexer builds a *new* snapshot in the
//! background then swaps the `Arc`. A search that started on the old snapshot
//! keeps running against consistent data and simply finishes slightly stale.

use std::sync::Arc;

use crate::index::NameIndex;
use crate::model::*;
use crate::namepool::NamePool;
use crate::table::{link_parents, FileTable};

pub struct Snapshot {
    pub volume_id: u32,
    pub generation: u64,
    pub built_at: i64,
    pub sep: u8,
    pub table: FileTable,
    pub names: NamePool,
    pub index: NameIndex,
    pub roots: Vec<NodeId>,
    /// Nodes whose *name* changed, or that were inserted, since `index` was
    /// built. Sorted and deduplicated.
    ///
    /// The name index is only a **candidate generator**: correctness comes from
    /// re-evaluating the whole expression against the current table. So the only
    /// thing an incremental update must guarantee is that the candidate set
    /// remains a *superset* of the true match set. Postings that are merely
    /// stale (old name, deleted node) cost nothing — `eval` filters them out.
    /// Postings that are *missing* are the danger, and they are exactly what
    /// this list records. Rebuilding the index clears it.
    pub delta: Vec<NodeId>,
    /// Live tombstone count. Kept as a counter so the "should we compact?"
    /// decision is O(1) rather than an O(n) scan on every batch.
    pub tombs: usize,
    /// `(dir, end_exclusive)` for every directory, ascending by `dir`.
    ///
    /// The table is stored in pre-order DFS order, so a directory's whole
    /// subtree is `dir..end` — no per-node `tin`/`tout` columns, no child lists
    /// at query time. See [`crate::table::dfs_layout`].
    ///
    /// Nodes inserted *after* the layout was computed sit at the end of the
    /// table and are therefore outside every range; they are covered by
    /// `delta`, which every query already unions in.
    pub dir_end: Vec<(NodeId, u32)>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub nodes: usize,
    pub files: usize,
    pub dirs: usize,
    pub names: usize,
    /// The name bytes themselves.
    pub name_arena_bytes: usize,
    /// The arena *plus* the three arrays that make a name id and a name string
    /// reachable: offsets (4 bytes a name plus a sentinel), hashes (4) and the open-addressed
    /// bucket table (about 10.7, since it is sized at twice the count).
    ///
    /// These used to be counted nowhere, so `total_bytes` reported 23% less
    /// than the process had actually allocated — and the per-node figure this
    /// project quotes came from that number. `name_arena_bytes` stays separate
    /// because "how much is the text" is a question worth being able to ask.
    pub name_pool_bytes: usize,
    pub table_bytes: usize,
    /// The per-node columns, i.e. `table_bytes` minus the derived `frn_map`.
    pub column_bytes: usize,
    pub frn_map_bytes: usize,
    pub index_bytes: usize,
    pub trigrams: usize,
    pub postings: usize,
    /// Bigram table. Separate counters from the trigram ones because the two
    /// are compared, not summed: bigrams are denser per key and there are far
    /// fewer of them, and that ratio is what the memory cost buys.
    pub bigrams: usize,
    pub bigram_postings: usize,
    /// Subtree range table: 8 bytes per directory.
    pub subtree_bytes: usize,
}

impl Stats {
    pub fn total_bytes(&self) -> usize {
        self.name_pool_bytes + self.table_bytes + self.index_bytes + self.subtree_bytes
    }
}

impl Snapshot {
    /// Reconstruct the full path by walking parent links. The path is *derived*,
    /// never stored: at 10M files, storing `C:\Users\Kevin\Documents\...` per row
    /// would cost more than the entire rest of the index.
    pub fn path_into(&self, node: NodeId, buf: &mut Vec<u8>) {
        let mut spans = Vec::with_capacity(16);
        self.path_into_scratch(node, &mut spans, buf);
    }

    /// Allocation-free path reconstruction for the search hot loop.
    ///
    /// The naive version allocates a `Vec` per candidate; over a 500k-node scan
    /// that alone costs ~70 ms. Callers pass reusable scratch instead.
    pub fn path_into_scratch(&self, node: NodeId, spans: &mut Vec<(u32, u32)>, out: &mut Vec<u8>) {
        spans.clear();
        let mut cur = node;
        loop {
            spans.push(self.names.span(self.table.name[cur as usize]));
            let p = self.table.parent[cur as usize];
            if p == NODE_NONE || p == cur {
                break;
            }
            cur = p;
        }
        out.clear();
        let arena = self.names.arena();
        for (i, &(off, len)) in spans.iter().rev().enumerate() {
            // A root named "/" (or "C:") already terminates the path, so do not
            // add a second separator: "/Users" not "//Users".
            if i > 0 && out.last() != Some(&self.sep) {
                out.push(self.sep);
            }
            out.extend_from_slice(&arena[off as usize..(off + len) as usize]);
        }
    }

    pub fn path_of(&self, node: NodeId) -> String {
        let mut buf = Vec::with_capacity(96);
        self.path_into(node, &mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Distance from the root, saturating at 255.
    ///
    /// Read from the column instead of walking the parent chain: ranking needs
    /// this for every candidate, and a walk is ~10 dependent loads each.
    #[inline]
    pub fn depth_of(&self, node: NodeId) -> u32 {
        self.table.depth[node as usize] as u32
    }

    // ---------------------------------------------------- subtree ranges ---

    /// Exclusive end of `node`'s subtree in DFS order.
    ///
    /// For a directory this covers every descendant; for a file it is `node + 1`
    /// (itself). O(log dirs), and no allocation.
    #[inline]
    pub fn subtree_end(&self, node: NodeId) -> NodeId {
        match self.dir_end.binary_search_by_key(&node, |&(d, _)| d) {
            Ok(i) => self.dir_end[i].1,
            Err(_) => node + 1,
        }
    }

    /// The node and all of its descendants, contiguous in DFS order.
    #[inline]
    pub fn subtree(&self, node: NodeId) -> std::ops::Range<NodeId> {
        node..self.subtree_end(node).min(self.table.len() as NodeId)
    }

    /// Is `node` inside `dir`'s subtree (inclusive)?
    #[inline]
    pub fn is_under(&self, node: NodeId, dir: NodeId) -> bool {
        node >= dir && node < self.subtree_end(dir)
    }

    /// Extension without the dot, as stored (original casing).
    pub fn ext_of(&self, node: NodeId) -> &[u8] {
        ext_of_name(self.names.get(self.table.name[node as usize]))
    }

    pub fn stats(&self) -> Stats {
        let mut dirs = 0;
        for n in 0..self.table.len() {
            if self.table.is_dir_node(n as NodeId) {
                dirs += 1;
            }
        }
        Stats {
            nodes: self.table.len(),
            files: self.table.len() - dirs,
            dirs,
            names: self.names.len(),
            name_arena_bytes: self.names.arena_bytes(),
            name_pool_bytes: self.names.heap_bytes(),
            table_bytes: self.table.heap_bytes(),
            column_bytes: self.table.column_bytes(),
            frn_map_bytes: self.table.frn_map_bytes(),
            index_bytes: self.index.heap_bytes(),
            trigrams: self.index.trigram_count(),
            postings: self.index.postings_len(),
            bigrams: self.index.bigram_count(),
            bigram_postings: self.index.bigram_postings_len(),
            subtree_bytes: self.dir_end.capacity() * 8,
        }
    }

    pub fn into_arc(self) -> Arc<Snapshot> {
        Arc::new(self)
    }

    // ------------------------------------------------------- path lookup ---

    /// The scan root's display name (its full absolute path).
    pub fn root_path(&self) -> Option<&[u8]> {
        self.roots
            .first()
            .map(|&r| self.names.get(self.table.name[r as usize]))
    }

    /// Drop roots that are not this volume's root, returning how many.
    ///
    /// A whole-volume index has exactly one root. Every other node the layout
    /// treats as a root is a node whose parent is not in the table — the path
    /// it was inserted under is not covered by this index. Keeping them costs
    /// more than space: they are findable by name and answer with a bare file
    /// name as their path, which is a result nobody can open.
    ///
    /// Called on load so that an index written by an older version heals
    /// without a rescan. It never drops the last root: if this comparison is
    /// wrong about some snapshot, the right failure is "nothing happened", not
    /// "the index is empty".
    pub fn drop_orphan_roots(&mut self) -> usize {
        if self.roots.len() <= 1 {
            return 0;
        }
        let sep = self.sep;
        let mut keep: Vec<NodeId> = Vec::with_capacity(self.roots.len());
        let mut dropped: Vec<NodeId> = Vec::new();
        for &n in &self.roots {
            // A node with no path is a node with no parent, and a path always
            // contains the separator: `/`, `/Users/...`, `C:\...`. Testing
            // that is safer than comparing against `roots[0]` — if the first
            // root were itself an orphan, the comparison would keep the orphan
            // and drop the real tree.
            if self.path_of(n).as_bytes().contains(&sep) {
                keep.push(n);
            } else {
                dropped.push(n);
            }
        }
        if keep.is_empty() || dropped.is_empty() {
            return 0;
        }
        for &n in &dropped {
            self.table.mark_deleted(n);
            self.table.flags[n as usize] &= !FLAG_ROOT;
            self.tombs += 1;
        }
        self.roots = keep;
        dropped.len()
    }

    /// Does this snapshot describe `root`?
    pub fn describes(&self, root: &[u8]) -> bool {
        self.root_path().map(|r| r == root).unwrap_or(false)
    }

    /// Find the child of `parent` named exactly `name`.
    ///
    /// This is the primitive that makes deletions cheap without a path index:
    /// a delete event hands us `(parent dir, file name)`, and one name lookup
    /// plus a parent comparison resolves it. No `HashMap<PathBuf, FileId>`
    /// exists, which at 10M files would have cost a gigabyte on its own.
    pub fn find_child(&self, parent: NodeId, name: &[u8]) -> Option<NodeId> {
        if let Some(nid) = self.names.lookup(name) {
            for &n in self.index.nodes_with_name(nid) {
                let i = n as usize;
                if self.table.parent[i] == parent && !self.table.is_deleted(n) {
                    return Some(n);
                }
            }
        }
        // Names interned or nodes inserted after the index was built have no
        // postings yet. The delta is small by construction.
        for &n in &self.delta {
            let i = n as usize;
            if self.table.parent[i] == parent
                && !self.table.is_deleted(n)
                && self.names.get(self.table.name[i]) == name
            {
                return Some(n);
            }
        }
        None
    }

    /// Resolve an absolute path to a node by walking components from the root.
    ///
    /// Used by the change pipeline (a delete event only carries a path, and the
    /// file is already gone, so `stat` cannot produce its inode). Cost is
    /// `depth` name lookups — microseconds, on the event path only.
    pub fn resolve_path(&self, path: &[u8]) -> Option<NodeId> {
        let (root, root_name) = self
            .roots
            .iter()
            .copied()
            .filter_map(|r| {
                let n = self.names.get(self.table.name[r as usize]);
                is_under(path, n, self.sep).then_some((r, n))
            })
            .max_by_key(|(_, n)| n.len())?;

        let mut cur = root;
        for comp in path[root_name.len()..].split(|&c| c == self.sep) {
            if comp.is_empty() {
                continue;
            }
            cur = self.find_child(cur, comp)?;
        }
        Some(cur)
    }

    // ------------------------------------------------------- maintenance ---

    /// Rebuild the name index from the current table and drop the delta.
    ///
    /// This is the expensive step (O(n log n)); the live index calls it only
    /// once the delta has grown past a fraction of the corpus, so its cost is
    /// amortised over thousands of changes.
    ///
    /// It also **renumbers** the table into DFS order. That is not cosmetic:
    /// incremental inserts land at the end of the table, outside every
    /// directory's subtree range, and dropping the delta (below) removes the
    /// safety net that made that harmless. Renumbering restores the invariant
    /// "a subtree is a contiguous range" exactly once per rebuild.
    pub fn rebuild_index(&mut self) {
        self.reorder_dfs();
        for flags in &mut self.table.flags {
            *flags &= !FLAG_UNINDEXED;
        }
        self.index = NameIndex::build(&self.names, &self.table);
        self.delta.clear();
    }

    /// Renumber nodes in pre-order DFS and recompute the subtree ranges.
    pub fn reorder_dfs(&mut self) {
        let layout = crate::table::dfs_layout(&self.table, &self.roots);
        self.dir_end = crate::table::apply_layout(&mut self.table, &layout);
        self.roots = layout.roots;
    }

    /// Drop tombstones and unreachable nodes, then rebuild the index.
    ///
    /// Renumbers nodes, so every `NodeId` held by the caller is invalidated —
    /// only the live index itself may call this, between batches.
    pub fn compact(&mut self) {
        let (table, _remap) = crate::table::compact(&mut self.table, &self.roots);
        self.table = table;
        self.tombs = 0;
        // `compact` preserves parent links but leaves the rows in table order;
        // the DFS renumber in `rebuild_index` recomputes roots and ranges.
        self.roots = (0..self.table.len() as NodeId)
            .filter(|&n| self.table.parent[n as usize] == NODE_NONE)
            .collect();
        self.rebuild_index();
    }
}

/// `path` is `root` itself or lies underneath it.
fn is_under(path: &[u8], root: &[u8], sep: u8) -> bool {
    if !path.starts_with(root) {
        return false;
    }
    // A root of "/" or "C:\" already ends at a boundary.
    if root.last() == Some(&sep) {
        return true;
    }
    path.len() == root.len() || path.get(root.len()) == Some(&sep)
}

/// Mutable index under construction.
pub struct IndexBuilder {
    pub table: FileTable,
    pub names: NamePool,
    /// Parent FRN per node. Kept out of `FileTable` because it is only needed
    /// during construction / incremental apply, never during search.
    parent_frn: Vec<u64>,
    pub volume_id: u32,
    pub sep: u8,
    pub generation: u64,
}

impl IndexBuilder {
    pub fn new(capacity: usize, volume_id: u32, sep: u8) -> Self {
        Self {
            table: FileTable::with_capacity(capacity),
            names: NamePool::with_capacity(capacity / 4 + 16),
            parent_frn: Vec::with_capacity(capacity),
            volume_id,
            sep,
            generation: 0,
        }
    }

    /// Resume from an existing snapshot (incremental update path).
    pub fn from_snapshot(snap: &Snapshot) -> Self {
        let n = snap.table.len();
        let mut parent_frn = Vec::with_capacity(n);
        for node in 0..n {
            let p = snap.table.parent[node];
            parent_frn.push(if p == NODE_NONE {
                snap.table.frn[node]
            } else {
                snap.table.frn[p as usize]
            });
        }
        Self {
            table: snap.table.clone(),
            names: snap.names.clone(),
            parent_frn,
            volume_id: snap.volume_id,
            sep: snap.sep,
            generation: snap.generation + 1,
        }
    }

    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Insert or update one file.
    ///
    /// Update path is what makes rename/move cheap: the FRN is the identity, so
    /// a rename only rewrites `name` (and `parent` on a move) on the existing
    /// node. No delete, no reinsert, no subtree walk.
    pub fn upsert(
        &mut self,
        frn: u64,
        parent_frn: u64,
        name: &str,
        size: u64,
        mtime: i64,
        ctime: i64,
        attrs: u32,
    ) -> NodeId {
        let nid = self.names.intern(name.as_bytes());
        if let Some(node) = self.table.node_for_frn(frn) {
            let i = node as usize;
            self.table.name[i] = nid;
            self.table.size.set(i, size);
            self.table.set_mtime(node, mtime);
            self.table.set_ctime(node, ctime);
            self.table.set_attrs(node, attrs);
            self.table.flags[i] &= !FLAG_DELETED;
            self.parent_frn[i] = parent_frn;
            return node;
        }
        let node = self
            .table
            .push(frn, NODE_NONE, nid, size, mtime, ctime, attrs, 0);
        self.parent_frn.push(parent_frn);
        node
    }

    pub fn remove(&mut self, frn: u64) {
        if let Some(node) = self.table.node_for_frn(frn) {
            self.table.mark_deleted(node);
        }
    }

    /// Rename in place; `new_parent_frn == parent_frn` keeps the location.
    pub fn rename(&mut self, frn: u64, new_parent_frn: u64, new_name: &str) -> bool {
        match self.table.node_for_frn(frn) {
            Some(node) => {
                let i = node as usize;
                self.table.name[i] = self.names.intern(new_name.as_bytes());
                self.parent_frn[i] = new_parent_frn;
                true
            }
            None => false,
        }
    }

    /// Link parents and build all derived indexes. This is the only O(n log n)
    /// step; everything before it is linear.
    pub fn finish(mut self) -> Snapshot {
        let mut roots = Vec::new();
        link_parents(&mut self.table, &self.parent_frn, &mut roots);

        // A deleted directory invalidates every descendant. Purging is a single
        // O(n) pass per batch (not per record), which is why incremental updates
        // are applied in batches rather than one USN record at a time.
        if self.table.flags.iter().any(|f| f & FLAG_DELETED != 0) {
            let (compacted, _remap) = crate::table::compact(&mut self.table, &roots);
            self.table = compacted;
            roots = (0..self.table.len() as NodeId)
                .filter(|&n| self.table.parent[n as usize] == NODE_NONE)
                .collect();
        }
        // Drop the parent_frn scratch column and all growth overshoot before
        // the snapshot becomes immutable.
        self.parent_frn = Vec::new();
        // Pre-order DFS: makes every directory's subtree a contiguous id range,
        // which is what turns `path:` from a full scan into a slice.
        let layout = crate::table::dfs_layout(&self.table, &roots);
        let dir_end = crate::table::apply_layout(&mut self.table, &layout);
        self.table.shrink();
        self.names.shrink();
        for flags in &mut self.table.flags {
            *flags &= !FLAG_UNINDEXED;
        }
        let index = NameIndex::build(&self.names, &self.table);
        Snapshot {
            volume_id: self.volume_id,
            generation: self.generation,
            built_at: now_unix(),
            sep: self.sep,
            table: self.table,
            names: self.names,
            index,
            roots: layout.roots,
            delta: Vec::new(),
            tombs: 0,
            dir_end,
        }
    }
}
