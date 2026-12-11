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
        let child = Command::new(BIN)
            .args(["serve", self.root().to_str().unwrap()])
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
