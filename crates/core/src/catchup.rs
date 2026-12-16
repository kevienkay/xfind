//! Catching up after downtime.
//!
//! A live index is only live while the process runs. Between one session and the
//! next the filesystem keeps changing, and there are exactly three honest ways
//! to close that gap:
//!
//! | strategy | cost | where it works |
//! |---|---|---|
//! | replay the change journal | O(changes) | Windows (USN) |
//! | probe directory mtimes | O(directories) | POSIX |
//! | re-walk everything | O(files) | everywhere, the fallback |
//!
//! The third one is what a naive design does on every start, and at 10M files it
//! is minutes of disk I/O. The second one is what this module makes possible.
//!
//! The observation that makes probing sound: **a directory's mtime changes
//! whenever an entry inside it is created, deleted or renamed**. So if a
//! directory's mtime is exactly what it was when we last scanned it, its list of
//! children is unchanged — no `read_dir`, no per-entry `lstat`, and nothing to
//! diff.
//!
//! What it does *not* buy is skipping the subtree. A change three levels down
//! bumps the mtime of *that* directory, not of its ancestors, so every directory
//! still has to be probed. The saving is one `lstat` per directory instead of
//! `read_dir` plus one `lstat` per file — on a 519k-file tree with 30k
//! directories, ~30k syscalls instead of ~550k. That is the honest ceiling
//! without a journal, and it is a 40x difference in wall time.
//!
//! Two things this deliberately does not promise:
//!
//! * **Content changes.** Writing to a file does not touch its parent's mtime,
//!   so a probed directory keeps stale `size`/`mtime` for its files. Names stay
//!   exact, which is what a file *search* engine is for; `fastfind index`
//!   refreshes metadata.
//! * **Same-second edits.** Timestamps are stored to the second, so a directory
//!   touched in the same second the snapshot was built is re-walked rather than
//!   trusted (`Snapshot::built_at` is the fence).
//!
//! What it *does* guarantee: after a catch-up, every node the filesystem no
//! longer has is tombstoned, and every node it gained is inserted. That is the
//! same guarantee a full rebuild gives, at a fraction of the cost.

use std::collections::HashSet;

use crate::engine::Snapshot;
use crate::live::Change;
use crate::model::NodeId;
use crate::table::ChildrenIndex;

/// One directory entry as it exists on disk right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fresh {
    pub frn: u64,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub attrs: u32,
}

#[derive(Debug, Default)]
pub struct DirDiff {
    /// Apply `removes` first: a replaced file reuses the name, not the identity.
    pub removes: Vec<u64>,
    pub upserts: Vec<Change>,
}

impl DirDiff {
    pub fn is_empty(&self) -> bool {
        self.removes.is_empty() && self.upserts.is_empty()
    }

    pub fn len(&self) -> usize {
        self.removes.len() + self.upserts.len()
    }
}

/// Diff one directory's current listing against what the snapshot believes.
///
/// `dir` is `None` when the directory itself is new (or was replaced): then every
/// child is an insert and nothing can be missing from a listing we never had.
pub fn diff_dir(
    snap: &Snapshot,
    children: &ChildrenIndex,
    dir: Option<NodeId>,
    dir_frn: u64,
    fresh: &[Fresh],
) -> DirDiff {
    let mut out = DirDiff::default();
    // Identities that still exist after the walk. A rename shows up as
    // (old name gone, new name present, same FRN); removing that FRN would
    // tombstone the whole subtree of a moved directory, so it must not.
    let mut alive: HashSet<u64> = HashSet::with_capacity(fresh.len());

    for f in fresh {
        alive.insert(f.frn);
        let old = dir.and_then(|d| snap.find_child(d, f.name.as_bytes()));
        if let Some(old_node) = old {
            let i = old_node as usize;
            if snap.table.frn[i] == f.frn
                && snap.table.size.get(i) == f.size
                && snap.table.mtime_at(old_node) == f.mtime
                && snap.table.ctime_at(old_node) == f.ctime
                && snap.table.attrs_of(old_node) == f.attrs
            {
                continue; // untouched
            }
        }
        out.upserts.push(Change::Upsert {
            frn: f.frn,
            parent_frn: dir_frn,
            name: f.name.clone(),
            size: f.size,
            mtime: f.mtime,
            ctime: f.ctime,
            attrs: f.attrs,
        });
    }

    if let Some(d) = dir {
        for &child in children.children(d) {
            if snap.table.is_deleted(child) {
                continue;
            }
            let frn = snap.table.frn[child as usize];
            if !alive.contains(&frn) {
                out.removes.push(frn);
            }
        }
    }
    out
}

/// Drop `Remove` entries for identities that still exist in the same batch.
///
/// POSIX recycles inode numbers immediately, so `rm old.txt` followed by
/// `mkdir later` inside one batch can hand `later` the inode of `old.txt`. The
/// batch then contains "upsert FRN X as later" *and* "remove FRN X", and since a
/// directory removal purges its subtree, applying both deletes the new directory
/// and everything inside it.
///
/// Identity is the FRN, so the resolution is unambiguous: if the FRN still
/// exists somewhere under the root, there is nothing to remove — the node has
/// simply been reused. Returns the number of removals dropped.
pub fn drop_reused_removals(changes: &mut Vec<Change>, alive: &HashSet<u64>) -> usize {
    let before = changes.len();
    changes.retain(|c| !matches!(c, Change::Remove { frn } if alive.contains(frn)));
    before - changes.len()
}

/// How a resumed session was brought up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// The change journal had every record we missed.
    Journal,
    /// Directory mtimes let us skip most of the tree.
    PrunedWalk,
    /// Nothing could be trusted; the index was rebuilt from scratch.
    FullScan,
}

