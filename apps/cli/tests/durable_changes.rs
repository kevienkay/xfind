//! What the daemon writes when nothing much changed.
//!
//! Before this, every save rewrote `snapshot.bin` — 296 MB at 3M nodes — to
//! record whatever had changed since the last one. Twenty changed nodes cost
//! three 296 MB writes in twenty-one seconds. The change log turns that into an
//! append whose size follows the number of changes, and a rewrite only when the
//! log is long enough that replaying it at startup would cost more than the
//! rewrite.
//!
//! These tests drive the real binary and read the real files, because the
//! property being claimed is about bytes on disk. A test that asked the daemon
//! whether it had saved would be asking the same question the daemon answers
//! from memory.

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
        let base = std::env::temp_dir().join(format!("ff-dur-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("docs")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        fs::write(base.join("tree").join("docs").join("seed.txt"), b"seed").unwrap();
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

    /// Start the daemon with the given gate overrides and wait until it answers.
    fn serve(&mut self, extra: &[&str]) {
        // Kept rather than discarded: a daemon that exits before binding says
        // why on stderr, and without that the failure is only "did not come up".
        let out = fs::File::create(self.base.join("daemon.out")).unwrap();
        let err = fs::File::create(self.base.join("daemon.err")).unwrap();
        let child = Command::new(BIN)
            .args(["serve", self.root().to_str().unwrap()])
            .arg("--db")
            .arg(self.db())
            .args(extra)
            .args(["--idle-exit", "120"])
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

    /// Everything the daemon printed, for a failure message.
    fn daemon_said(&self) -> String {
        let mut said = String::new();
        for name in ["daemon.out", "daemon.err"] {
            let text = fs::read_to_string(self.base.join(name)).unwrap_or_default();
            if !text.trim().is_empty() {
                said.push_str(&format!("\n--- {name} ---\n{text}"));
            }
        }
        if said.is_empty() {
            said.push_str("(the daemon printed nothing)");
        }
        said
    }

    fn native_file(&self, name: &str) -> PathBuf {
        for entry in fs::read_dir(self.db()).unwrap() {
            let p = entry.unwrap().path().join("native-index").join(name);
            if p.exists() {
                return p;
            }
        }
        panic!("no {name} under {}", self.db().display());
    }

    /// The file has to be visible to a process that starts now: the daemon's
    /// memory is not the claim under test.
    fn wait_until_a_fresh_process_sees_it(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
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
        // SIGKILL skips the daemon's own `unlink`; without this every run
        // leaves a socket file in `/tmp` for `doctor` to count.
        let _ = fs::remove_file(fastfind_app::ipc::endpoint(&self.db()));
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// The headline number: 1,000 new files must not cost a 7 KB-index rewrite,
/// let alone a 296 MB one. What they cost is a log that grows with them.
#[test]
fn a_thousand_changes_are_written_as_changes_not_as_the_whole_index() {
    let mut s = Sandbox::new("thousand");
    s.index();
    let snap = s.native_file("snapshot.bin");
    let before = fs::metadata(&snap).unwrap().modified().unwrap();

    s.serve(&[]);
    for i in 0..1000 {
        fs::write(
            s.root().join("docs").join(format!("bulk{i:04}.txt")),
            b"hello",
        )
        .unwrap();
    }
    s.wait_until_a_fresh_process_sees_it("bulk0999");

    let delta = s.native_file("delta.bin");
    let written = fs::metadata(&delta).unwrap().len();
    assert!(written > 0, "the log should hold the changes");
    assert!(
        written < 1 << 20,
        "1,000 changes wrote {written} bytes; the point is that this is not the index"
    );
    let after = fs::metadata(&snap).unwrap().modified().unwrap();
    assert_eq!(
        before, after,
        "the baseline was rewritten for changes the log can carry"
    );
}

/// The other half: the log is not allowed to grow forever. With the gate forced
/// open, a save must happen and the log must be empty afterwards — an empty log
/// next to a rewritten baseline is the only state where neither copy is needed.
#[test]
fn the_log_is_emptied_once_the_baseline_carries_it() {
    let mut s = Sandbox::new("rewrite");
    s.index();
    let snap = s.native_file("snapshot.bin");
    let before = fs::metadata(&snap).unwrap().modified().unwrap();

    s.serve(&["--save-interval", "1", "--save-min-changes", "1"]);
    fs::write(s.root().join("docs").join("forced.txt"), b"hello").unwrap();
    s.wait_until_a_fresh_process_sees_it("forced");

    // Both facts together, polled: a save that renames the baseline and then
    // fails to truncate the log would leave the changes replayed twice — which
    // is harmless — but a log that is empty before the baseline moved would
    // lose them, and that is what this waits against.
    let delta = s.native_file("delta.bin");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let log_len = fs::metadata(&delta).unwrap().len();
        let moved = fs::metadata(&snap).unwrap().modified().unwrap() != before;
        if log_len <= 8 && moved {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "after 30 s: log {log_len} bytes, baseline moved: {moved}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    s.wait_until_a_fresh_process_sees_it("forced");
}

/// A daemon killed with SIGKILL cannot flush anything. Whatever it had applied
/// has to survive anyway, because the log was written before the kill — and
/// what survives has to be a consistent index, not just a file that loads.
#[test]
fn a_killed_daemon_leaves_a_usable_index() {
    let mut s = Sandbox::new("killed");
    s.index();
    s.serve(&[]);
    fs::write(s.root().join("docs").join("orphan.txt"), b"hello").unwrap();
    s.wait_until_a_fresh_process_sees_it("orphan");

    let mut child = s.daemon.take().unwrap();
    let _ = child.kill();
    let _ = child.wait();

    s.wait_until_a_fresh_process_sees_it("orphan");
    let out = s.run(&["verify"]);
    assert!(
        out.status.success(),
        "the index did not survive the kill:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A file that only the log knows about has to be indexable from a work list.
///
/// `content` used to rebuild the whole layout whenever the log was non-empty,
/// because a directory's slice is a contiguous range in DFS order and a node
/// inserted after the last rebuild sits outside every range. That is true of a
/// **directory**. A file's slice is the file (`subtree_end` answers `n + 1` for
/// anything that is not a directory), so the pass the daemon runs every thirty
/// seconds was paying 2.09 s at 3M nodes for an invariant it never touched:
/// 2.26 s of work to do 27 ms of indexing.
///
/// This is the case the rebuild was protecting, kept as the guard on the fix.
/// `late.txt` exists only as a record in `delta.bin`, so its node is at the end
/// of the table, outside `docs`'s range.
#[test]
fn a_file_only_the_log_knows_about_is_indexable_from_a_work_list() {
    let mut s = Sandbox::new("worklist");
    s.index();
    // The default gate is 300 s, so nothing is saved and the record stays in the
    // log — which is the state a later process reads.
    s.serve(&[]);
    let late = s.root().join("docs").join("late.txt");
    fs::write(&late, b"a zeppelin over the harbour\n").unwrap();
    s.wait_until_a_fresh_process_sees_it("late");

    // Killed, not stopped: the log is the claim, not the daemon's memory.
    let mut child = s.daemon.take().unwrap();
    let _ = child.kill();
    let _ = child.wait();

    let list = s.base.join("work.txt");
    fs::write(&list, format!("{}\n", late.display())).unwrap();
    let out = s.run(&["content", "--from", list.to_str().unwrap()]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "content failed:\n{said}");
    assert!(
        said.contains("1 indexed"),
        "the work list did not index the file:\n{said}"
    );
    // The other half of the fix, and the reason this test can tell the two paths
    // apart: a work list of files must not rebuild the layout. Without this the
    // assertion above would pass on the slow path too.
    assert!(
        !said.contains("rebuilt the index layout"),
        "a work list of files rebuilt the layout:\n{said}"
    );

    let out = s.run(&["search", "zeppelin", "--mode", "fulltext", "--json"]);
    let body = String::from_utf8_lossy(&out.stdout);
    assert!(
        body.contains("late.txt"),
        "the content index does not have it:\n{body}"
    );
}

/// The other side of the same decision: a **directory** still needs the layout,
/// so this target must still see a file that only the log knows about.
///
/// Without this half, "don't rebuild" could be made to pass by never rebuilding
/// at all — which would silently skip every file created since the last save.
#[test]
fn a_directory_target_still_covers_what_only_the_log_knows() {
    let mut s = Sandbox::new("dirtarget");
    s.index();
    s.serve(&[]);
    let late = s.root().join("docs").join("late.txt");
    fs::write(&late, b"a zeppelin over the harbour\n").unwrap();
    s.wait_until_a_fresh_process_sees_it("late");

    let mut child = s.daemon.take().unwrap();
    let _ = child.kill();
    let _ = child.wait();

    let out = s.run(&["content", s.root().join("docs").to_str().unwrap()]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "content failed:\n{said}");
    // `seed.txt` and `late.txt`, and `late.txt` is the one the layout had to
    // account for: its node is past the range `docs` had before the rebuild.
    assert!(
        said.contains("2 indexed"),
        "the directory target missed the file the log knows about:\n{said}"
    );
    // And it got there by rebuilding, which is the branch that makes the slice
    // cover a node the layout had never seen.
    assert!(
        said.contains("rebuilt the index layout"),
        "a directory target did not rebuild the layout:\n{said}"
    );
}

/// A layout change has to reach the baseline, gate or no gate.
///
/// `Mutator::finish` rebuilds in three cases: a directory changed parents, the
/// tombstones passed a quarter of the table, or the delta outgrew it. All three
/// set the same `rebuilt` flag, and all three mean the same thing for a reader —
/// the log's records no longer describe a state the layout can represent, so
/// every process that starts afterwards pays the rebuild again. This machine had
/// 24,839 records and a baseline from twelve hours earlier, so every cold start
/// was 2.3 s instead of 0.17 s.
///
/// The gate exists to stop 296 MB writes for ordinary changes, which the log
/// carries at a few hundred bytes each. A rebuild is not an ordinary change, so
/// the baseline has to be published immediately.
///
/// The trigger here is the tombstone branch, not a directory move: moving a
/// directory turned out to depend on *which* events the OS delivers (FSEvents
/// reported the old path and not the new one when this file ran with six other
/// daemons), which made the test pass alone and fail in the suite. Deleting
/// files produces the same flag and no such ambiguity.
#[test]
fn a_layout_change_is_published_even_with_the_save_gate_shut() {
    let mut s = Sandbox::new("layout");
    for i in 0..8 {
        fs::write(s.root().join("docs").join(format!("f{i}.txt")), b"hello").unwrap();
    }
    s.index();
    let snap = s.native_file("snapshot.bin");
    let before = fs::metadata(&snap).unwrap().modified().unwrap();

    // The gate cannot open on its own: no interval, and a change count nothing
    // reaches. Only a rebuild may trigger the save.
    s.serve(&["--save-interval", "3600", "--save-min-changes", "1000000"]);
    assert!(
        fastfind_app::ipc::query(&s.db(), &fastfind_app::ipc::Request::new("f7"))
            .unwrap()
            .mapped_bytes
            > 0
    );

    // Eleven nodes, six of them tombstoned: `tombs * 4 > n`, so `finish`
    // compacts. Each removal is its own batch, so the last one is the one that
    // crosses the line.
    for i in 0..6 {
        fs::remove_file(s.root().join("docs").join(format!("f{i}.txt"))).unwrap();
        std::thread::sleep(Duration::from_millis(150));
    }

    let delta = s.native_file("delta.bin");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if fs::metadata(&snap).unwrap().modified().unwrap() != before {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "after 30 s: the baseline never moved, log {} bytes — a rebuild stayed \
             in the log, where every reader pays for it again\n{}",
            fs::metadata(&delta).unwrap().len(),
            s.daemon_said()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // And the published baseline is the one that describes the deletions.
    assert!(
        fastfind_app::ipc::query(&s.db(), &fastfind_app::ipc::Request::new("f7"))
            .unwrap()
            .mapped_bytes
            > 0,
        "a rebuild lost the default mmap storage"
    );
    let out = s.run(&["search", "f7", "--no-daemon"]);
    let body = String::from_utf8_lossy(&out.stdout);
    assert!(
        body.contains("f7.txt"),
        "the baseline lost a survivor:\n{body}"
    );
    let out = s.run(&["search", "f0", "--no-daemon"]);
    let body = String::from_utf8_lossy(&out.stdout);
    assert!(
        !body.contains("f0.txt"),
        "the baseline kept a tombstone:\n{body}"
    );
}

#[test]
fn default_mmap_is_independent_of_the_snapshot_path() {
    let mut s = Sandbox::new("mmap-default");
    s.index();
    s.serve(&[]);
    let req = fastfind_app::ipc::Request::new("seed");
    let first = fastfind_app::ipc::query(&s.db(), &req).unwrap();
    assert!(first.ok);
    assert!(
        first.mapped_bytes > 0,
        "serve did not enable mmap by default"
    );
    let stats = s.run(&["stats"]);
    assert!(stats.status.success());
    assert!(String::from_utf8_lossy(&stats.stdout).contains("mapped (live)"));
    // The service maps its private backing, not this publicly writable file.
    fs::write(s.native_file("snapshot.bin"), b"rewritten in place").unwrap();
    let after = fastfind_app::ipc::query(&s.db(), &req).unwrap();
    assert_eq!(after.mapped_bytes, first.mapped_bytes);
    assert_eq!(
        after.response.unwrap().results[0].path,
        first.response.unwrap().results[0].path
    );
}

#[test]
fn serve_heap_override_still_answers_queries() {
    let mut s = Sandbox::new("heap-override");
    s.index();
    s.serve(&["--heap"]);
    let reply =
        fastfind_app::ipc::query(&s.db(), &fastfind_app::ipc::Request::new("seed")).unwrap();
    assert!(reply.ok);
    assert_eq!(reply.mapped_bytes, 0);
    assert_eq!(reply.response.unwrap().results.len(), 1);
}

/// A log that only records creations is a log that grows the index forever.
/// The removal path is the one that needs the log most: `snapshot.bin` still
/// lists the file, and only the record in front of it says it is gone.
#[test]
fn a_deletion_is_a_record_too() {
    let mut s = Sandbox::new("delete");
    s.index();
    s.serve(&[]);

    let doomed = s.root().join("docs").join("doomed.txt");
    fs::write(&doomed, b"hello").unwrap();
    s.wait_until_a_fresh_process_sees_it("doomed");

    fs::remove_file(&doomed).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let out = s.run(&["search", "doomed", "--no-daemon"]);
        if !String::from_utf8_lossy(&out.stdout).contains("doomed.txt") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the deleted file is still in the index:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
