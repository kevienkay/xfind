//! Generic directory walker — the macOS/Linux initial-scan strategy, and the
//! Windows fallback for non-NTFS volumes (FAT32, exFAT, network shares).
//!
//! An explicit stack instead of recursion: a pathological tree (or a symlink
//! loop we failed to filter) should not blow the thread stack.
//!
//! Identity comes from the filesystem, not from the path. On POSIX that is
//! `st_ino`, which is exactly analogous to an NTFS FRN: it survives renames and
//! moves, so the index can update in place instead of delete-and-insert.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::Entry;
use fastfind_core::model::{
    ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_REPARSE_POINT, SIZE_UNKNOWN, TIME_UNKNOWN,
};

#[cfg(unix)]
fn identity(md: &fs::Metadata, path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    // A hardlink is several directory entries for one inode, and the index keys
    // a node by identity: `IndexBuilder::upsert` matches by identity, so keying
    // by inode made the *second* link rename the first. One node, one path, and
    // the other names were unfindable — silently, because the index that
    // resulted was perfectly consistent (`verify` said "ok").
    //
    // Measured before this changed, on three links to one file:
    //
    // ```text
    // $ ls -li           31293993 link_a.txt  link_b.txt  original.txt
    //   files 3 · nodes 2
    //   search link_b   → 1 hit,  path .../link_b.txt
    //   search link_a   → 0 hits
    //   search original → 0 hits
    //   verify          → ok
    // ```
    //
    // So the question is not "does it matter" but "one node or three". The
    // answer is three, and `docs/HARDLINKS.md` is the argument: this is a file
    // *finder*, and the user who made a link wants to find the file by the name
    // they remember. Keying by path costs a rename of a multi-link file one
    // remove+insert, which is the same trade the FAT fallback already makes.
    //
    // Directories are excluded: `nlink > 1` is true for every directory (`.` and
    // `..`), so without that check every directory in the tree would be keyed by
    // path and every directory rename would be a delete plus an insert.
    if !md.is_dir() && md.nlink() > 1 {
        return (path_id(path), md.dev());
    }
    // inode is unique per (device, inode); we index one volume at a time, so the
    // inode alone is a valid key. Multi-volume support keys on (dev, ino).
    (md.ino(), md.dev())
}

/// The filesystem this metadata belongs to.
///
/// `0` everywhere except POSIX: on Windows this walker is only the fallback for
/// FAT/exFAT, where there is no stable device number to compare, and the
/// comparison below then degenerates to `0 == 0` — which is what we want, since
/// those volumes are enumerated one drive letter at a time anyway.
#[cfg(unix)]
fn device_of(md: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.dev()
}

#[cfg(not(unix))]
fn device_of(_md: &fs::Metadata) -> u64 {
    0
}

/// Subtrees that are a second view of content this volume already has.
///
/// On macOS `/System/Volumes/Data` is the data volume reached through a
/// firmlink, and it reports the *same* `st_dev` as `/` because an APFS volume
/// group presents one device. The device check in `scan` therefore does not
/// catch it, and descending would index every user file twice — once as
/// `/Users/alice/x`, once as `/System/Volumes/Data/Users/alice/x` — with the
/// same inode, which the FRN map would silently collapse into whichever was
/// walked last. `/System/Volumes/{Preboot,VM,Update}` hold the OS image, the
/// swapfile and update staging: nobody searches them.
#[cfg(target_os = "macos")]
pub fn is_alternate_view(path: &Path) -> bool {
    path.starts_with("/System/Volumes")
}

#[cfg(not(target_os = "macos"))]
pub fn is_alternate_view(_path: &Path) -> bool {
    false
}

/// `true` when `path` does not belong in an index of a volume with `root_dev`.
///
/// Two ways to be foreign: living on another device (a mounted disk image,
/// `/Volumes/*`, a network share), or being a second view of content this volume
/// already has (`/System/Volumes/Data`, which reports the *same* device as `/`).
///
/// This is the walk's rule, and it is public because the live reconcile has to
/// apply exactly the same one. It did not, and spent a day folding an external
/// volume's inodes into the root index: every volume's root is inode 2, so the
/// event for a mount point matched `/` by FRN and renamed it, and every file
/// below it became a root of its own. See `path_id`.
pub fn is_foreign(dev: u64, path: &Path, root_dev: u64) -> bool {
    dev != root_dev || is_alternate_view(path)
}