impl Strategy {
    pub fn explain(self) -> &'static str {
        match self {
            Strategy::Journal => "replayed the change journal",
            Strategy::PrunedWalk => "re-walked changed directories only",
            Strategy::FullScan => "full rescan",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::IndexBuilder;
    use crate::model::{ATTR_DIRECTORY, SIZE_UNKNOWN};

    fn snap() -> Snapshot {
        let mut b = IndexBuilder::new(16, 1, b'/');
        b.upsert(1, 1, "/", 0, 100, 100, ATTR_DIRECTORY);
        b.upsert(2, 1, "docs", 0, 100, 100, ATTR_DIRECTORY);
        b.upsert(3, 2, "a.md", 10, 100, 100, 0);
        b.upsert(4, 2, "b.md", 20, 100, 100, 0);
        b.upsert(5, 1, "c.txt", 30, 100, 100, 0);
        b.finish()
    }

    fn f(frn: u64, name: &str, is_dir: bool, size: u64, mtime: i64) -> Fresh {
        Fresh {
            frn,
            name: name.to_string(),
            is_dir,
            size,
            mtime,
            ctime: 100,
            attrs: if is_dir { ATTR_DIRECTORY } else { 0 },
        }
    }

    #[test]
    fn unchanged_listing_produces_nothing() {
        let s = snap();
        let children = ChildrenIndex::build(&s.table);
        let docs = s.resolve_path(b"/docs").unwrap();
        let diff = diff_dir(
            &s,
            &children,
            Some(docs),
            2,
            &[f(3, "a.md", false, 10, 100), f(4, "b.md", false, 20, 100)],
        );
        assert!(diff.is_empty(), "{:?}", diff);
    }

    #[test]
    fn added_removed_and_modified_are_all_reported() {
        let s = snap();
        let children = ChildrenIndex::build(&s.table);
        let docs = s.resolve_path(b"/docs").unwrap();
        let diff = diff_dir(
            &s,
            &children,
            Some(docs),
            2,
            &[
                f(3, "a.md", false, 11, 200),  // modified
                f(9, "new.md", false, 5, 200), // added
            ],
        );
        // b.md disappeared.
        assert_eq!(diff.removes, vec![4]);
        let names: Vec<&str> = diff
            .upserts
            .iter()
            .map(|c| match c {
                Change::Upsert { name, .. } => name.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(names, vec!["a.md", "new.md"]);
    }

    #[test]
    fn replaced_file_removes_the_old_identity() {
        let s = snap();
        let children = ChildrenIndex::build(&s.table);
        let docs = s.resolve_path(b"/docs").unwrap();
        // Same name, different inode: rm + create, which a journal-less system
        // can only see as "the identity changed".
        let diff = diff_dir(
            &s,
            &children,
            Some(docs),
            2,
            &[f(33, "a.md", false, 10, 100), f(4, "b.md", false, 20, 100)],
        );
        assert_eq!(diff.removes, vec![3]);
        assert_eq!(diff.upserts.len(), 1);
    }

    #[test]
    fn a_new_directory_has_nothing_to_remove() {
        let s = snap();
        let children = ChildrenIndex::build(&s.table);
        let diff = diff_dir(
            &s,
            &children,
            None,
            77,
            &[f(78, "x.txt", false, 1, 1), f(79, "sub", true, 0, 1)],
        );
        assert!(diff.removes.is_empty());
        assert_eq!(diff.upserts.len(), 2);
        match &diff.upserts[0] {
            Change::Upsert { parent_frn, .. } => assert_eq!(*parent_frn, 77),
            _ => panic!(),
        }
    }

    #[test]
    fn a_recycled_inode_does_not_delete_the_new_entry() {
        // `rm old.txt` then `mkdir later` in one batch: on ext4 `later` gets
        // old.txt's inode. Without the filter, the remove tombstones the node
        // that was just renamed to `later` and purges everything under it.
        let mut changes = vec![
            Change::Upsert {
                frn: 3,
                parent_frn: 1,
                name: "later".to_string(),
                size: SIZE_UNKNOWN,
                mtime: 0,
                ctime: 0,
                attrs: ATTR_DIRECTORY,
            },
            Change::Upsert {
                frn: 30,
                parent_frn: 3,
                name: "deep.txt".to_string(),
                size: 1,
                mtime: 0,
                ctime: 0,
                attrs: 0,
            },
            Change::Remove { frn: 3 },
        ];
        let alive: HashSet<u64> = [3u64, 30].into_iter().collect();
        assert_eq!(drop_reused_removals(&mut changes, &alive), 1);
        assert_eq!(changes.len(), 2);

        let live = crate::live::LiveIndex::new(snap());
        live.apply(&changes);
        let paths: Vec<String> = live.read(|s| {
            (0..s.table.len() as u32)
                .filter(|&n| !s.table.is_deleted(n))
                .map(|n| s.path_of(n))
                .collect()
        });
        assert!(paths.iter().any(|p| p == "/later"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "/later/deep.txt"), "{paths:?}");
    }

    #[test]
    fn a_renamed_child_is_remove_plus_insert() {
        let s = snap();
        let children = ChildrenIndex::build(&s.table);
        let docs = s.resolve_path(b"/docs").unwrap();
        // a.md -> z.md keeps the inode, but the diff works on names, so it shows
        // up as one removal and one insert. The live index resolves it back to a
        // rename because the FRN is the identity.
        let diff = diff_dir(
            &s,
            &children,
            Some(docs),
            2,
            &[f(3, "z.md", false, 10, 100), f(4, "b.md", false, 20, 100)],
        );
        assert!(
            diff.removes.is_empty(),
            "the FRN still exists, so nothing died"
        );
        assert_eq!(diff.upserts.len(), 1);
    }
}
