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
        let (_, out, err) = self.run_code(args);
        (out, err)
    }

    fn run_code(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(BIN)
            .args(args)
            .arg("--db")
            .arg(self.base.join("db"))
            .output()
            .expect("cannot run fastfind");
        (
            out.status.code().unwrap_or(-1),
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

/// A work list is not a question: paths that are gone are skipped.
///
/// The daemon writes one of these from a filesystem batch, and a file deleted
/// between the batch and the pass is the normal case, not an error. A single
/// path on the command line keeps the loud failure — there the user typed
/// something that does not exist.
#[test]
fn a_work_list_skips_paths_that_are_gone() {
    let s = Sandbox::new("work-list");
    s.index();

    let live = s.root().join("a").join("note.md");
    let gone = s.root().join("a").join("deleted.md");
    let list = s.base.join("pending.txt");
    fs::write(&list, format!("{}\n{}\n", live.display(), gone.display())).unwrap();

    let (code, out, err) = s.run_code(&["content", "--from", list.to_str().unwrap()]);
    assert_eq!(code, 0, "a gone path is not a failure:\n{out}\n{err}");
    assert!(
        out.contains("1 docs total"),
        "the live path should have been indexed:\n{out}\n{err}"
    );
    assert!(
        !err.contains("not inside the indexed tree"),
        "a work list must not report a deleted path as a wrong one:\n{err}"
    );
}

/// A path that is on disk but not in the index is not a deletion.
///
/// `resolve_path` answers `None` for both, and the difference decides whether
/// the caller gives up or asks again. The daemon writes a work list from a
/// filesystem batch, so a pass can start while the baseline still predates the
/// file: the Windows failure that made this file's sibling time out for
/// twenty-five seconds said "1 gone" about a file sitting right there on disk.
/// "Gone" is final — the follower drops the path and never asks again — so the
/// two have to be distinguishable, and the retry has to actually work.
#[test]
fn a_work_list_says_when_a_path_is_on_disk_but_not_indexed_yet() {
    let s = Sandbox::new("not-yet");
    s.index();

    // Written after the snapshot was built, so the index has never seen it.
    let late = s.root().join("a").join("late.md");
    fs::write(&late, b"a zeppelin over the harbour").unwrap();
    let list = s.base.join("pending.txt");
    fs::write(&list, format!("{}\n", late.display())).unwrap();

    let (code, out, err) = s.run_code(&["content", "--from", list.to_str().unwrap()]);
    assert_eq!(
        code, 3,
        "a file that exists must not be answered as gone:\n{out}\n{err}"
    );
    assert!(
        err.contains("on disk but not in the index yet"),
        "the message does not say which of the two it is:\n{err}"
    );
    assert!(
        !err.contains("is still in the index"),
        "it called a file that exists gone:\n{err}"
    );

    // And the answer changes once the index catches up — which is the whole
    // reason for asking again instead of dropping the path.
    s.index();
    let (code, out, err) = s.run_code(&["content", "--from", list.to_str().unwrap()]);
    assert_eq!(code, 0, "the second ask failed:\n{out}\n{err}");
    assert!(
        out.contains("1 indexed"),
        "the retry did not index the file:\n{out}\n{err}"
    );
}

#[test]
fn a_good_index_still_indexes_content() {
    let s = Sandbox::new("good");
    s.index();

    // `--yes` because the target *is* the whole index, which is the one case
    // that asks first — see the test below.
    let (out, err) = s.run(&["content", s.root().to_str().unwrap(), "--yes"]);

    assert!(
        out.contains("1 docs total"),
        "the happy path stopped working:\n{out}\n{err}"
    );
}

/// A pass with no limit over the whole index is the one request that can read
/// everything there is, so it asks — and measures first, because "how much is
/// that" is not a number a user can guess.
///
/// `Command::output()` hands the child a null stdin, which is also what a
/// script and a CI job hand it: the requirement has to be *stated* rather than
/// prompted into the void, and it has to fail rather than block.
#[test]
fn a_whole_index_pass_asks_before_reading_everything() {
    let s = Sandbox::new("whole-index");
    s.index();

    let (code, out, err) = s.run_code(&["content", s.root().to_str().unwrap()]);
    assert_eq!(code, 2, "it did not refuse:\n{out}\n{err}");
    assert!(
        err.contains("is the whole index"),
        "the target was not named:\n{err}"
    );
    assert!(
        err.contains("1 text files"),
        "the survey is missing the count:\n{err}"
    );
    assert!(
        err.contains("--yes"),
        "it does not say how to proceed:\n{err}"
    );
    assert!(out.is_empty(), "it indexed something anyway:\n{out}");

    // The same command, with the answer given.
    let (code, out, err) = s.run_code(&["content", s.root().to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "--yes was not honoured:\n{out}\n{err}");
    assert!(out.contains("1 docs total"), "{out}\n{err}");
}

/// A subtree is not the whole index, and is exactly what the user named: no
/// question, no default cap, everything under it.
#[test]
fn a_subtree_pass_neither_asks_nor_stops_early() {
    let s = Sandbox::new("subtree");
    s.index();
    for n in 0..3 {
        fs::write(s.root().join("a").join(format!("note{n}.md")), b"text").unwrap();
    }
    s.index();

    let (code, out, err) = s.run_code(&["content", s.root().join("a").to_str().unwrap()]);
    assert_eq!(
        code, 0,
        "a subtree pass should not need --yes:\n{out}\n{err}"
    );
    assert!(
        out.contains("4 text files · 4 covered · 0 not indexed"),
        "the pass stopped short or covered the wrong range:\n{out}\n{err}"
    );
}
