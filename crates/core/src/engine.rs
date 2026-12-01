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
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub nodes: usize,
    pub files: usize,
    pub dirs: usize,
    pub names: usize,
    pub name_arena_bytes: usize,
    pub table_bytes: usize,
    pub index_bytes: usize,
    pub trigrams: usize,
    pub postings: usize,
}

impl Stats {
    pub fn total_bytes(&self) -> usize {
        self.name_arena_bytes + self.table_bytes + self.index_bytes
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

    pub fn depth_of(&self, node: NodeId) -> u32 {
        let mut depth = 0;
        let mut cur = node;
        loop {
            let p = self.table.parent[cur as usize];
            if p == NODE_NONE || p == cur {
                return depth;
            }
            depth += 1;
            cur = p;
        }
    }

    /// Extension without the dot, as stored (original casing).
    pub fn ext_of(&self, node: NodeId) -> &[u8] {
        let name = self.names.get(self.table.name[node as usize]);
        match name.iter().rposition(|&c| c == b'.') {
            Some(0) | None => b"",
            Some(i) => &name[i + 1..],
        }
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
            table_bytes: self.table.heap_bytes(),
            index_bytes: self.index.heap_bytes(),
            trigrams: self.index.trigram_count(),
            postings: self.index.postings_len(),
        }
    }

    pub fn into_arc(self) -> Arc<Snapshot> {
        Arc::new(self)
    }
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
        if let Some(node) = self.table.frn_map.get(frn) {
            let i = node as usize;
            self.table.name[i] = nid;
            self.table.size[i] = size;
            self.table.mtime[i] = mtime;
            self.table.ctime[i] = ctime;
            self.table.attrs[i] = attrs;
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
        if let Some(node) = self.table.frn_map.get(frn) {
            self.table.mark_deleted(node);
        }
    }

    /// Rename in place; `new_parent_frn == parent_frn` keeps the location.
    pub fn rename(&mut self, frn: u64, new_parent_frn: u64, new_name: &str) -> bool {
        match self.table.frn_map.get(frn) {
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
        self.table.shrink();
        self.names.shrink();
        let index = NameIndex::build(&self.names, &self.table);
        Snapshot {
            volume_id: self.volume_id,
            generation: self.generation,
            built_at: now_unix(),
            sep: self.sep,
            table: self.table,
            names: self.names,
            index,
            roots,
        }
    }
}
