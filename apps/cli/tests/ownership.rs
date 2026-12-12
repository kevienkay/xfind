//! Who is allowed to write the index.
//!
//! The bug these exist for: `fastfind index /` used to succeed while the daemon
//! was running, and the daemon then wrote its in-memory tree back over the new
//! snapshot on the next save tick. `built_at` went B1 → B2 → B1 — a rebuild that
//! reports success and is silently undone. Since every error message in this
//! project tells the user to rebuild, that is the one failure mode that makes
//! the rest of the diagnostics untrustworthy.
//!
//! Both tests drive the real binary: the lock is taken by `cmd_serve` and by
//! `cmd_index`, and the interesting question is which process wins.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

struct Sandbox {
    base: PathBuf,
    daemon: Option<Child>,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ff-own-{tag}-{}", std::process::id()));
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

    fn index(&self) -> Output {
        let out = self.run(&["index", self.root().to_str().unwrap()]);
        assert!(
            out.status.success(),
            "index failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// `built_at` straight from the snapshot, so it is the value on disk and not
    /// something the daemon reports about itself.
    fn built_at(&self) -> i64 {
        let path = self.snapshot();
        // Retried because the daemon may be midway through replacing the file.
        // On unix the read sees either version; on Windows it can see a sharing
        // violation, and a flaky assertion about ownership is the last thing
        // this suite should be.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match fastfind_core::snapshot::load(&path) {
                Ok(s) => return s.built_at,
                Err(e) if Instant::now() >= deadline => {
                    panic!("snapshot never became readable: {e}")
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn snapshot(&self) -> PathBuf {
        for entry in fs::read_dir(self.db()).unwrap() {
            let p = entry
                .unwrap()
                .path()
                .join("native-index")
                .join("snapshot.bin");
            if p.exists() {
                return p;
            }
        }
        panic!("no snapshot under {}", self.db().display());
    }

    /// Start the daemon and wait until it is answering, not for a fixed sleep.
    fn serve(&mut self, save_every: u64) {
        let child = Command::new(BIN)
            .args(["serve", self.root().to_str().unwrap()])
            .arg("--db")
            .arg(self.db())
            .args(["--save-interval", &save_every.to_string()])
            // One changed file has to be enough to reach the disk here: this
            // test is about what the daemon writes, and the production gate
            // (512 changes) exists to stop it writing at all.
            .args(["--save-min-changes", "1"])
            .args(["--idle-exit", "60"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
        panic!("daemon did not come up");
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Poll until a process that starts now finds `needle`, ignoring the daemon.
    ///
    /// That used to mean "the daemon saved"; since the change log it means "the
    /// daemon wrote it down", which is the weaker and more useful claim.
    fn wait_for_on_disk(&self, query: &str, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let out = self.run(&["search", query, "--no-daemon"]);
            if String::from_utf8_lossy(&out.stdout).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{needle} never reached the snapshot");
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.stop();
        // `kill` is SIGKILL: the daemon never reaches its own `unlink`, and the
        // socket file it bound outlives it. One per run adds up — `doctor`
        // counted 86 of them in `/tmp` before this line existed.
        let _ = fs::remove_file(fastfind_app::ipc::endpoint(&self.db()));
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// The acceptance criterion for E1, verbatim: with the daemon running, `index`
/// must fail and say why — not print "rebuilt" and be overwritten ten seconds
/// later.
#[test]
fn a_rebuild_is_refused_while_the_daemon_holds_the_index() {
    let mut s = Sandbox::new("refuse");
    s.index();
    let before = s.built_at();
    s.serve(1);

    let out = s.run(&["index", s.root().to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(
        !out.status.success(),
        "index must fail while the daemon runs:\n{stdout}\n{stderr}"
    );
    // Not just "failed": the message has to name the process to quit. Every
    // writer here is the same binary, so the subcommand is the useful part —
    // checked as two substrings rather than one because Windows names it
    // `fastfind.exe`.
    assert!(
        stderr.contains("being written by")
            && stderr.contains("fastfind")
            && stderr.contains("serve")
            && stderr.contains("pid"),
        "the refusal must name the holder:\n{stderr}"
    );
    assert!(
        !stdout.contains("nodes"),
        "a refused rebuild must not report having built anything:\n{stdout}"
    );
    // And the snapshot on disk is untouched — the failure is not partial.
    assert_eq!(s.built_at(), before, "the refused rebuild changed the file");
}

/// The other half: once a rebuild is allowed to happen, the daemon that starts
/// afterwards must not resurrect the tree it would have loaded before it.
///
/// macOS only because it depends on the live path actually noticing a change —
/// that is what makes the daemon save, and the save is what used to write the
/// old `built_at` back. On Windows and Linux the same `LiveIndex::save` runs,
/// but the trigger is a different watcher and nothing here would be testing it.
#[cfg(target_os = "macos")]
#[test]
fn a_daemon_does_not_write_back_the_tree_it_loaded_before_a_rebuild() {
    let mut s = Sandbox::new("undo");
    s.index();
    let b1 = s.built_at();

    // Two rebuilds in the same second would compare equal, so the rebuild has to
    // land in a later second for `built_at` to distinguish them at all.
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(s.root().join("docs").join("after.txt"), b"after").unwrap();
    s.index();
    let b2 = s.built_at();
    assert!(
        b2 > b1,
        "the rebuild did not change built_at ({b1} -> {b2})"
    );

    s.serve(1);
    // A change the daemon will reconcile and then save: the save is the write
    // that used to carry the old tree.
    fs::write(s.root().join("docs").join("live.txt"), b"live").unwrap();
    s.wait_for_on_disk("live", "live.txt");

    assert_eq!(
        s.built_at(),
        b2,
        "the daemon wrote back the tree it had loaded before the rebuild"
    );
}

/// The daemon releases the claim when it exits, or the next rebuild would have
/// to reboot the machine.
#[test]
fn the_claim_is_released_when_the_daemon_exits() {
    let mut s = Sandbox::new("release");
    s.index();
    s.serve(1);
    s.stop();

    // `kill` is abrupt on purpose: a lock that needed a clean shutdown would be
    // a lock that survives a crash, which is the stale-lock problem this design
    // exists to avoid.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = s.run(&["index", s.root().to_str().unwrap()]);
        if out.status.success() {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "index still refused after the daemon exited: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Keeps `Path` in scope for the helper signatures above.
#[allow(dead_code)]
fn _unused(_: &Path) {}

/// The root's name is its absolute path, and the live path must not change it.
///
/// `reconcile_against` upserts by FRN with the name `stat_path` reports — the
/// last component — which is right for every file below the root and wrong for
/// the root itself: `walk.rs` stores the root as its absolute path, and
/// `Snapshot::path_of` rebuilds every other path from it. One batch containing
/// the root renames it, and the whole index becomes relative.
///
/// **This is a smoke test, not the reproduction.** Whether the backend delivers
/// the watched root at all is timing-dependent: CI's macOS runner delivered it
/// on start-up and failed here, while this machine does not, so this test passes
/// with and without the fix. The reproduction is
/// `reconciling_the_root_does_not_rename_it`, which feeds the root path in
/// directly. What this one adds is the end-to-end shape: a live change, a save,
/// and a path read back from the snapshot.
#[test]
fn the_root_keeps_its_name_when_the_root_itself_changes() {
    let mut s = Sandbox::new("root-name");
    s.index();
    s.serve(1);

    // A file directly in the root: the root's own mtime changes with it, so the
    // batch contains the root path as well as the file.
    fs::write(s.root().join("rootchild.txt"), b"rootchild").unwrap();
    s.wait_for_on_disk("rootchild", "rootchild.txt");

    let out = s.run(&["search", "rootchild", "--no-daemon"]);
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.contains("rootchild.txt"))
        .unwrap_or_else(|| panic!("no row for rootchild.txt:\n{text}"));
    let path = line.split_whitespace().last().expect("a path on the row");
    // A renamed root makes every path in the snapshot relative
    // ("tree/rootchild.txt"), which is the failure this is about. The absolute
    // form is not comparable across platforms — Windows stores `\\?\C:\...`
    // and macOS `/private/...` — so the assertion is on the shape.
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    assert!(
        Path::new(path).is_absolute(),
        "the snapshot's root was renamed, so the path is relative: {path}\n{text}"
    );
    assert!(path.ends_with("rootchild.txt"), "{path}");
}

/// A daemon that is asked to stop must take its socket with it.
///
/// `SIGKILL` cannot be caught — the `Drop` impl above exists for that case.
/// This is the case a user produces: closing the window, or `kill <pid>`.
/// Before the handler, the endpoint file stayed behind and `doctor` counted it
/// as a leftover for as long as `/tmp` lasted.
#[cfg(unix)]
#[test]
fn a_daemon_that_is_asked_to_stop_removes_its_socket() {
    let mut s = Sandbox::new("sigterm");
    s.index();
    s.serve(300);
    let ep = fastfind_app::ipc::endpoint(&s.db());
    assert!(ep.exists(), "the daemon should have bound its endpoint");

    let mut child = s.daemon.take().expect("the daemon is running");
    // SAFETY: `kill` on a pid we spawned and have not yet reaped.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let status = child.wait().expect("wait for the daemon");
    assert!(
        status.success(),
        "being asked to stop is a normal exit, not a failure: {status:?}"
    );
    assert!(
        !ep.exists(),
        "the socket outlived the daemon that bound it: {}",
        ep.display()
    );
}