#[cfg(windows)]
fn identity(md: &fs::Metadata, path: &Path) -> (u64, u64) {
    // On NTFS we never get here (MFT enumeration is used instead). For FAT/exFAT
    // there is no stable file id exposed through std, so derive one from the
    // path. Renames then cost a delete+insert — acceptable for a fallback.
    let _ = md;
    (path_id(path), 0)
}

/// A file id derived from the path, for entries whose inode is not ours to use.
///
/// Every volume numbers its own files, and every volume's root is inode 2 — so
/// an entry that lives on *another* device can carry an inode that a file on
/// ours also has. Indexing `/` on a Mac with a mounted disk image therefore
/// produced an index whose root node was named after the mount point: the entry
/// for `/Volumes/<something>` arrived with inode 2, `upsert` matched the root by
/// FRN, and renamed it. The index then failed its own "is this an index of /?"
/// check and every later command silently rebuilt the whole thing — 86 seconds
/// and gigabytes, every single search.
///
/// Mount points and alternate views are recorded but never descended into, so
/// they need an id that is unique and stable, not one that is meaningful.
fn path_id(path: &Path) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.to_string_lossy().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

#[cfg(not(any(unix, windows)))]
fn identity(_md: &fs::Metadata, _path: &Path) -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

#[cfg(windows)]
fn is_hidden_name(name: &str) -> bool {
    // The attribute bit is authoritative on Windows; handled via `attrs`.
    let _ = name;
    false
}

#[cfg(not(any(unix, windows)))]
fn is_hidden_name(_name: &str) -> bool {
    false
}

pub fn scan(
    root: &Path,
    excludes: &crate::Excludes,
    cb: &mut dyn FnMut(&Entry<'_>),
) -> io::Result<crate::ScanReport> {
    let started = std::time::Instant::now();
    let mut report = crate::ScanReport::default();

    let root_md = fs::symlink_metadata(root)?;
    let (root_id, root_dev) = identity(&root_md, root);
    // The root's name is the full absolute path, so reconstructed paths come out
    // absolute ("/Applications/...") instead of relative ("Applications/...").
    let root_name = root.to_string_lossy().into_owned();

    let mut root_attrs = if root_md.is_dir() { ATTR_DIRECTORY } else { 0 };
    if is_hidden_name(&root_name) {
        root_attrs |= ATTR_HIDDEN;
    }
    cb(&Entry {
        frn: root_id,
        parent_frn: root_id, // self-parent marks it as a root
        name: &root_name,
        size: if root_md.is_dir() {
            SIZE_UNKNOWN
        } else {
            root_md.len()
        },
        mtime: mtime_of(&root_md),
        ctime: ctime_of(&root_md),
        attrs: root_attrs,
    });
    report.dirs += 1;

    let mut stack: Vec<(PathBuf, u64)> = vec![(root.to_path_buf(), root_id)];
    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    while let Some((dir, dir_id)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                report.failed(&e);
                continue;
            }
        };
        for ent in rd {
            let ent = match ent {
                Ok(e) => e,
                Err(e) => {
                    report.failed(&e);
                    continue;
                }
            };
            let path = ent.path();
            // Excluded: not recorded and not descended into, and the `stat`
            // below is not even paid for. Both halves matter — a directory that
            // is recorded but not walked appears in search as an empty folder,
            // which reads as "the exclusion did not work".
            if excludes.matches(&path) {
                report.excluded += 1;
                continue;
            }
            // symlink_metadata: never follow links, so we cannot loop.
            let md = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    report.failed(&e);
                    continue;
                }
            };
            let ft = md.file_type();
            // Two ways a directory is not ours to walk into, and both are
            // silent corruption if missed: another filesystem is grafted
            // there (its inodes are numbered independently, so they would
            // overwrite ours in the FRN map), or it is a firmlink to
            // content we already indexed under another path.
            //
            // The entry itself stays: `/Volumes/MuMu` and `/System/Volumes`
            // are real directories in this volume's namespace. It stays with a
            // *path* id rather than its inode, because "numbered
            // independently" is exactly the problem — every volume's root is
            // inode 2, so the entry for a mount point can carry the same
            // number as our own root.
            let foreign = is_foreign(device_of(&md), &path, root_dev);
            let (id, _) = if foreign {
                (path_id(&path), 0)
            } else {
                identity(&md, &path)
            };
            buf.clear();
            // Lossy on purpose: a non-UTF-8 name must not abort the whole scan.
            let name = match path.file_name() {
                Some(n) => n.to_string_lossy(),
                None => continue,
            };
            let is_dir = ft.is_dir();
            let mut attrs = if is_dir { ATTR_DIRECTORY } else { 0 };
            if ft.is_symlink() {
                attrs |= ATTR_REPARSE_POINT;
            }
            if is_hidden_name(&name) {
                attrs |= ATTR_HIDDEN;
            }

            cb(&Entry {
                frn: id,
                parent_frn: dir_id,
                name: &name,
                size: if is_dir { SIZE_UNKNOWN } else { md.len() },
                mtime: mtime_of(&md),
                ctime: ctime_of(&md),
                attrs,
            });

            if is_dir {
                report.dirs += 1;
                if foreign {
                    report.mounts += 1;
                } else {
                    stack.push((path, id));
                }
            } else {
                report.files += 1;
                // Counted here rather than in `identity` so the number means
                // "entries with more than one link", which on this backend is
                // also "entries that were all indexed".
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if md.nlink() > 1 {
                        report.hardlinks += 1;
                    }
                }
            }
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

