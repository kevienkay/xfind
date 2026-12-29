//! `fastfind doctor` has one job: say what is true, not what was configured.
//!
//! The bug it exists for: `fastfind login status` printed `on` for four days on
//! a machine where launchd had never taken the job, nothing was serving the
//! index, and no window existed. Every word of that sentence was a file check.
//! The commands that could have contradicted it were four other commands.
//!
//! So these tests ask the two questions that were unanswerable before: does it
//! notice an install that cannot work, and does it stop complaining once one
//! does? `HOME` is redirected into the sandbox because the login check reads a
//! real file in a real home, and a test that depends on the developer's login
//! items is a test that fails for reasons that have nothing to do with this
//! code.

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
        let base = std::env::temp_dir().join(format!("ff-doctor-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("docs")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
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
            .env("HOME", self.base.join("home"))
            .env_remove("FASTFIND_DB")
            .output()
            .expect("cannot run fastfind")
    }

    fn doctor(&self) -> (String, i32) {
        let out = self.run(&["doctor"]);
        (
            String::from_utf8_lossy(&out.stdout).to_string(),
            out.status.code().unwrap_or(-1),
        )
    }

    fn index(&self) {
        let out = self.run(&["index", self.root().to_str().unwrap()]);
        assert!(
            out.status.success(),
            "index failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn serve(&mut self) {
        self.serve_roots(false);
    }

    fn serve_roots(&mut self, all: bool) {
        let mut cmd = Command::new(BIN);
        cmd.arg("serve");
        if !all {
            cmd.arg(self.root());
        }
        let child = cmd
            .arg("--db")
            .arg(self.db())
            .args(["--idle-exit", "60"])
            .env("HOME", self.base.join("home"))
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

/// The state this machine was actually in for four days: nothing built,
/// nothing serving, nothing running, and no login entry.
#[test]
fn an_install_that_cannot_work_is_reported_as_broken() {
    let s = Sandbox::new("empty");
    let (out, code) = s.doctor();

    assert_eq!(code, 1, "a broken install must not exit 0:\n{out}");
    assert!(out.contains("index    unusable"), "{out}");
    assert!(out.contains("daemon   down"), "{out}");
    assert!(out.contains("window   not running"), "{out}");
    // `HOME` points at an empty directory, so there is no plist to find.
    assert!(out.contains("login    off"), "{out}");
    // The count, not just the word: "4 problems" is the part a script reads.
    assert!(out.contains("4 problems"), "{out}");
}

/// The same install after the two steps the messages name. Only the login entry
/// is still missing, and that is one problem, not four.
#[test]
fn building_the_index_and_starting_the_daemon_clears_two_of_them() {
    let mut s = Sandbox::new("serving");
    s.index();
    s.serve();
    let (out, code) = s.doctor();

    assert_eq!(code, 1, "the login entry is still missing:\n{out}");
    assert!(!out.contains("index    unusable"), "{out}");
    assert!(out.contains("daemon   up"), "{out}");
    assert!(out.contains("nodes"), "{out}");
    // The window is still not up: the daemon answering is not the hotkey
    // working, and conflating the two is what made `login status` useless.
    assert!(out.contains("window   not running"), "{out}");
    assert!(out.contains("2 problems"), "{out}");
}

/// A leftover socket is reported but is not a problem: nothing is broken, and
/// an exit code that stays 1 until someone deletes a file in `/tmp` is an exit
/// code nobody can use in a script.
///
/// The counting itself is a unit test in `ipc`, against a directory it owns.
/// Counting the machine's real `/tmp` here would make this test depend on
/// everything else running on the machine at the same moment.
#[test]
fn leftover_sockets_are_reported_but_never_fail_the_check() {
    let s = Sandbox::new("tmp");
    s.index();
    let (out, _) = s.doctor();
    assert!(
        out.contains("tmp      ")
            && (out.contains("leftover socket")
                || out.contains("nothing left over")
                // Windows: a pipe is a name in `\\.\pipe\`, so there is no
                // directory to accumulate anything in.
                || out.contains("nothing accumulates")),
        "the tmp line has to say one thing or the other:\n{out}"
    );
}

/// An index of a disk that is no longer there still answers, and every path it
/// answers with is unopenable.
///
/// The rows are not wrong — the files existed when the index was built, and an
/// unplugged disk does not make them imaginary. What was wrong is that nothing
/// said so: `search` printed paths exactly like the ones that work, and
/// `doctor` said `all checks passed` about an index half of which was gone.
///
/// The root is *moved* rather than emptied, so the snapshot stays valid and the
/// rows stay in it — which is what an unplugged volume looks like from here.
#[test]
fn a_volume_that_is_gone_is_named_by_search_and_by_doctor() {
    let s = Sandbox::new("gone");
    s.index();

    // Control: while the tree is there, nothing claims otherwise.
    let out = s.run(&["search", "seed", "--no-daemon", "--json"]);
    let json = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(json.contains("seed.txt"), "{json}");
    assert!(!json.contains("volume_missing"), "{json}");
    let (before, _) = s.doctor();
    assert!(!before.contains("not mounted"), "{before}");

    let moved = s.root().with_extension("unplugged");
    fs::rename(s.root(), &moved).unwrap();

    let out = s.run(&["search", "seed", "--no-daemon", "--json"]);
    let json = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        json.contains("volume_missing"),
        "a row nobody can open is not marked:\n{json}"
    );
    let out = s.run(&["search", "seed", "--no-daemon"]);
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        text.contains("on a volume that is not mounted"),
        "the note that explains it is missing:\n{text}"
    );

    let (after, _) = s.doctor();
    assert!(
        after.contains("is indexed but not mounted"),
        "doctor does not name the volume:\n{after}"
    );

    fs::rename(&moved, s.root()).unwrap();
}

/// The scan's `skipped N (unreadable)` was printed once and forgotten, so the
/// only moment anyone could learn that a directory had been dropped was while
/// watching the scan run. Days later the symptom is "some of my files are not
/// searchable", and by then the number that explains it is gone.
///
/// The count is the assertion, not the wording: the same install is checked
/// before and after the unreadable directory exists, so this fails if the line
/// is printed but does not count as a problem — which is the difference between
/// a note and a check.
///
/// Unix only: the trigger is a directory this process cannot read, and Windows
/// has no `chmod`. `denied` is also what makes the macOS hint fire, and that
/// hint is the actionable half.
#[cfg(unix)]
#[test]
fn a_directory_the_scan_could_not_read_is_still_visible_days_later() {
    use std::os::unix::fs::PermissionsExt;

    fn problems(out: &str) -> usize {
        // The last line is "all checks passed" or "N problem(s)".
        out.lines()
            .last()
            .and_then(|l| l.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }

    let s = Sandbox::new("denied");
    s.index();
    let (before, _) = s.doctor();
    assert!(
        !before.contains("unreadable when this index was built"),
        "nothing was unreadable yet:\n{before}"
    );

    let locked = s.root().join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("inside.txt"), b"hidden").unwrap();
    // 000, not 700: the walk must be refused, and the test runs as the owner.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let indexed = s.run(&["index", s.root().to_str().unwrap()]);
    // Restored before any assertion: a panic here would leave a 000 directory
    // in the temp dir, and the sandbox's own cleanup would fail on it.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        indexed.status.success(),
        "an unreadable directory is a hole, not a failed index: {}",
        String::from_utf8_lossy(&indexed.stderr)
    );

    let (after, code) = s.doctor();
    assert!(
        after.contains("1 path(s) unreadable when this index was built (1 denied)"),
        "doctor does not report what the scan dropped:\n{after}"
    );
    assert_eq!(
        problems(&after),
        problems(&before) + 1,
        "an index with a hole in it is one more problem than one without:\n{before}\n---\n{after}"
    );
    assert_eq!(code, 1, "{after}");
}

