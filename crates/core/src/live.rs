//! Incremental updates — turning a frozen snapshot into a live index.
//!
//! The design problem: rebuilding the whole name index on every filesystem event
//! is O(n log n) per event, which at 10M files is a second. Not rebuilding it
//! means the index is stale and would *miss* newly created files.
//!
//! The resolution is to be explicit about what the index is for. It is not the
//! source of truth — it is a **candidate generator**. Every candidate it returns
//! is re-evaluated against the full expression and the current table, so a stale
//! posting (a node that was renamed or deleted) is simply filtered out. The only
//! thing that can produce a *wrong answer* is a **missing** posting.
//!
//! So an incremental batch only has to record which nodes the index could not
//! know about: nodes inserted after the last build, and nodes whose name changed.
//! That is [`Snapshot::delta`]. Queries evaluate the index's candidates plus the
//! delta. Once the delta grows past a fraction of the corpus, the index is
//! rebuilt once and the delta is dropped.
//!
//! Cost per change is O(1) plus one name intern, and cost per batch is
//! O(changes) — independent of how many files the volume holds.
//!
//! ```text
//! batch of changes ──▶ mutate table in place ──▶ record delta ──▶ publish
//!                                                                     │
//!                                          search = index ∪ delta ◀────┘
//! ```

use std::sync::RwLock;

use crate::engine::Snapshot;
use crate::eval::{self, Hit, SearchStats};
use crate::model::*;
use crate::query::Query;
use crate::table::ChildrenIndex;

/// One filesystem change, already resolved to an identity.
///
/// A rename is expressed as an upsert of the same FRN with a new parent/name,
/// which is exactly how the table stores it: the node keeps its id, `name` and
/// `parent` are rewritten. No subtree walk, no delete-and-insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Upsert {
        frn: u64,
        parent_frn: u64,
        name: String,
        size: u64,
        mtime: i64,
        ctime: i64,
        attrs: u32,
    },
    Remove {
        frn: u64,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyStats {
    pub inserted: usize,
    pub updated: usize,
    pub removed: usize,
    /// Descendants tombstoned because an ancestor directory was removed.
    pub purged: usize,
    /// Size of the delta after the batch.
    pub delta: usize,
    /// The name index was rebuilt during this batch.
    pub rebuilt: bool,
    /// Tombstones were collected (implies `rebuilt`).
    pub compacted: bool,
    /// Nodes whose parent was still missing at the end of the batch.
    pub orphaned: usize,
}

impl ApplyStats {
    pub fn changed(&self) -> usize {
        self.inserted + self.updated + self.removed
    }
}

/// Mutable view over a snapshot, applied as one atomic batch.
///
/// The batch boundary matters: a directory delete invalidates its whole subtree,
/// and doing that per record would rebuild the child index per record. Batching
/// makes it one O(n) pass — or zero passes when no directory was deleted, which
/// is the common case.
pub struct Mutator<'a> {
    snap: &'a mut Snapshot,
    /// Directories to tombstone descendants of, resolved in `finish`.
    purge: Vec<NodeId>,
    /// `(node, parent_frn)` for children seen before their parent. Enumeration
    /// order is arbitrary on NTFS, and a burst of `mkdir -p` can deliver a child
    /// before its directory.
    pending: Vec<(NodeId, u64)>,
    stats: ApplyStats,
}

impl<'a> Mutator<'a> {
    pub fn new(snap: &'a mut Snapshot) -> Self {
        Self {
            snap,
            purge: Vec::new(),
            pending: Vec::new(),
            stats: ApplyStats::default(),
        }
    }

    /// Insert or update one node. Returns the node id.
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
        let nid = self.snap.names.intern(name.as_bytes());
        // `parent_frn == frn` is how every backend marks a root.
        let parent = if parent_frn == frn {
            NODE_NONE
        } else {
            self.snap.table.frn_map.get(parent_frn).unwrap_or(NODE_NONE)
        };