fn mtime_of(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(TIME_UNKNOWN)
}

fn ctime_of(md: &fs::Metadata) -> i64 {
    md.created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(TIME_UNKNOWN)
}

// ------------------------------------------------------------- catch up ----

/// What a catch-up walk did. The `dirs_pruned` number is the whole point: those
/// are the subtrees we never read.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatchUpReport {
    pub upserts: usize,
    pub removes: usize,
    pub dirs_visited: usize,
    pub dirs_pruned: usize,
    pub files_seen: u64,
    pub errors: u64,
    /// The subset of `errors` the filesystem refused. Same split, same reason,
    /// as [`crate::ScanReport::denied`].
    pub denied: u64,
    pub elapsed_ms: u128,
}

impl CatchUpReport {
    pub fn changes(&self) -> usize {
        self.upserts + self.removes
    }

    /// See [`crate::ScanReport::failed`].
    pub(crate) fn failed(&mut self, e: &std::io::Error) {
        self.errors += 1;
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            self.denied += 1;
        }
    }
}

/// Bring `snap` up to date with the filesystem under `root`, emitting only the
/// changes.
///
/// This is the POSIX answer to "the process was not running". A directory whose
/// mtime is exactly what the snapshot recorded has the same children it had then
/// — creating, deleting or renaming an entry always bumps the parent's mtime —
/// so the whole subtree is skipped with a single `lstat`.
///
/// The one thing this cannot see is a file whose *content* changed inside an
/// untouched directory. Sizes and timestamps in a pruned subtree can therefore
/// be stale; names cannot. `docs/PHASE2.md` is explicit about that trade.
/// `fence` is the "we know we looked after this moment" timestamp: a directory
/// whose recorded mtime is older than `fence - 2` is trusted. The caller passes
/// the time of the last successful reconciliation (or the snapshot build), not
/// the current time — otherwise every directory ever touched after the build
/// would be re-read on every start and the prune path would never converge.
pub fn catch_up(
    root: &Path,
    snap: &fastfind_core::Snapshot,
    fence: i64,
    excludes: &crate::Excludes,
    out: &mut Vec<fastfind_core::Change>,
) -> io::Result<CatchUpReport> {
    use fastfind_core::catchup::{diff_dir, Fresh};
    use fastfind_core::table::ChildrenIndex;
    use fastfind_core::Change;

    let started = std::time::Instant::now();
    let mut report = CatchUpReport::default();
    // `FF_DEBUG_CATCHUP=1` traces every directory decision. Cheap, and the only
    // way to see why a particular directory was or was not re-read.
    let trace = std::env::var_os("FF_DEBUG_CATCHUP").is_some();

    let root_bytes = root.to_string_lossy();
    let root_node = snap
        .roots
        .iter()
        .copied()
        .find(|&r| snap.names.get(snap.table.name[r as usize]) == root_bytes.as_bytes())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot does not describe this root",
            )
        })?;

    let children = ChildrenIndex::build(&snap.table);

    // The same rule `scan` applies, and it has to be the same or the two
    // disagree about what the index contains: entries on another device are
    // recorded but never walked into, and they are keyed by path rather than by
    // an inode that belongs to someone else's numbering space.
    //
    // Without the descent rule, a catch-up of `/` walked into a mounted disk
    // image and reported every file under it as new — hundreds of thousands of
    // changes, over the replay budget, so the whole index was rebuilt instead.
    // Without the key rule, the mount point arrived with inode 2, which is also
    // `/`'s inode, and renamed the root.
    let root_dev = device_of(&fs::symlink_metadata(root)?);

    // Every identity that still exists somewhere under the root. A batch may
    // contain both `rm old.txt` and `mkdir later`, and POSIX recycles inodes
    // immediately: `later` then *is* old.txt's inode. Removing that FRN after it
    // has been reused would delete the new directory — and, because a directory
    // removal purges its subtree, everything inside it. So removals are filtered
    // against this set once the whole tree has been walked.
    let mut alive: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let start = out.len();

    // An exclusion added after the index was built leaves nodes behind, and
    // this walk would not notice them: it only reports what changed on disk,
    // and nothing under an excluded path changed. Removing them here is what
    // makes `exclude` take effect at the next start instead of at the next
    // rebuild — the difference between a setting and a rebuild instruction.
    //
    // Pushed before `start`, so the recycled-identity filter below cannot
    // cancel them: these are not removals caused by anything the walk saw.
    for path in excludes.paths() {
        let bytes = path.to_string_lossy();
        if let Some(n) = snap.resolve_path(bytes.as_bytes()) {
            if !snap.table.is_deleted(n) {
                out.push(fastfind_core::Change::Remove {
                    frn: snap.table.frn[n as usize],
                });
                report.removes += 1;
            }
        }
    }

    // (path, old node, identity, force)
    let mut stack: Vec<(PathBuf, Option<fastfind_core::NodeId>, u64, bool)> = vec![(
        root.to_path_buf(),
        Some(root_node),
        snap.table.frn[root_node as usize],
        false,
    )];

    while let Some((dir, node, frn, force)) = stack.pop() {
        // Excluded between one start and the next: the removals above already
        // cover what was indexed under it, and there is nothing to diff here.
        if excludes.matches(&dir) {
            continue;
        }
        let md = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(_) => {
                // The directory itself is gone (or became unreadable).
                if let Some(n) = node {
                    out.push(Change::Remove {
                        frn: snap.table.frn[n as usize],
                    });
                    report.removes += 1;
                }
                continue;
            }
        };
        let (now_id, _) = identity(&md, &dir);
        let mut node = node;
        let mut frn = frn;
        if let Some(n) = node {
            if snap.table.frn[n as usize] != now_id {
                // Same path, different directory: replaced. Everything under the
                // old identity is gone with it.
                out.push(Change::Remove {
                    frn: snap.table.frn[n as usize],
                });
                report.removes += 1;
                node = None;
                frn = now_id;
            }
        }
        let mtime = mtime_of(&md);
        if !force && mtime != TIME_UNKNOWN && mtime < fence {
            if let Some(n) = node {
                if snap.table.mtime[n as usize] == mtime {
                    // The entry list is exactly what the snapshot recorded, so
                    // there is nothing to diff here. Subdirectories still have
                    // to be probed: a change *inside* one of them does not bump
                    // this directory's mtime. That is the whole reason this is
                    // O(directories), not O(changed directories).
                    report.dirs_pruned += 1;
                    if trace {
                        eprintln!(
                            "  dir {} node={} pruned (mtime {})",
                            dir.display(),
                            n,
                            mtime
                        );
                    }
                    let mut kids: Vec<(PathBuf, Option<fastfind_core::NodeId>, u64, bool)> =
                        Vec::new();
                    for &c in children.children(n) {
                        if snap.table.is_deleted(c) || !snap.table.is_dir_node(c) {
                            continue;
                        }
                        let name = snap.names.get(snap.table.name[c as usize]);
                        let name = String::from_utf8_lossy(name);
                        kids.push((
                            dir.join(name.as_ref()),
                            Some(c),
                            snap.table.frn[c as usize],
                            false,
                        ));
                    }
                    // Reverse so the stack pops them in directory order.
                    for k in kids.into_iter().rev() {
                        stack.push(k);
                    }
                    continue;
                }
            }
        }

        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                report.failed(&e);
                continue;
            }
        };
        report.dirs_visited += 1;

        // Refresh this directory's own recorded mtime. Without this, a directory
        // that ever changed since the index was built mismatches forever and is
        // re-read on every single start — the prune path would never converge.
        // A metadata-only upsert does not touch the delta, so it is free.
        if let Some(n) = node {
            if snap.table.mtime[n as usize] != mtime {
                let parent_frn = match snap.table.parent[n as usize] {
                    fastfind_core::NODE_NONE => frn,
                    p => snap.table.frn[p as usize],
                };
                out.push(Change::Upsert {
                    frn,
                    parent_frn,
                    name: String::from_utf8_lossy(snap.names.get(snap.table.name[n as usize]))
                        .into_owned(),
                    size: SIZE_UNKNOWN,
                    mtime,
                    ctime: ctime_of(&md),
                    attrs: snap.table.attrs[n as usize],
                });
                report.upserts += 1;
            }
        }

        let mut fresh: Vec<Fresh> = Vec::new();
        let mut subdirs: Vec<(PathBuf, u64)> = Vec::new();
        for ent in rd {
            let ent = match ent {
                Ok(e) => e,
                Err(e) => {
                    report.failed(&e);
                    continue;
                }
            };
            let path = ent.path();
            let md = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    report.failed(&e);
                    continue;
                }
            };
            let name = match path.file_name() {
                Some(n) => n.to_string_lossy().into_owned(),
                None => continue,
            };
            let foreign = is_foreign(device_of(&md), &path, root_dev);
            let (id, _) = if foreign {
                (path_id(&path), 0)
            } else {
                identity(&md, &path)
            };
            let is_dir = md.file_type().is_dir();
            let mut attrs = if is_dir { ATTR_DIRECTORY } else { 0 };
            if md.file_type().is_symlink() {
                attrs |= ATTR_REPARSE_POINT;
            }
            if is_hidden_name(&name) {
                attrs |= ATTR_HIDDEN;
            }
            alive.insert(id);
            if is_dir {
                if !foreign {
                    subdirs.push((path, id));
                }
            } else {
                report.files_seen += 1;
            }
            fresh.push(Fresh {
                frn: id,
                name,
                is_dir,
                size: if is_dir { SIZE_UNKNOWN } else { md.len() },
                mtime: mtime_of(&md),
                ctime: ctime_of(&md),
                attrs,
            });
        }

        let diff = diff_dir(snap, &children, node, frn, &fresh);
        if trace {
            eprintln!(
                "  dir {} node={:?} frn={} fresh={} +{} -{}",
                dir.display(),
                node,
                frn,
                fresh.len(),
                diff.upserts.len(),
                diff.removes.len()
            );
        }
        report.removes += diff.removes.len();
        for frn in diff.removes {
            out.push(Change::Remove { frn });
        }
        report.upserts += diff.upserts.len();
        out.extend(diff.upserts);

        // Depth-first, parent before child, so the batch links in one pass.
        for (path, id) in subdirs.into_iter().rev() {
            let child = node.and_then(|d| {
                let name = path.file_name()?.to_string_lossy().into_owned();
                snap.find_child(d, name.as_bytes())
                    .filter(|&c| snap.table.frn[c as usize] == id)
            });
            stack.push((path, child, id, child.is_none()));
        }
    }

    // Drop removals of identities that were reused inside this same batch.
    let mut kept: Vec<fastfind_core::Change> = out.drain(start..).collect();
    let dropped = fastfind_core::catchup::drop_reused_removals(&mut kept, &alive);
    if trace && dropped > 0 {
        eprintln!("  dropped {dropped} removal(s) of recycled identities");
    }
    // `+=` rather than `=`: `out` may already hold the removals for excluded
    // paths, which were pushed before `start` on purpose. Assigning here would
    // report zero changes for a start whose only work was applying an
    // exclusion — and a caller that skips "no changes" would skip exactly that.
    let removed_here = kept
        .iter()
        .filter(|c| matches!(c, fastfind_core::Change::Remove { .. }))
        .count();
    report.removes += removed_here;
    report.upserts += kept.len() - removed_here;
    out.extend(kept);

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

