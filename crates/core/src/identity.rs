//! File identity — the layer every other module is keyed on.
//!
//! A path is never an identity. `C:\Users\k\a.txt` becomes a different string
//! when the file is renamed, when the directory is moved, or when the user
//! profile is renamed; the file itself did not change. Conversely a path can be
//! *reused*: delete `a.txt`, create a new `a.txt`, and the string is identical
//! while the file is not.
//!
//! So the primary key is `(volume, platform_id)`:
//!
//! | platform | `platform_id`                            |
//! |----------|------------------------------------------|
//! | Windows  | NTFS file reference number (MFT record)  |
//! | macOS    | `st_ino`                                 |
//! | Linux    | `st_ino`                                 |
//!
//! `volume` is what keeps two filesystems from colliding: inode 42 exists on
//! every ext4 volume, and NTFS file reference numbers are only unique *within*
//! a volume. `st_dev` plays that role on POSIX; on Windows the volume serial
//! number does.
//!
//! # Why this is its own module
//!
//! The dense [`NodeId`] is an implementation detail of the native table — it is
//! renumbered by DFS layout, compaction and rebuild. The content index must
//! survive all three, so it stores [`FileIdentity::key`] and nothing else. The
//! mapping back to a `NodeId` is one hash lookup, done only for the handful of
//! rows that made it into the result page.
//!
//! # What this layer does *not* do
//!
//! It does not resolve identity across volumes, and it does not detect inode
//! reuse. Both are the platform backend's job: `crates/platform` reports the
//! `(frn, parent_frn)` pair it read, and `live.rs` decides whether a recycled
//! inode means "same file" or "different file that happens to share a number"
//! (see the `recycled inode` test in `live.rs`).

use crate::engine::Snapshot;
use crate::model::{NodeId, NODE_NONE};

/// Identifies one filesystem. On Windows: volume serial number. On POSIX:
/// `st_dev` truncated to 32 bits, which is what the kernel hands out.
pub type VolumeId = u32;

/// Platform-native file id, unique within one [`VolumeId`].
pub type PlatformId = u64;

/// A file's identity, independent of its name, path or position in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileIdentity {
    pub volume: VolumeId,
    pub platform: PlatformId,
}

impl FileIdentity {
    pub const fn new(volume: VolumeId, platform: PlatformId) -> Self {
        Self { volume, platform }
    }

    /// The key stored in the content index.
    ///
    /// One content index covers exactly one volume — it is opened with a
    /// `volume` and refuses documents from another — so the volume id does not
    /// need to be repeated in every document. Dropping it keeps the key a plain
    /// `u64`, which is what Tantivy's fast field wants anyway.
    pub const fn key(&self) -> PlatformId {
        self.platform
    }

    /// Re-attach a volume to a key read back from storage.
    pub const fn with_volume(self, volume: VolumeId) -> Self {
        Self {
            volume,
            platform: self.platform,
        }
    }
}

impl Snapshot {
    /// Identity of an indexed node.
    ///
    /// Returns `None` for [`NODE_NONE`] and for out-of-range ids; a node that
    /// exists always has a volume (the snapshot's) and an FRN.
    pub fn identity(&self, node: NodeId) -> Option<FileIdentity> {
        if node == NODE_NONE || node as usize >= self.table.len() {
            return None;
        }
        Some(FileIdentity::new(
            self.volume_id,
            self.table.frn[node as usize],
        ))
    }

    /// Reverse lookup: platform identity → dense node id.
    ///
    /// This is the only bridge between the content index (keyed by identity)
    /// and the native table (keyed by `NodeId`). It is a hash lookup, not a
    /// scan, so resolving a page of 20 full-text hits costs 20 lookups.
    ///
    /// A snapshot of a *different* volume answers `None` rather than silently
    /// matching a colliding inode number.
    pub fn node_by_identity(&self, id: FileIdentity) -> Option<NodeId> {
        if id.volume != self.volume_id {
            return None;
        }
        let node = self.table.node_for_frn(id.platform)?;
        // `frn_map` is derived from the table, but a tombstoned node can still
        // be present in it; never hand out a node the evaluator would reject.
        if self.table.is_deleted(node) {
            return None;
        }
        Some(node)
    }

    /// Identity of the volume root, if the index has one.
    pub fn volume_identity(&self) -> Option<FileIdentity> {
        self.roots.first().and_then(|&r| self.identity(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::IndexBuilder;
    use crate::live::{Change, LiveIndex};

    fn tree() -> Snapshot {
        let mut b = IndexBuilder::new(16, 7, b'/');
        b.upsert(1, 1, "/", 0, 0, 0, crate::model::ATTR_DIRECTORY);
        b.upsert(2, 1, "docs", 0, 0, 0, crate::model::ATTR_DIRECTORY);
        b.upsert(3, 2, "a.txt", 10, 0, 0, 0);
        b.finish()
    }

    /// `finish()` renumbers nodes into DFS order, so a test must never assume
    /// `NodeId == frn`. This is the point of the identity layer.
    fn node(snap: &Snapshot, frn: PlatformId) -> NodeId {
        snap.table.node_for_frn(frn).unwrap()
    }

    #[test]
    fn identity_round_trips_through_the_table() {
        let snap = tree();
        let n = node(&snap, 2);
        let id = snap.identity(n).unwrap();
        assert_eq!(id, FileIdentity::new(7, 2));
        assert_eq!(snap.node_by_identity(id), Some(n));
        assert_eq!(snap.volume_identity(), Some(FileIdentity::new(7, 1)));
    }

    #[test]
    fn another_volumes_inode_does_not_match() {
        let snap = tree();
        // Same inode number, different volume: this is a different file.
        assert_eq!(snap.node_by_identity(FileIdentity::new(8, 2)), None);
    }

    #[test]
    fn identity_survives_a_rename_and_a_rebuild() {
        let live = LiveIndex::new(tree());
        let before = live.read(|s| s.identity(node(s, 2))).unwrap();
        live.apply(&[Change::Upsert {
            frn: 2,
            parent_frn: 1,
            name: "manuals".into(),
            size: 0,
            mtime: 0,
            ctime: 0,
            attrs: crate::model::ATTR_DIRECTORY,
        }]);
        // Renaming does not change identity...
        assert_eq!(live.read(|s| s.identity(node(s, 2))), Some(before));
        // ...and neither does renumbering: after a rebuild the node id may move,
        // but the identity still resolves to the same path.
        live.write(|s| s.rebuild_index());
        assert_eq!(
            live.read(|s| s.node_by_identity(before).map(|n| s.path_of(n))),
            Some("/manuals".to_string())
        );
    }

    #[test]
    fn a_deleted_node_has_no_identity_lookup() {
        let live = LiveIndex::new(tree());
        let id = live.read(|s| s.identity(node(s, 3))).unwrap();
        live.apply(&[Change::Remove { frn: 3 }]);
        assert_eq!(live.read(|s| s.node_by_identity(id)), None);
    }
}