        if let Some(node) = self.snap.table.frn_map.get(frn) {
            let i = node as usize;
            let was_deleted = self.snap.table.flags[i] & FLAG_DELETED != 0;
            let renamed = self.snap.table.name[i] != nid;
            if was_deleted {
                self.snap.table.flags[i] &= !FLAG_DELETED;
                self.snap.tombs = self.snap.tombs.saturating_sub(1);
            }
            self.snap.table.name[i] = nid;
            self.snap.table.size[i] = size;
            self.snap.table.mtime[i] = mtime;
            self.snap.table.ctime[i] = ctime;
            self.snap.table.attrs[i] = attrs;
            if parent != NODE_NONE {
                if self.snap.table.flags[i] & FLAG_ROOT != 0 {
                    self.snap.table.flags[i] &= !FLAG_ROOT;
                    self.snap.roots.retain(|&r| r != node);
                }
                self.snap.table.parent[i] = parent;
            }
            // Only a name change can leave the index unable to find this node.
            if renamed || was_deleted {
                self.snap.delta.push(node);
            }
            self.stats.updated += 1;
            return node;
        }

        let flags = if parent == NODE_NONE { FLAG_ROOT } else { 0 };
        let node = self
            .snap
            .table
            .push(frn, parent, nid, size, mtime, ctime, attrs, flags);
        if parent == NODE_NONE {
            self.snap.roots.push(node);
            if parent_frn != frn {
                self.pending.push((node, parent_frn));
            }
        }
        self.snap.delta.push(node);
        self.stats.inserted += 1;
        node
    }

    /// Tombstone one node. Descendants of a directory are handled in `finish`.
    pub fn remove(&mut self, frn: u64) {
        let Some(node) = self.snap.table.frn_map.get(frn) else {
            return;
        };
        if self.snap.table.is_deleted(node) {
            return;
        }
        if self.snap.table.is_dir_node(node) {
            self.purge.push(node);
        }
        if self.snap.table.flags[node as usize] & FLAG_ROOT != 0 {
            self.snap.roots.retain(|&r| r != node);
        }
        self.snap.table.mark_deleted(node);
        self.snap.tombs += 1;
        self.stats.removed += 1;
    }

    /// Rewrite name and/or location, keeping the node id. Returns `false` when
    /// the FRN is unknown (the caller should fall back to `upsert`).
    pub fn rename(&mut self, frn: u64, new_parent_frn: u64, new_name: &str) -> bool {
        let Some(node) = self.snap.table.frn_map.get(frn) else {
            return false;
        };
        let nid = self.snap.names.intern(new_name.as_bytes());
        let i = node as usize;
        self.snap.table.name[i] = nid;
        if new_parent_frn != frn {
            if let Some(p) = self.snap.table.frn_map.get(new_parent_frn) {
                self.snap.table.parent[i] = p;
                if self.snap.table.flags[i] & FLAG_ROOT != 0 {
                    self.snap.table.flags[i] &= !FLAG_ROOT;
                    self.snap.roots.retain(|&r| r != node);
                }
            }
        }
        self.snap.delta.push(node);
        self.stats.updated += 1;
        true
    }

    /// Update metadata only. Deliberately does *not* touch the delta: the name
    /// did not change, so the index still finds this node, and search reads
    /// size/time straight from the table.
    pub fn touch(&mut self, frn: u64, size: u64, mtime: i64, attrs: Option<u32>) -> bool {
        let Some(node) = self.snap.table.frn_map.get(frn) else {
            return false;
        };
        let i = node as usize;
        self.snap.table.size[i] = size;
        self.snap.table.mtime[i] = mtime;
        if let Some(a) = attrs {
            self.snap.table.attrs[i] = a;
        }
        self.stats.updated += 1;
        true
    }

    /// Close the batch: link late parents, purge deleted subtrees, and decide
    /// whether the index needs rebuilding.
    pub fn finish(mut self) -> ApplyStats {
        if !self.pending.is_empty() {
            let mut still = Vec::new();
            for (node, pfrn) in std::mem::take(&mut self.pending) {
                match self.snap.table.frn_map.get(pfrn) {
                    Some(p) if p != node => {
                        let i = node as usize;
                        self.snap.table.parent[i] = p;
                        if self.snap.table.flags[i] & FLAG_ROOT != 0 {
                            self.snap.table.flags[i] &= !FLAG_ROOT;
                            self.snap.roots.retain(|&r| r != node);
                        }
                    }
                    _ => still.push((node, pfrn)),
                }
            }
            self.stats.orphaned = still.len();
            self.pending = still;
        }

        if !self.purge.is_empty() {
            // One O(n) pass for the whole batch, and only when a directory died.
            let children = ChildrenIndex::build(&self.snap.table);
            let mut stack = std::mem::take(&mut self.purge);
            while let Some(node) = stack.pop() {
                for &c in children.children(node) {
                    if !self.snap.table.is_deleted(c) {
                        self.snap.table.mark_deleted(c);
                        self.snap.tombs += 1;
                        self.stats.purged += 1;
                        stack.push(c);
                    }
                }
            }
        }

        self.snap.delta.sort_unstable();
        self.snap.delta.dedup();

        let n = self.snap.table.len();
        // Collect tombstones once a quarter of the table is dead, or rebuild the
        // index once the delta is large enough that scanning it costs more than
        // rebuilding. Both thresholds are amortised: one rebuild per N changes.
        if self.snap.tombs * 4 > n {
            self.snap.compact();
            self.stats.compacted = true;
            self.stats.rebuilt = true;
        } else if self.snap.delta.len() > (n / 16).max(4096) {
            self.snap.rebuild_index();
            self.stats.rebuilt = true;
        }
        self.stats.delta = self.snap.delta.len();
        self.stats
    }
}