/// One file, owned — the change-pipeline counterpart of [`crate::Entry`].
///
/// Events arrive one path at a time, so a borrow tied to the caller's buffer
/// would not outlive the event; the name is owned here instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedEntry {
    pub frn: u64,
    pub parent_frn: u64,
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub attrs: u32,
    /// The device this path lives on, so a caller can tell whether it belongs to
    /// the tree it is reconciling. Zero where the platform has no such notion.
    pub dev: u64,
}

/// Resolve one path to an indexable record, without walking anything.
///
/// This is the entire cost of handling a create/modify event: two `lstat`s (the
/// file and its parent, for the parent's identity) and no directory listing.
pub fn stat_path(path: &Path) -> io::Result<OwnedEntry> {
    let md = fs::symlink_metadata(path)?;
    let (frn, dev) = identity(&md, path);
    let parent_frn = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => match fs::symlink_metadata(p) {
            Ok(pmd) => identity(&pmd, p).0,
            // Parent vanished between the event and the stat; treat the node as
            // its own parent and let the batch's late-link pass fix it up.
            Err(_) => frn,
        },
        _ => frn,
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());

    let ft = md.file_type();
    let mut attrs = if ft.is_dir() { ATTR_DIRECTORY } else { 0 };
    if ft.is_symlink() {
        attrs |= ATTR_REPARSE_POINT;
    }
    if is_hidden_name(&name) {
        attrs |= ATTR_HIDDEN;
    }

    Ok(OwnedEntry {
        frn,
        parent_frn,
        name,
        size: if ft.is_dir() { SIZE_UNKNOWN } else { md.len() },
        mtime: mtime_of(&md),
        ctime: ctime_of(&md),
        attrs,
        dev,
    })
}