#[test]
fn cached_volume_survives_startup_and_resumes_watching_on_return() {
    use fastfind_app::ipc::{query, Request};
    let mut s = Sandbox::new("reconnect");
    s.index();
    let other = s.base.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("online.txt"), b"here").unwrap();
    assert!(s.run(&["index", other.to_str().unwrap()]).status.success());
    let detached = s.base.join("detached");
    fs::rename(s.root(), &detached).unwrap();
    s.serve_roots(true);
    // Query the daemon directly. Falling back to a CLI search on disk
    // would hide both a failed startup and a lost watch registration.
    let has = |name: &str, missing: bool| {
        query(&s.db(), &Request::new(name))
            .unwrap()
            .response
            .unwrap()
            .results
            .iter()
            .any(|r| r.name == name && r.volume_missing == missing)
    };
    let wait_for = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !has(name, false) {
            assert!(Instant::now() < deadline, "{name} never reached the daemon");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    assert!(has("seed.txt", true));
    assert!(has("online.txt", false));
    fs::remove_file(detached.join("docs/seed.txt")).unwrap();
    fs::write(detached.join("offline-edit.txt"), b"one").unwrap();
    fs::rename(&detached, s.root()).unwrap();
    wait_for("offline-edit.txt");
    assert!(!has("seed.txt", false));
    fs::write(s.root().join("live-edit.txt"), b"two").unwrap();
    wait_for("live-edit.txt");
    assert!(has("online.txt", false));
}
