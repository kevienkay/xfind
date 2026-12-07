//! `content` has two reasons to say "that path does not resolve", and they call
//! for opposite actions.
//!
//! "Not inside the indexed tree" is the user's mistake: retype the path. "This
//! snapshot is not an index of this tree" is the index's mistake: rebuild it.
//! The second one is not hypothetical — a build before the mount-point fix left
//! an index of `/` whose root node was named after a mounted disk image, so
//! every absolute path missed, and the message pointed at a path that was
//! spelled perfectly. That is why the recorded root is checked before any path
//! is resolved.
//!
//! Both drive the real binary: the decision lives in `cmd_content`, and the only
//! honest way to see which branch it takes is to run it.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ff-content-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("a")).unwrap();
        fs::create_dir_all(base.join("other")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        Self { base }
    }

    fn root(&self) -> PathBuf {
        self.base.join("tree")
    }

    fn run(&self, args: &[&str]) -> (String, String) {
        let out = Command::new(BIN)
            .args(args)
            .arg("--db")
            .arg(self.base.join("db"))
            .output()
            .expect("cannot run fastfind");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn index(&self) {
        fs::write(
            self.root().join("a").join("note.md"),
            b"the quick brown fox",
        )
        .unwrap();
        let (out, err) = self.run(&["index", self.root().to_str().unwrap()]);
        assert!(out.contains("nodes"), "index failed:\n{out}\n{err}");
    }

    /// The one index directory this sandbox has.
    fn index_dir(&self) -> PathBuf {
        for entry in fs::read_dir(self.base.join("db")).unwrap() {
            let p = entry.unwrap().path();
            if p.join("native-index").join("snapshot.bin").exists() {
                return p;
            }
        }
        panic!("no index under {}", self.base.display());
    }
}

#[test]
fn a_path_outside_the_tree_names_the_root_it_is_inside() {
    let s = Sandbox::new("outside");
    s.index();

    let (_, err) = s.run(&["content", s.base.join("other").to_str().unwrap()]);

    // `canonicalize` on macOS turns /var into /private/var, so compare the tail.
    assert!(
        err.contains("is not inside the indexed tree"),
        "wrong message:\n{err}"
    );
    assert!(
        err.contains("tree"),
        "the message does not say what the tree is:\n{err}"
    );
    // This index is fine, so it must not be blamed: the two messages lead to
    // opposite actions and telling them apart is the whole point of the check.
    assert!(
        !err.contains("says its root is"),
        "a good index was reported as stale:\n{err}"
    );
}

#[test]
fn a_snapshot_that_disagrees_with_its_recorded_root_is_called_stale() {
    let s = Sandbox::new("stale");
    s.index();

    // Exactly the state the stale index was in: `root.txt` says one thing, the
    // snapshot's root node says another. Rewriting the recorded root is the
    // cheapest way to reproduce it without hand-editing a 280 MB file.
    let dir = s.index_dir();
    let elsewhere = s.base.join("other");
    fs::write(dir.join("root.txt"), elsewhere.to_string_lossy().as_bytes()).unwrap();

    let (_, err) = s.run(&["content", s.root().to_str().unwrap()]);

    assert!(
        err.contains("says its root is"),
        "the mismatch was not detected:\n{err}"
    );
    assert!(
        err.contains("run: fastfind index"),
        "the message does not say how to fix it:\n{err}"
    );
    // The point of the whole check: it must not be the "not inside" message,
    // because in this state every path is outside, including the right one.
    assert!(
        !err.contains("is not inside the indexed tree"),
        "the stale index was reported as a wrong path:\n{err}"
    );
}

#[test]
fn a_good_index_still_indexes_content() {
    let s = Sandbox::new("good");
    s.index();

    let (out, err) = s.run(&["content", s.root().to_str().unwrap()]);

    assert!(
        out.contains("1 docs total"),
        "the happy path stopped working:\n{out}\n{err}"
    );
}