#[cfg(unix)]
pub mod posix_ext {
    //! Re-exports so callers do not have to import `MetadataExt` themselves.
    pub use std::os::unix::fs::MetadataExt;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Excludes;
    use std::collections::HashSet;

    /// The rule as a function, because two callers now depend on it agreeing
    /// with itself: the walk, and the live reconcile. They disagreed for a day,
    /// and the index ended up with 1,147 roots.
    #[test]
    fn foreign_is_device_or_alternate_view() {
        let here = std::env::temp_dir();
        let dev = device_of(&fs::symlink_metadata(&here).unwrap());
        assert!(!is_foreign(dev, &here, dev));
        assert!(is_foreign(dev.wrapping_add(1), &here, dev));

        let firmlink = Path::new("/System/Volumes/Data");
        assert_eq!(is_foreign(dev, firmlink, dev), cfg!(target_os = "macos"));
    }

    #[test]
    fn walks_a_temp_tree() {
        let base = std::env::temp_dir().join(format!("ff-walk-{}", std::process::id()));
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(base.join("a.txt"), b"hello").unwrap();
        fs::write(sub.join("b.log"), b"world").unwrap();

        let mut names: HashSet<String> = HashSet::new();
        let mut sizes = std::collections::HashMap::new();
        let report = scan(&base, &Excludes::default(), &mut |e| {
            names.insert(e.name.to_string());
            sizes.insert(e.name.to_string(), e.size);
        })
        .unwrap();

        assert!(names.contains("a.txt"));
        assert!(names.contains("b.log"));
        assert!(names.contains("sub"));
        assert_eq!(sizes["a.txt"], 5);
        assert_eq!(report.files, 2);
        assert_eq!(report.dirs, 2); // root + sub

        let _ = fs::remove_dir_all(&base);
    }

