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
    let _ = path;
    // inode is unique per (device, inode); we index one volume at a time, so the
    // inode alone is a valid key. Multi-volume support keys on (dev, ino).
    (md.ino(), md.dev())
}

#[cfg(windows)]
fn identity(md: &fs::Metadata, path: &Path) -> (u64, u64) {
    // On NTFS we never get here (MFT enumeration is used instead). For FAT/exFAT
    // there is no stable file id exposed through std, so derive one from the
    // path. Renames then cost a delete+insert — acceptable for a fallback.
    let id = {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in path.to_string_lossy().as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h
    };
    let _ = md;
    (id, 0)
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

pub fn scan(root: &Path, cb: &mut dyn FnMut(&Entry<'_>)) -> io::Result<crate::ScanReport> {
    let started = std::time::Instant::now();
    let mut report = crate::ScanReport::default();

    let root_md = fs::symlink_metadata(root)?;
    let (root_id, _dev) = identity(&root_md, root);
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
            Err(_) => {
                report.errors += 1;
                continue;
            }
        };
        for ent in rd {
            let ent = match ent {
                Ok(e) => e,
                Err(_) => {
                    report.errors += 1;
                    continue;
                }
            };
            let path = ent.path();
            // symlink_metadata: never follow links, so we cannot loop.
            let md = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    report.errors += 1;
                    continue;
                }
            };
            let ft = md.file_type();
            let (id, _) = identity(&md, &path);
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
                stack.push((path, id));
            } else {
                report.files += 1;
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
}

/// Resolve one path to an indexable record, without walking anything.
///
/// This is the entire cost of handling a create/modify event: two `lstat`s (the
/// file and its parent, for the parent's identity) and no directory listing.
pub fn stat_path(path: &Path) -> io::Result<OwnedEntry> {
    let md = fs::symlink_metadata(path)?;
    let (frn, _dev) = identity(&md, path);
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
    use std::collections::HashSet;

    #[test]
    fn walks_a_temp_tree() {
        let base = std::env::temp_dir().join(format!("ff-walk-{}", std::process::id()));
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(base.join("a.txt"), b"hello").unwrap();
        fs::write(sub.join("b.log"), b"world").unwrap();

        let mut names: HashSet<String> = HashSet::new();
        let mut sizes = std::collections::HashMap::new();
        let report = scan(&base, &mut |e| {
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

    #[test]
    fn parent_links_are_consistent() {
        let base = std::env::temp_dir().join(format!("ff-walk-p-{}", std::process::id()));
        let sub = base.join("d1").join("d2");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("deep.txt"), b"x").unwrap();

        let mut pairs: Vec<(u64, u64, String)> = Vec::new();
        scan(&base, &mut |e| {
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
}
