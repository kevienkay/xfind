//! A hardlink is one file with several names, and the index has to make all of
//! them findable.
//!
//! It did not. The index keys a node by identity, and identity was the inode, so
//! the second link renamed the first: one node, one path, and the other names
//! were gone. Silently — the index that resulted was perfectly consistent, and
//! `verify` said `ok`.
//!
//! Measured before the fix, on three links to one file:
//!
//! ```text
//! $ ls -li            31293993 link_a.txt  link_b.txt  original.txt
//!   files 3 · nodes 2
//!   search link_b   → 1 hit,  .../link_b.txt
//!   search link_a   → 0 hits
//!   search original → 0 hits
//!   verify          → ok
//! ```
//!
//! `docs/HARDLINKS.md` is the decision behind the fix: three entries, not one.
//! This is a file *finder*, and the user who made a link wants to find the file
//! by the name they remember.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ff-hl-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
        Self { base }
    }

    fn root(&self) -> PathBuf {
        self.base.join("tree")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .arg("--db")
            .arg(self.base.join("db"))
            .env("HOME", self.base.join("home"))
            .env_remove("FASTFIND_DB")
            .output()
            .expect("cannot run fastfind")
    }

    fn index(&self) -> String {
        let out = self.run(&["index", self.root().to_str().unwrap()]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "index failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn search(&self, query: &str) -> String {
        let out = self.run(&["search", query, "--no-daemon", "--json"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// Three names for one file: three hits, and each one is the path that was
/// asked for.
#[test]
fn every_name_of_a_hardlinked_file_is_findable() {
    let s = Sandbox::new("three");
    fs::write(s.root().join("original.txt"), b"shared").unwrap();
    fs::hard_link(s.root().join("original.txt"), s.root().join("link_a.txt")).unwrap();
    fs::hard_link(s.root().join("original.txt"), s.root().join("link_b.txt")).unwrap();

    let out = s.index();
    // Said out loud, because the count is the only visible difference between
    // "indexed three entries" and "indexed one and lost two".
    assert!(
        out.contains("hardlinks") && out.contains("every name indexed"),
        "the scan has to report what it did with them:\n{out}"
    );

    for name in ["original", "link_a", "link_b"] {
        let json = s.search(name);
        assert!(
            json.contains(&format!("{name}.txt")),
            "searching {name:?} must find it:\n{json}"
        );
        // ...and exactly once. Three entries means three nodes, not three
        // postings for one node. Counted on the `name` field, because the path
        // contains the name too.
        assert_eq!(
            json.matches(&format!("\"name\":\"{name}.txt\"")).count(),
            1,
            "{name:?} is either missing or duplicated:\n{json}"
        );
    }

    // `verify` is what said "ok" through all of this before. It has to stay
    // happy now for the opposite reason: three distinct identities, no duplicate
    // FRNs.
    let out = s.run(&["verify"]);
    assert!(
        out.status.success(),
        "verify: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The one that is easy to get wrong in the other direction: a *directory* has
/// `nlink > 1` on POSIX (`.` and `..`), so keying multi-link entries by path
/// would key every directory by path — and then every directory rename would be
/// a delete plus an insert instead of a rename.
#[test]
fn a_directory_is_still_keyed_by_its_inode() {
    let s = Sandbox::new("dirs");
    let sub = s.root().join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("inside.txt"), b"x").unwrap();
    s.index();

    // Rename the directory and catch up. A path-keyed directory would arrive as
    // "old path gone, new path appeared"; an inode-keyed one as a rename, i.e.
    // the same identity under a new name.
    let moved = s.root().join("moved");
    fs::rename(&sub, &moved).unwrap();
    let out = s.run(&["catchup", s.root().to_str().unwrap()]);
    assert!(
        out.status.success(),
        "catchup: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json = s.search("inside");
    assert!(json.contains("inside.txt"), "{json}");
    assert!(
        json.contains("moved"),
        "the child has to follow its directory:\n{json}"
    );
    assert!(!json.contains("/sub/"), "the old path survived:\n{json}");
}

/// Removing one link removes one entry. This is where a shared identity would
/// have been catastrophic: an inode-keyed removal takes the FRN with it, and a
/// directory removal purges its subtree — so `rm link_a` would have deleted the
/// other two as well.
#[test]
fn deleting_one_link_leaves_the_others() {
    let s = Sandbox::new("delete");
    fs::write(s.root().join("kept.txt"), b"shared").unwrap();
    fs::hard_link(s.root().join("kept.txt"), s.root().join("gone.txt")).unwrap();
    s.index();
    assert!(s.search("gone").contains("gone.txt"));

    fs::remove_file(s.root().join("gone.txt")).unwrap();
    let out = s.run(&["catchup", s.root().to_str().unwrap()]);
    assert!(
        out.status.success(),
        "catchup: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let json = s.search("gone");
    assert!(
        !json.contains("gone.txt"),
        "the deleted link is still indexed:\n{json}"
    );
    let json = s.search("kept");
    assert!(
        json.contains("kept.txt"),
        "deleting one link took the other with it:\n{json}"
    );
}