    /// The rule that makes "one index per volume" true.
    ///
    /// `/System/Volumes` on macOS holds one entry per APFS helper volume, and
    /// `Data` is a firmlink to the very files we index as `/`. Walking it would
    /// add millions of nodes under a second path prefix, keyed by inodes that
    /// are already in the map — so the failure is not "slow", it is "the index
    /// now says `/System/Volumes/Data/Users/...`". `Preboot` and `VM` sit on
    /// different devices, so they exercise the `st_dev` half of the rule.
    #[cfg(target_os = "macos")]
    #[test]
    fn another_view_of_the_volume_is_not_walked() {
        let p = Path::new("/System/Volumes");
        if !p.exists() {
            return;
        }
        let mut dirs = 0u64;
        let report = scan(p, &Excludes::default(), &mut |e| {
            if e.attrs & fastfind_core::model::ATTR_DIRECTORY != 0 {
                dirs += 1;
            }
        })
        .unwrap();

        assert!(
            report.mounts > 0,
            "nothing under /System/Volumes was skipped"
        );
        // Descending into `Data` would be millions. A handful of top-level
        // entries is the only way this number stays small.
        assert!(
            dirs < 50,
            "walked {dirs} directories under /System/Volumes — it descended into a mount"
        );
    }

    /// A mount point must not carry an id that something else already has.
    ///
    /// Every volume's root is inode 2, so two mounted disk images both report
    /// inode 2 — and so does `/`. The walker records mount points without
    /// descending into them, so before this was keyed by path, indexing `/` on a
    /// Mac with a mounted image renamed the root node after the mount point and
    /// the index then failed its own "is this an index of /?" check, which meant
    /// every later command rebuilt it from scratch. This is the invariant that
    /// broke: within one scan, no two entries may share an id.
    #[cfg(target_os = "macos")]
    #[test]
    fn no_two_entries_share_an_id() {
        let p = Path::new("/Volumes");
        if !p.exists() {
            return;
        }
        let mut seen: HashSet<u64> = HashSet::new();
        let mut dups: Vec<String> = Vec::new();
        let mut ids = 0u64;
        scan(p, &Excludes::default(), &mut |e| {
            ids += 1;
            if !seen.insert(e.frn) {
                dups.push(format!("{} (frn {})", e.name, e.frn));
            }
        })
        .unwrap();

        assert!(
            dups.is_empty(),
            "{} of {ids} entries reused an id, so one would overwrite the \
             other: {dups:?}",
            dups.len()
        );
    }

