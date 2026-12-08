//! What `catchup` does when it can reopen the change journal, and what it does
//! when it cannot.
//!
//! These drive the real binary. The choice between "replayed the journal" and
//! "walked the tree" is made inside `resume_index`, and the only honest way to
//! observe it is to watch which one a real process picks — a unit test would
//! have to reimplement the branch in order to test it.
//!
//! macOS only: on Windows the equivalent is the USN journal, and on Linux there
//! is no journal at all, so the fallback is the only path.

#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

/// The byte offset of `last_usn` inside `checkpoint.bin`.
///
/// `MAGIC`(4) + version(4) + `volume_id`(4) + `journal_id`(8) — the two `u32`
/// fields make this unaligned, which is why it is 20 and not 24. `set_marker`
/// asserts the file is still 72 bytes, so a layout change fails here loudly
/// instead of silently poking the wrong field.
const MARKER_AT: usize = 20;

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ff-replay-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("a")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        Self { base }
    }

    fn root(&self) -> PathBuf {
        self.base.join("tree")
    }

    fn db(&self) -> PathBuf {
        self.base.join("db")
    }

    fn run(&self, args: &[&str]) -> (String, String) {
        let out = Command::new(BIN)
            .args(args)
            .arg("--db")
            .arg(self.db())
            .output()
            .expect("cannot run fastfind");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn index(&self) -> String {
        let (out, err) = self.run(&["index", self.root().to_str().unwrap()]);
        assert!(out.contains("nodes"), "index failed:\n{out}\n{err}");
        out
    }

    fn catchup(&self) -> (String, String) {
        self.run(&["catchup", self.root().to_str().unwrap()])
    }

    fn search(&self, query: &str) -> String {
        let (out, err) = self.run(&["search", query, "--no-daemon"]);
        format!("{out}{err}")
    }

    /// The one checkpoint this sandbox has. There is one root, so there is one.
    fn checkpoint(&self) -> PathBuf {
        for entry in fs::read_dir(self.db()).unwrap() {
            let p = entry
                .unwrap()
                .path()
                .join("native-index")
                .join("checkpoint.bin");
            if p.exists() {
                return p;
            }
        }
        panic!("no checkpoint under {}", self.db().display());
    }

    fn marker(&self) -> i64 {
        let d = fs::read(self.checkpoint()).unwrap();
        assert_eq!(d.len(), 72, "checkpoint layout changed");
        i64::from_le_bytes(d[MARKER_AT..MARKER_AT + 8].try_into().unwrap())
    }

    fn set_marker(&self, id: i64) {
        let path = self.checkpoint();
        let mut d = fs::read(&path).unwrap();
        assert_eq!(d.len(), 72, "checkpoint layout changed");
        d[MARKER_AT..MARKER_AT + 8].copy_from_slice(&id.to_le_bytes());
        fs::write(&path, d).unwrap();
    }

    /// Create `kept.txt` and `doomed.txt`, index, then delete one and create
    /// another — the state every test below starts from.
    fn with_one_change(tag: &str) -> Self {
        let s = Self::new(tag);
        fs::write(s.root().join("a").join("kept.txt"), b"kept").unwrap();
        fs::write(s.root().join("a").join("doomed.txt"), b"doomed").unwrap();
        s.index();
        fs::remove_file(s.root().join("a").join("doomed.txt")).unwrap();
        fs::write(s.root().join("a").join("born.txt"), b"born").unwrap();
        // fseventsd writes the history to disk asynchronously. Reading it
        // before that flush would make this test flaky for a reason that has
        // nothing to do with the code under test.
        std::thread::sleep(Duration::from_millis(900));
        s
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
fn a_change_made_while_we_were_away_is_replayed() {
    let s = Sandbox::with_one_change("replay");
    let (out, err) = s.catchup();

    assert!(
        out.contains("replayed the change journal"),
        "expected the journal, not a walk:\n{out}\n{err}"
    );
    // The whole point of replaying instead of walking: no directory is probed.
    assert!(
        out.contains("0 dir(s) probed"),
        "a replay should not probe directories:\n{out}"
    );
    // And the answer has to be right, not just fast.
    assert!(
        s.search("born").contains("born.txt"),
        "new file not indexed"
    );
    assert!(
        !s.search("doomed").contains("doomed.txt"),
        "deleted file still indexed"
    );
}

#[test]
fn a_checkpoint_with_no_marker_walks_instead_and_says_why() {
    let s = Sandbox::with_one_change("nomarker");
    s.set_marker(0);

    let (out, err) = s.catchup();
    assert!(
        !out.contains("replayed the change journal"),
        "id 0 must not be treated as a position:\n{out}"
    );
    assert!(
        out.contains("re-walked changed directories only"),
        "expected the pruned walk:\n{out}"
    );
    // A one-word diagnosis is no diagnosis: the reason has to name the id.
    assert!(
        err.contains("cannot be replayed from id 0"),
        "the fallback must explain itself:\n{err}"
    );
    // Falling back is not allowed to lose the change.
    assert!(s.search("born").contains("born.txt"));
}

#[test]
fn a_marker_from_the_future_walks_instead_of_reporting_nothing_changed() {
    let s = Sandbox::with_one_change("future");
    s.set_marker(9_000_000_000);

    let (out, err) = s.catchup();
    assert!(
        !out.contains("replayed the change journal"),
        "a future id must not read as 'nothing changed':\n{out}"
    );
    assert!(
        err.contains("ahead of the journal"),
        "the reason should say which side is ahead:\n{err}"
    );
    assert!(s.search("born").contains("born.txt"));
}

#[test]
fn a_refused_replay_still_advances_the_marker() {
    let s = Sandbox::with_one_change("advance");
    s.set_marker(0);

    let (_, err) = s.catchup();
    assert!(err.contains("cannot be replayed"), "setup failed:\n{err}");
    assert!(
        s.marker() > 0,
        "the walk covered the tree, so the marker must move — otherwise every \
         start pays the walk again"
    );

    // The proof that it moved to the right place, and not past the changes.
    let (out, _) = s.catchup();
    assert!(
        out.contains("replayed the change journal"),
        "the next start should be back on the journal:\n{out}"
    );
}

#[test]
fn a_missing_root_is_not_mistaken_for_an_empty_journal() {
    let s = Sandbox::with_one_change("missing");
    let gone = s.root().join("a");
    fs::remove_dir_all(&gone).unwrap();

    // The root itself is gone: `replay` must refuse rather than return zero
    // paths, which would read as "nothing changed" and leave a stale index.
    let dead = s.base.join("gone");
    let (out, err) = s.run(&["catchup", dead.to_str().unwrap()]);
    assert!(
        err.contains("rebuilding") || out.contains("full rescan"),
        "a missing root should lead to a rebuild, not silence:\n{out}\n{err}"
    );
}

/// Keeps `Path` in scope for the helper signatures above.
#[allow(dead_code)]
fn _unused(_: &Path) {}

/// A burst of changes immediately before the catch-up must all be there.
///
/// `fseventsd` writes the journal a few milliseconds after the change, so one
/// pass ends at `HistoryDone` holding only what had reached disk — and returns
/// it as if it were everything. This is the CI failure of 2026-12-07: six writes
/// and a rename, two events replayed, then an assertion about the seventh file.
///
/// No sleep before the catch-up, which is the whole point. `with_one_change`
/// sleeps 900 ms and every other test needs it; that sleep is also exactly what
/// hides this.
#[test]
fn changes_made_just_before_the_catch_up_are_all_replayed() {
    let s = Sandbox::new("burst");
    fs::write(s.root().join("a").join("seed.txt"), b"seed").unwrap();
    s.index();
    std::thread::sleep(Duration::from_millis(200));

    for i in 0..5 {
        fs::write(s.root().join("a").join(format!("burst{i}.txt")), b"y").unwrap();
    }
    fs::create_dir_all(s.root().join("later")).unwrap();
    fs::write(s.root().join("later").join("deep.txt"), b"z").unwrap();

    let (out, err) = s.catchup();
    assert!(
        out.contains("replayed the change journal"),
        "expected the journal:\n{out}\n{err}"
    );

    for i in 0..5 {
        let name = format!("burst{i}.txt");
        assert!(
            s.search(&format!("burst{i}")).contains(&name),
            "{name} was not replayed:\n{out}"
        );
    }
    assert!(
        s.search("deep").contains("deep.txt"),
        "the last write was not replayed:\n{out}"
    );
}
