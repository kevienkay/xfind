//! Content indexing while the daemon is running.
//!
//! Two failures, both of which made `fastfind content` useless on a machine
//! where the app is installed:
//!
//! 1. The daemon opened the content index with a writer, and Tantivy's writer is
//!    an exclusive lock on the directory. Login startup means the daemon is
//!    always up, so `content` always failed — in 0.21 s, with `LockBusy`, having
//!    indexed nothing.
//! 2. Even with that fixed, the daemon's reader was frozen: `ReloadPolicy::Manual`
//!    and a `reload()` that only ran inside `commit()`, which a read-only daemon
//!    never calls. Documents added afterwards were invisible until a restart.
//!
//! This drives the real binary because both are properties of the process, not
//! of a function.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

struct Sandbox {
    base: PathBuf,
    daemon: Option<Child>,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ff-live-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("docs")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        fs::write(
            base.join("tree").join("docs").join("notes.txt"),
            b"the quick brown fox\n",
        )
        .unwrap();
        Self { base, daemon: None }
    }

    fn root(&self) -> PathBuf {
        self.base.join("tree")
    }

    fn db(&self) -> PathBuf {
        self.base.join("db")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .arg("--db")
            .arg(self.db())
            .output()
            .expect("cannot run fastfind")
    }

    fn index(&self) {
        let out = self.run(&["index", self.root().to_str().unwrap()]);
        assert!(
            out.status.success(),
            "index failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn content(&self) -> String {
        let out = self.run(&["content", self.root().to_str().unwrap(), "--limit", "50"]);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "content failed:\n{text}");
        text
    }

    /// Start the daemon. `content_interval` is seconds between automatic content
    /// passes; zero turns them off, which is what the test that drives `content`
    /// itself needs — two writers on one Tantivy index is a lock, not a queue.
    fn serve(&mut self, content_interval: u64) {
        // Kept, not discarded: when the daemon does not come up, its own words
        // are the only evidence — a Windows-only failure in the change log
        // surfaced here as "daemon did not come up" and cost an hour of reading
        // code that was not at fault.
        let out = fs::File::create(self.base.join("daemon.out")).unwrap();
        let err = fs::File::create(self.base.join("daemon.err")).unwrap();
        let child = Command::new(BIN)
            .args(["serve", self.root().to_str().unwrap()])
            .arg("--db")
            .arg(self.db())
            // A one-second save interval is what lets the test wait for the
            // snapshot instead of sleeping for the default five minutes, and
            // one change has to be enough: the production gate (512 changes)
            // exists to stop the daemon writing, which is the opposite of what
            // this test needs.
            .args(["--save-interval", "1", "--save-min-changes", "1"])
            .args(["--idle-exit", "120"])
            .args(["--content-interval", &content_interval.to_string()])
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("cannot start the daemon");
        self.daemon = Some(child);

        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if fastfind_app::ipc::probe(&fastfind_app::ipc::endpoint(&self.db())).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("daemon did not come up:\n{}", self.daemon_said());
    }

    /// The volume's content directory: `db/<volume>/content-index`, where the
    /// volume name is derived from the root and so is not a constant.
    fn content_dir(&self) -> Option<PathBuf> {
        for ent in fs::read_dir(self.db()).ok()?.flatten() {
            let c = ent.path().join("content-index");
            if c.is_dir() {
                return Some(c);
            }
        }
        None
    }

    /// What the last content pass recorded, as `doctor` reads it.
    fn pass_file(&self) -> String {
        self.content_dir()
            .map(|d| fs::read_to_string(d.join("content-last-pass")).unwrap_or_default())
            .unwrap_or_default()
    }

    /// Everything the daemon printed, for a failure message.
    fn daemon_said(&self) -> String {
        let mut said = String::new();
        for name in ["daemon.out", "daemon.err"] {
            let path = self.base.join(name);
            let text = fs::read_to_string(&path).unwrap_or_default();
            if !text.trim().is_empty() {
                said.push_str(&format!("\n--- {name} ---\n{text}"));
            }
        }
        // The content pass runs as a child, so its own words are in neither of
        // the files above. Both the work list it was given and its output are
        // kept in the volume directory: without them a failure here reads as
        // "the daemon did nothing", which is a guess, not an observation.
        if let Ok(rd) = fs::read_dir(self.db()) {
            for ent in rd.flatten() {
                // The follower's list and log sit beside the content directory;
                // the status files it and `content` write sit inside it.
                for (sub, name) in [
                    ("", "content-pending.txt"),
                    ("", "content-pass.log"),
                    ("content-index", "content-last-pass"),
                    ("content-index", "content-follow-problem"),
                ] {
                    let path = ent.path().join(sub).join(name);
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    if !text.trim().is_empty() {
                        said.push_str(&format!("\n--- {name} ---\n{text}"));
                    }
                }
            }
        }
        if said.is_empty() {
            said.push_str("(the daemon printed nothing)");
        }
        said
    }

    fn is_serving(&self) -> bool {
        fastfind_app::ipc::probe(&fastfind_app::ipc::endpoint(&self.db())).is_ok()
    }

    /// Stop the daemon and wait for it to be gone.
    ///
    /// `kill` alone is not enough: the second `serve` takes the volume lock, and
    /// a process that has been signalled but not reaped still holds it.
    fn stop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && self.is_serving() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until a process that starts *now* can see the change.
    ///
    /// Not "until the daemon has saved": since the change log, a save is not
    /// what makes a change durable, and waiting for one would be waiting for
    /// something the product deliberately stopped doing on every batch.
    fn wait_until_a_fresh_process_sees_it(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let out = self.run(&["search", needle, "--no-daemon"]);
            if String::from_utf8_lossy(&out.stdout).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{needle} never reached a fresh process");
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // SIGKILL skips the daemon's own `unlink`, and the socket file outlives
        // the process. One per run is how `/tmp` reached 111 of them.
        let _ = fs::remove_file(fastfind_app::ipc::endpoint(&self.db()));
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// E2 and E3 together, which is how they are experienced: the daemon is up, a
/// document is added, and the *same* daemon answers for it without a restart.
#[test]
fn a_running_daemon_neither_blocks_content_nor_misses_what_it_adds() {
    let mut s = Sandbox::new("while-serving");
    s.index();
    assert!(s.content().contains("1 indexed"));

    s.serve(0);
    fs::write(
        s.root().join("docs").join("airship.txt"),
        b"a zeppelin over the harbour\n",
    )
    .unwrap();
    s.wait_until_a_fresh_process_sees_it("airship");

    // E2: this used to be `LockBusy` in 0.21 s, having indexed nothing.
    let out = s.content();
    assert!(
        out.contains("1 indexed"),
        "the daemon's writer lock is still in the way:\n{out}"
    );

    // E3: same process, no restart, and the hit has to come from the content
    // engine — the file name does not contain the query.
    let out = s.run(&["search", "zeppelin", "--mode", "combined", "--json"]);
    let body = String::from_utf8_lossy(&out.stdout);
    assert!(
        body.contains("airship.txt"),
        "the daemon answered from the segments it opened with:\n{body}"
    );
    assert!(
        body.contains("\"content\""),
        "the hit should be a content hit, not a name match:\n{body}"
    );
    assert!(s.is_serving(), "the daemon died during the test");
}

/// The content index follows the filesystem on its own.
///
/// Without this, `content` is a command somebody has to remember: a note written
/// today is invisible to `--mode content` until the next manual run, while its
/// *name* is findable immediately — which reads as "content search is broken"
/// rather than "content search is old". The daemon cannot write the index (it
/// holds it read-only, which is what lets `content` run at all), so it hands the
/// changed paths to a child process.
///
/// The interval is one second here because the default is thirty and this test
/// would otherwise take a minute; the flag exists for exactly that reason.
#[test]
fn a_daemon_keeps_the_content_index_current_on_its_own() {
    let mut s = Sandbox::new("content-follows");
    s.index();
    assert!(s.content().contains("1 indexed"));

    s.serve(1);
    fs::write(
        s.root().join("docs").join("airship.txt"),
        b"a zeppelin over the harbour\n",
    )
    .unwrap();

    // The name first, and separately. Both failures look the same from the
    // outside — "no hit, ever" — but they are different bugs in different
    // processes: a daemon that never learned the file exists has a watcher
    // problem, and a daemon that knows the name but not the words has a content
    // problem. A single 25-second wait for the end result cannot tell them
    // apart, and the Windows failure that prompted this did exactly that.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let out = s.run(&["search", "airship", "--json"]);
        if String::from_utf8_lossy(&out.stdout).contains("airship.txt") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let named = s.run(&["search", "airship", "--json"]);
    assert!(
        String::from_utf8_lossy(&named.stdout).contains("airship.txt"),
        "the daemon never learned the file exists, so nothing can be indexed:\n{}\n{}",
        String::from_utf8_lossy(&named.stdout),
        s.daemon_said()
    );

    // Nothing else touches `content`: the only writer is the one the daemon
    // started. The name does not contain the word, so a hit can only be a
    // content hit.
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut body = String::new();
    while Instant::now() < deadline {
        let out = s.run(&["search", "zeppelin", "--mode", "combined", "--json"]);
        body = String::from_utf8_lossy(&out.stdout).into_owned();
        if body.contains("airship.txt") {
            assert!(
                body.contains("\"content\""),
                "the hit should be a content hit:\n{body}"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!(
        "the content index never caught up:\n{body}\n{}",
        s.daemon_said()
    );
}

/// The pass the daemon starts records itself, where `doctor` looks.
///
/// `doctor` could say where the content index lived but not whether it was
/// current: the counts were in the daemon's memory and the only trace of a pass
/// was a log nothing pointed at. The pass now writes `content-last-pass`, and
/// the process that writes it is `content` — the same binary either way, which
/// is exactly why this has to be tested through the daemon rather than by
/// calling `content` and reading the file back.
///
/// The manual pass first is the control: without it, a file left over from a
/// previous run would satisfy the assertion.
#[test]
fn a_pass_the_daemon_started_records_itself_where_doctor_reads() {
    let mut s = Sandbox::new("pass-record");
    s.index();
    assert!(s.content().contains("1 indexed"));
    assert!(
        s.pass_file().contains("trigger manual"),
        "a hand-run pass should say so:\n{}",
        s.pass_file()
    );

    s.serve(1);
    fs::write(
        s.root().join("docs").join("balloon.txt"),
        b"a zeppelin over the harbour\n",
    )
    .unwrap();

    // Wait for the bookkeeping, not for a search hit: whether the words land in
    // Tantivy is the other test's question. This one is about whether the
    // number `doctor` prints comes from the process that did the work.
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if s.pass_file().contains("trigger work-list") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let pass = s.pass_file();
    assert!(
        pass.contains("trigger work-list"),
        "the daemon's own pass never recorded itself:\n{pass}\n{}",
        s.daemon_said()
    );

    let out = s.run(&["doctor"]);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        said.contains("last pass") && said.contains("trigger work-list"),
        "doctor does not report the pass:\n{said}"
    );
    // And it reports the counts from the state table, which is what answers
    // "how much is in there".
    assert!(
        said.contains("indexed ·") && said.contains("pending"),
        "doctor does not report the counts:\n{said}"
    );
}

/// A change made while the daemon was down is still a change.
///
/// The content index has no journal of its own. It learns about a file only
/// when the live watcher hands it a batch, and nothing was watching during the
/// downtime — the live stream starts at *now*, so an edit made before it exists
/// is invisible to it. The name index caught up: FSEvents replay, `catch_up` and
/// the USN journal all produce `Change`s. Those `Change`s were counted and
/// applied and then forgotten, because `ContentFollower` is created afterwards
/// with an empty queue.
///
/// The failure is easy to miss because it is not stable: if the watcher happens
/// to deliver the same edit as well, the file gets indexed anyway and the test
/// passes for the wrong reason. So the daemon is stopped first, and the edit is
/// made with nothing running.
#[test]
fn a_change_made_while_the_daemon_was_down_reaches_the_content_index() {
    let mut s = Sandbox::new("downtime");
    s.index();
    assert!(s.content().contains("1 indexed"));

    // One daemon, stopped again. Without this the checkpoint has no journal
    // marker, the next start falls back to a pruned walk, and the change would
    // still be found — the seed is what is under test, not the strategy.
    s.serve(1);
    s.stop();
    assert!(!s.is_serving(), "the daemon is still answering");

    fs::write(
        s.root().join("docs").join("notes.txt"),
        b"a zeppelin over the harbour\n",
    )
    .unwrap();

    s.serve(1);

    // No `content` call anywhere below. The only writer is the daemon's own
    // follower, and the only thing that can tell it about this edit is the
    // catch-up's work list.
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut body = String::new();
    while Instant::now() < deadline {
        let out = s.run(&["search", "zeppelin", "--mode", "fulltext", "--json"]);
        body = String::from_utf8_lossy(&out.stdout).into_owned();
        if body.contains("notes.txt") {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!(
        "an edit made while the daemon was down never reached the content \
         index:\n{body}\n{}",
        s.daemon_said()
    );
}
