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

// Keep the spelling used for I/O intact. Only compare drive aliases and
// calculate the index key using the spelling without the Win32 long prefix.
#[cfg(windows)]
fn root_key(root: &Path) -> PathBuf {
    let raw = root.to_string_lossy().replace('/', "\\");
    let mut path = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
    };
    if path.as_bytes().get(1) == Some(&b':') {
        path[..1].make_ascii_uppercase();
    }
    PathBuf::from(path)
}

#[cfg(not(windows))]
fn root_key(root: &Path) -> &Path {
    root
}

/// The per-root directory inside a database.
pub fn volume_dir(db: &Path, root: &Path) -> PathBuf {
    let key = root_key(root);
    let root: &Path = key.as_ref();
    let name = slug(root);
    let legacy = db.join(&name);
    let raw = root.as_os_str().as_encoded_bytes();
    // The readable slug discards punctuation and non-ASCII names and
    // truncates long paths. Never alias two such roots. Keep existing
    // installations addressable without renaming directories under a daemon.
    let ambiguous = raw.len() > 64
        || raw
            .iter()
            .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'/' | b'\\' | b':' | b'?'));
    match read_root(&legacy) {
        Some(previous) if root_key(&previous) == root => return legacy,
        None if !ambiguous || has_native(&legacy) => return legacy,
        _ => {}
    }
    let digest = raw.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    });
    db.join(format!("{}-{digest:016x}", &name[..name.len().min(47)]))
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
        let path = Path::new(v);
        let root = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let dir = volume_dir(db, &root);
        if has_native(&dir) {
            return dir;
        }
        return volume_dir(db, path);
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

    #[cfg(windows)]
    #[test]
    fn drive_aliases_share_an_index_even_with_a_stored_root() {
        let db = std::env::temp_dir().join(format!("ff-win-drive-{}", std::process::id()));
        for path in [r"C:\", r"C:\合同", r"\\server\share\合同"] {
            let root = Path::new(path);
            let dir = volume_dir(&db, root);
            std::fs::create_dir_all(&dir).unwrap();
            write_root(&dir, root);
            let long = if let Some(unc) = path.strip_prefix(r"\\") {
                format!(r"\\?\UNC\{unc}")
            } else {
                format!(r"\\?\{path}")
            };
            assert_eq!(dir, volume_dir(&db, Path::new(&long)));
        }
        std::fs::remove_dir_all(db).unwrap();
    }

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
    fn distinct_roots_with_lossy_slugs_keep_independent_indexes() {
        let db = std::env::temp_dir().join(format!("ff-roots-{}", std::process::id()));
        let a = Path::new("/data/合同");
        let b = Path::new("/data/文档");
        assert_eq!(slug(a), slug(b));
        assert_ne!(volume_dir(&db, a), volume_dir(&db, b));
        let long = "/long".repeat(30);
        assert_ne!(
            volume_dir(&db, Path::new(&format!("{long}/a"))),
            volume_dir(&db, Path::new(&format!("{long}/b")))
        );
        let legacy = db.join(slug(a));
        std::fs::create_dir_all(&legacy).unwrap();
        write_root(&legacy, a);
        assert_eq!(volume_dir(&db, a), legacy);
        assert_ne!(volume_dir(&db, b), legacy);
        std::fs::remove_dir_all(db).unwrap();
    }

    #[test]
    fn a_volume_dir_is_stable_across_calls() {
        let db = Path::new("/tmp/db");
        let root = Path::new("/Users/alice");
        assert_eq!(volume_dir(db, root), volume_dir(db, root));
        assert_eq!(volume_dir(db, root), Path::new("/tmp/db/Users_alice"));
    }
}
