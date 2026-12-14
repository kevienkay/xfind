//! Where the index lives on disk.
//!
//! These lived in the CLI until a second binary needed them. Duplicating a
//! 12-line path scheme is exactly the kind of drift this project keeps writing
//! notes about — the CLI would find the index and the UI would not, and the
//! symptom would be "no index" with a perfectly good index on disk.
//!
//! Layout, per indexed root:
//!
//! ```text
//! <db>/<slug(root)>/
//!     native-index/
//!         snapshot.bin
//!         checkpoint.bin
//!     content-index/
//!         tantivy/
//!         content-state.bin
//! ```

use std::path::{Path, PathBuf};

/// A filesystem-safe name for an indexed root.
///
/// `/Users/alice` becomes `Users_alice`, capped at 64 characters. The cap is
/// not cosmetic: this string ends up in a path, and deep roots would otherwise
/// produce names longer than `NAME_MAX`.
pub fn slug(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(64);
    let mut last_sep = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_sep = false;
        } else if !last_sep {
            out.push('_');
            last_sep = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "root".to_string()
    } else {
        trimmed
    }
}

/// The per-root directory inside a database.
pub fn volume_dir(db: &Path, root: &Path) -> PathBuf {
    db.join(slug(root))
}

/// Directory holding the native index for one volume.
///
/// Migrates the pre-split layout in place: older builds wrote `snapshot.bin`
/// and `checkpoint.bin` directly in the volume directory, and an existing index
/// must keep working.
pub fn native_dir(dir: &Path) -> PathBuf {
    let nd = dir.join("native-index");
    if !nd.exists() {
        let _ = std::fs::create_dir_all(&nd);
        for f in ["snapshot.bin", "checkpoint.bin"] {
            let old = dir.join(f);
            if old.exists() {
                let _ = std::fs::rename(&old, nd.join(f));
            }
        }
    }
    nd
}

/// Directory holding the Tantivy content index for one volume.
pub fn content_dir(dir: &Path) -> PathBuf {
    dir.join("content-index")
}

/// Does this volume directory have a native snapshot?
pub fn has_native(dir: &Path) -> bool {
    dir.join("native-index").join("snapshot.bin").exists() || dir.join("snapshot.bin").exists()
}

/// Record which tree an index directory belongs to.
///
/// The directory name is a slug and a slug is lossy — `/Users/alice` and
/// `/Users_alice` both become `Users_alice` — so the root is written down
/// rather than recovered. A resume that guessed wrong would reconcile the
/// index against a different tree and delete everything that is not in it.
pub fn write_root(dir: &Path, root: &Path) {
    let _ = std::fs::write(dir.join("root.txt"), root.to_string_lossy().as_bytes());
}

/// The root an index directory was built from, if it was recorded.
pub fn read_root(dir: &Path) -> Option<PathBuf> {
    let s = std::fs::read_to_string(dir.join("root.txt")).ok()?;
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// Every indexed volume under a database, as `(index dir, root)`.
///
/// Sorted by root so that two daemons built from the same database answer in
/// the same order. Directories without a recorded root are skipped: they are
/// either a pre-`root.txt` build or not an index at all, and neither can be
/// resumed safely.
pub fn indexed_volumes(db: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(db) else {
        return out;
    };
    for ent in rd.flatten() {
        let dir = ent.path();
        if !dir.is_dir() || !has_native(&dir) {
            continue;
        }
        if let Some(root) = read_root(&dir) {
            out.push((dir, root));
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// With one index on disk, use it. With several, prefer `volume`, else the most
/// recently built one.
pub fn find_index_dir(db: &Path, volume: Option<&str>) -> PathBuf {
    if let Some(v) = volume {
        return db.join(slug(Path::new(v)));
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(rd) = std::fs::read_dir(db) {
        for ent in rd.flatten() {
            // New layout first, then the pre-split one, so an existing index is
            // found rather than reported as missing.
            let mut p = ent.path().join("native-index").join("snapshot.bin");
            if !p.exists() {
                p = ent.path().join("snapshot.bin");
            }
            if let Ok(md) = std::fs::metadata(&p) {
                if let Ok(modified) = md.modified() {
                    if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                        best = Some((modified, ent.path()));
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p).unwrap_or_else(|| db.to_path_buf())
}

/// The default database: `~/.fastfind`, or `FASTFIND_DB` if set.
pub fn default_db() -> PathBuf {
    if let Ok(v) = std::env::var("FASTFIND_DB") {
        return PathBuf::from(v);
    }
    PathBuf::from(home().unwrap_or_else(|| PathBuf::from("."))).join(".fastfind")
}

/// The user's home directory, as the environment reports it.
///
/// Not a `dirs` crate: the only thing that needs it is expanding `~` in the
/// settings file, and `HOME`/`USERPROFILE` is what the login item's environment
/// will actually have. A home directory resolved by a library from a directory
/// service could disagree with the one the user typed the path against.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_stable_and_bounded() {
        assert_eq!(slug(Path::new("/Users/alice")), "Users_alice");
        assert_eq!(slug(Path::new("/")), "root");
        assert_eq!(slug(Path::new("")), "root");
        // Separator runs collapse, so `a//b` and `a/b` name the same index.
        assert_eq!(slug(Path::new("/a//b")), "a_b");
        assert!(slug(Path::new(&"/x".repeat(200))).len() <= 64);
    }

    #[test]
    fn a_volume_dir_is_stable_across_calls() {
        let db = Path::new("/tmp/db");
        let root = Path::new("/Users/alice");
        assert_eq!(volume_dir(db, root), volume_dir(db, root));
        assert_eq!(volume_dir(db, root), Path::new("/tmp/db/Users_alice"));
    }
}