/// A snapshot behind a lock, mutated in batches and queried concurrently.
///
/// Search takes a read lock for the duration of the query; a batch takes the
/// write lock. A batch is O(changes), so the window a search can be blocked for
/// is microseconds — not the O(n) rebuild the naive design would impose. This is
/// honest about the tradeoff: `Arc<Snapshot>` double-buffering would remove the
/// lock, but copying a 450 MB table per batch at 10M files is far worse than
/// waiting 20 µs.
pub struct LiveIndex {
    snap: RwLock<Snapshot>,
}

impl LiveIndex {
    pub fn new(snap: Snapshot) -> Self {
        Self {
            snap: RwLock::new(snap),
        }
    }

    pub fn search(&self, q: &Query, limit: usize) -> (Vec<Hit>, SearchStats) {
        let g = self.snap.read().unwrap_or_else(|e| e.into_inner());
        eval::search(&g, q, limit)
    }

    /// Apply one batch. Returns what happened, including whether the index was
    /// rebuilt (so the caller can log a slow batch honestly).
    pub fn apply(&self, changes: &[Change]) -> ApplyStats {
        let mut g = self.snap.write().unwrap_or_else(|e| e.into_inner());
        let mut m = Mutator::new(&mut g);
        for c in changes {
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
                    m.upsert(*frn, *parent_frn, name, *size, *mtime, *ctime, *attrs);
                }
                Change::Remove { frn } => m.remove(*frn),
            }
        }
        m.finish()
    }

    pub fn read<R>(&self, f: impl FnOnce(&Snapshot) -> R) -> R {
        let g = self.snap.read().unwrap_or_else(|e| e.into_inner());
        f(&g)
    }

    pub fn write<R>(&self, f: impl FnOnce(&mut Snapshot) -> R) -> R {
        let mut g = self.snap.write().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    pub fn node_count(&self) -> usize {
        self.snap
            .read()
            .map(|g| g.table.len())
            .unwrap_or_else(|e| e.into_inner().table.len())
    }

    pub fn delta_len(&self) -> usize {
        self.snap
            .read()
            .map(|g| g.delta.len())
            .unwrap_or_else(|e| e.into_inner().delta.len())
    }

    pub fn generation(&self) -> u64 {
        self.snap
            .read()
            .map(|g| g.generation)
            .unwrap_or_else(|e| e.into_inner().generation)
    }

    /// Persist a consistent copy. Rebuilds the index first if the delta is
    /// non-empty, so the file on disk never carries derived state that does not
    /// match its own table.
    pub fn save(&self, path: &std::path::Path) -> Result<(), crate::Error> {
        {
            let mut g = self.snap.write().unwrap_or_else(|e| e.into_inner());
            if !g.delta.is_empty() || g.tombs > 0 {
                g.compact();
            }
        }
        let g = self.snap.read().unwrap_or_else(|e| e.into_inner());
        crate::snapshot::save(&g, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::IndexBuilder;
    use crate::model::ATTR_DIRECTORY;

    fn base() -> Snapshot {
        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(1, 1, "/", 0, 0, 0, ATTR_DIRECTORY);
        b.upsert(2, 1, "docs", 0, 0, 0, ATTR_DIRECTORY);
        b.upsert(3, 2, "notes.md", 10, 0, 0, 0);
        b.upsert(4, 1, "chrome.exe", 100, 0, 0, 0);
        b.finish()
    }

    fn names(live: &LiveIndex, q: &str) -> Vec<String> {
        let query = Query::parse(q, 1_700_000_000);
        let (hits, _) = live.search(&query, 50);
        hits.into_iter()
            .map(|h| live.read(|s| s.path_of(h.node)))
            .collect()
    }

    fn up(frn: u64, parent: u64, name: &str) -> Change {
        Change::Upsert {
            frn,
            parent_frn: parent,
            name: name.to_string(),
            size: 1,
            mtime: 0,
            ctime: 0,
            attrs: 0,
        }
    }

    #[test]
    fn insert_is_visible_without_rebuild() {
        let live = LiveIndex::new(base());
        let st = live.apply(&[up(5, 1, "firefox.exe")]);
        assert_eq!(st.inserted, 1);
        assert!(!st.rebuilt, "a single insert must not rebuild the index");
        assert_eq!(live.delta_len(), 1);
        assert_eq!(names(&live, "firefox").len(), 1);
        // The pre-existing index still works.
        assert_eq!(names(&live, "chrome").len(), 1);
    }

    #[test]
    fn rename_keeps_identity() {
        let live = LiveIndex::new(base());
        let before = live.read(|s| s.resolve_path(b"/docs/notes.md").unwrap());
        // Same FRN, new name: this is a rename, not a delete+insert.
        live.apply(&[up(3, 2, "journal.md")]);
        let after = live.read(|s| s.resolve_path(b"/docs/journal.md").unwrap());
        assert_eq!(before, after, "rename must reuse the node");
        assert!(names(&live, "notes").is_empty());
        assert_eq!(names(&live, "journal").len(), 1);
    }

    #[test]
    fn move_changes_parent() {
        let live = LiveIndex::new(base());
        live.apply(&[up(3, 1, "notes.md")]);
        assert_eq!(names(&live, "notes"), vec!["/notes.md".to_string()]);
        assert!(live.read(|s| s.resolve_path(b"/docs/notes.md").is_none()));
    }

    #[test]
    fn delete_removes_from_results() {
        let live = LiveIndex::new(base());
        live.apply(&[Change::Remove { frn: 4 }]);
        assert!(names(&live, "chrome").is_empty());
        assert_eq!(
            live.read(|s| s.table.len()),
            4,
            "tombstones stay until compact"
        );
    }

    #[test]
    fn deleting_a_directory_purges_the_subtree() {
        let live = LiveIndex::new(base());
        let st = live.apply(&[Change::Remove { frn: 2 }]);
        assert_eq!(st.purged, 1, "notes.md lived under docs");
        assert!(names(&live, "notes").is_empty());
        assert!(names(&live, "docs").is_empty());
    }

    #[test]
    fn child_before_parent_is_relinked() {
        let live = LiveIndex::new(base());
        // "newdir" arrives after its child, as happens on a burst mkdir.
        live.apply(&[up(7, 6, "deep.txt"), up(6, 1, "newdir")]);
        assert_eq!(names(&live, "deep"), vec!["/newdir/deep.txt".to_string()]);
    }

    #[test]
    fn delta_is_bounded_by_a_rebuild() {
        let live = LiveIndex::new(base());
        let mut changes = Vec::new();
        for i in 0..5000u64 {
            changes.push(up(100 + i, 1, &format!("bulk-{i}.txt")));
        }
        let st = live.apply(&changes);
        assert!(st.rebuilt, "5000 inserts on a 4-node index must rebuild");
        assert_eq!(live.delta_len(), 0);
        assert_eq!(names(&live, "bulk-4999").len(), 1);
    }

    #[test]
    fn tombstone_pressure_compacts() {
        let live = LiveIndex::new(base());
        for frn in [3u64, 4] {
            live.apply(&[Change::Remove { frn }]);
        }
        // 2 tombstones out of 4 nodes is over the 25% threshold.
        assert!(
            live.read(|s| s.tombs) == 0,
            "compaction must clear tombstones"
        );
        assert_eq!(live.read(|s| s.table.len()), 2);
        assert!(names(&live, "chrome").is_empty());
    }

    #[test]
    fn revive_after_delete() {
        let live = LiveIndex::new(base());
        live.apply(&[Change::Remove { frn: 4 }]);
        // A recycled FRN brings the same node back.
        live.apply(&[up(4, 1, "chrome.exe")]);
        assert_eq!(names(&live, "chrome"), vec!["/chrome.exe".to_string()]);
    }

    #[test]
    fn metadata_only_update_skips_the_delta() {
        let live = LiveIndex::new(base());
        let mut m = live.write(|s| {
            let mut m = Mutator::new(s);
            m.touch(4, 999, 12, None);
            m.finish()
        });
        assert_eq!(m.delta, 0);
        assert_eq!(live.read(|s| s.table.size[3]), 999);
    }
}