    #[test]
    fn catch_up_sees_changes_and_skips_untouched_subtrees() {
        use fastfind_core::{Change, IndexBuilder, LiveIndex};
        let base = std::env::temp_dir().join(format!("ff-catchup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let keep = base.join("keep");
        let sub = base.join("sub");
        fs::create_dir_all(&keep).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(keep.join("a.txt"), b"aaa").unwrap();
        fs::write(sub.join("old.txt"), b"old").unwrap();
        fs::write(sub.join("rename-me.txt"), b"rn").unwrap();
        fs::write(base.join("top.txt"), b"top").unwrap();
        let base = fs::canonicalize(&base).unwrap();

        // Snapshot the tree the way `fastfind index` would.
        let mut b = IndexBuilder::new(16, 1, std::path::MAIN_SEPARATOR as u8);
        scan(&base, &Excludes::default(), &mut |e| {
            b.upsert(
                e.frn,
                e.parent_frn,
                e.name,
                e.size,
                e.mtime,
                e.ctime,
                e.attrs,
            );
        })
        .unwrap();
        let snap = b.finish();
        let live = LiveIndex::new(snap);

        // Cross a second boundary: mtimes have one-second granularity, so a
        // change made in the same second as the scan is indistinguishable.
        std::thread::sleep(std::time::Duration::from_millis(1100));

        fs::write(sub.join("new.txt"), b"new").unwrap();
        fs::remove_file(sub.join("old.txt")).unwrap();
        fs::rename(sub.join("rename-me.txt"), sub.join("renamed.txt")).unwrap();
        // Content-only change inside an untouched directory: by design this is
        // *not* seen, because it does not move any mtime the walk can observe.
        fs::write(keep.join("a.txt"), b"aaaaa").unwrap();

        let mut changes: Vec<Change> = Vec::new();
        let report = live
            .read(|s| catch_up(&base, s, i64::MAX, &Excludes::default(), &mut changes).unwrap());

        assert!(report.dirs_pruned >= 1, "keep/ must be skipped: {report:?}");
        assert!(report.upserts >= 2, "new.txt and renamed.txt: {report:?}");
        // On Windows the fallback walk has no stable file id (std does not
        // expose the NTFS FRN), so identity is a path hash and a rename shows up
        // as remove + insert. The count is therefore platform-dependent; the
        // outcome assertions below are the real contract.
        assert!(report.removes >= 1, "old.txt is gone: {report:?}");
        assert!(
            !changes
                .iter()
                .any(|c| matches!(c, Change::Upsert { name, .. } if name == "a.txt")),
            "a content-only change inside a pruned directory is not visible to a name index"
        );

        let st = live.apply(&changes);
        assert!(
            !st.rebuilt,
            "a handful of changes must not rebuild the index"
        );
        let hits = |q: &str| {
            let query = fastfind_core::Query::parse(q, fastfind_core::now_unix());
            let (h, _) = live.search(&query, 20);
            live.read(|s| h.iter().map(|x| s.path_of(x.node)).collect::<Vec<_>>())
        };
        assert_eq!(hits("new.txt").len(), 1);
        assert!(hits("old.txt").is_empty());
        assert_eq!(hits("renamed").len(), 1);
        assert!(hits("rename-me").is_empty());

        // Convergence: a second pass must find nothing to read. Without the
        // parent-mtime refresh, the directory that changed would be re-read on
        // every start, forever.
        let mut again: Vec<Change> = Vec::new();
        let report2 =
            live.read(|s| catch_up(&base, s, i64::MAX, &Excludes::default(), &mut again).unwrap());
        assert_eq!(report2.changes(), 0, "{report2:?}");
        assert_eq!(report2.dirs_visited, 0, "everything should be pruned now");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parent_links_are_consistent() {
        let base = std::env::temp_dir().join(format!("ff-walk-p-{}", std::process::id()));
        let sub = base.join("d1").join("d2");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("deep.txt"), b"x").unwrap();

        let mut pairs: Vec<(u64, u64, String)> = Vec::new();
        scan(&base, &Excludes::default(), &mut |e| {
            pairs.push((e.frn, e.parent_frn, e.name.to_string()))
        })
        .unwrap();

        let by_name = |n: &str| pairs.iter().find(|p| p.2 == n).cloned().unwrap();
        let deep = by_name("deep.txt");
        let d2 = by_name("d2");
        assert_eq!(deep.1, d2.0, "deep.txt must point at d2");
        let d1 = by_name("d1");
        assert_eq!(d2.1, d1.0);
        let root = by_name(&base.to_string_lossy());
        assert_eq!(d1.1, root.0);
        assert_eq!(root.0, root.1, "root is self-parented");

        let _ = fs::remove_dir_all(&base);
    }

    /// Linux filenames are `&[u8]`, not UTF-8. A name like `caf\xe9.txt` is a
    /// perfectly legal file and cannot be represented as a `str`, so `Entry`
    /// carries it lossily — and the walk has to survive that rather than
    /// skipping the file or panicking halfway through a disk.
    ///
    /// The replacement character is a limitation, not a design choice: such a
    /// file is indexed and findable by its ASCII parts, but not by the byte that
    /// was lost. Pinned here because the alternative (silently dropping the
    /// entry) is indistinguishable from the file not existing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_name_is_indexed_lossily_instead_of_dropped() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let base = std::env::temp_dir().join(format!("ff-walk-nu-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let raw = OsStr::from_bytes(b"caf\xe9.txt");
        fs::write(base.join(raw), b"x").unwrap();

        let mut names: Vec<String> = Vec::new();
        let report = scan(&base, &Excludes::default(), &mut |e| {
            names.push(e.name.to_string())
        })
        .unwrap();

        assert_eq!(report.files, 1, "the file was dropped: {names:?}");
        assert!(
            names
                .iter()
                .any(|n| n.starts_with("caf") && n.ends_with(".txt")),
            "{names:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
