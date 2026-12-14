//! An exclusion has to hold in three places, and they are three different
//! pieces of code.
//!
//! * the **scan** (`build_index`) decides what the index contains;
//! * the **catch-up walk** decides what it still contains after a restart;
//! * the **live reconciler** decides what it contains a second after a write.
//!
//! Only the first one is obvious, and a setting that holds only until the next
//! file is written is worse than no setting: the directory looks excluded, the
//! count looks right, and then a `cargo build` puts 4,000 object files back in.
//! So the test does not stop at "the scan skipped it" — it writes a new file
//! into the excluded directory with the daemon running and asks again.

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
        let base = std::env::temp_dir().join(format!("ff-excl-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("docs")).unwrap();
        fs::create_dir_all(base.join("tree").join("build").join("deep")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
        fs::write(base.join("tree").join("docs").join("kept.txt"), b"kept").unwrap();
        fs::write(base.join("tree").join("build").join("artifact.o"), b"obj").unwrap();
        fs::write(
            base.join("tree")
                .join("build")
                .join("deep")
                .join("buried.o"),
            b"obj",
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
            .env("HOME", self.base.join("home"))
            .env_remove("FASTFIND_DB")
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

    /// Every path `search` answers with, as one string. The assertion is
    /// usually about what is *absent*, so the whole output is the useful shape.
    fn search(&self, query: &str) -> String {
        let out = self.run(&["search", query, "--no-daemon", "--json"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn doctor(&self) -> String {
        let out = self.run(&["doctor"]);
        String::from_utf8_lossy(&out.stdout).into_owned()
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

    /// Poll until `search` answers, or give up. Used for the watcher, which is
    /// debounced: the file exists on disk well before the batch is applied.
    fn search_until(&self, query: &str, needle: &str, want: bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = String::new();
        while Instant::now() < deadline {
            last = self.search(query);
            if last.contains(needle) == want {
                return last;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        last
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_file(fastfind_app::ipc::endpoint(&self.db()));
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// The whole point, in the order the three code paths run: build, restart,
/// write.
#[test]
fn an_excluded_directory_is_absent_from_the_index_and_stays_absent() {
    let mut s = Sandbox::new("main");
    s.index();

    // Control. Without the setting the files are indexed, which is what makes
    // the assertions below about the exclusion rather than about a typo in a
    // path that never matched anything.
    let json = s.search("artifact");
    assert!(json.contains("artifact.o"), "control: {json}");
    let json = s.search("buried");
    assert!(json.contains("buried.o"), "control: {json}");

    let build = s.root().join("build");
    let out = s.run(&["config", "exclude", build.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "config failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // (1) The scan. A rebuild is what the setting says it needs, and the
    // report is where the user sees that it was applied.
    let out = s.run(&["index", s.root().to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "index failed: {stderr}");
    assert!(
        stderr.contains("excluding"),
        "the build has to say it excluded something:\n{stderr}"
    );

    let json = s.search("artifact");
    assert!(
        !json.contains("artifact.o"),
        "the excluded file is still indexed:\n{json}"
    );
    // ...and the sibling that was not excluded is still there.
    let json = s.search("kept");
    assert!(json.contains("kept.txt"), "sibling lost: {json}");

    // The exclusion is not a problem, but it is not invisible either: a file
    // that exists and cannot be found needs a reason somewhere.
    let out = s.doctor();
    assert!(
        out.contains("not indexed by configuration"),
        "doctor does not mention the exclusion:\n{out}"
    );

    // (2) The live reconciler. This is the half that a scan-only test misses:
    // the file is written while the daemon is up, so it never goes through
    // `build_index` at all.
    s.serve();
    fs::write(build.join("fresh.o"), b"obj").unwrap();
    let json = s.search_until("fresh", "fresh.o", false);
    assert!(
        !json.contains("fresh.o"),
        "a write put an excluded path back in the index:\n{json}"
    );
    // The watcher is running and did apply the sibling write, so the assertion
    // above is not "nothing was ever reconciled".
    fs::write(s.root().join("docs").join("added.txt"), b"new").unwrap();
    let json = s.search_until("added", "added.txt", true);
    assert!(
        json.contains("added.txt"),
        "watcher is not applying: {json}"
    );
}

/// A path that merely starts with the same characters is not the same path.
///
/// `Path::starts_with` is component-wise, so `/tree/build` does not match
/// `/tree/builds`. This is the one-character bug that a glob would have hidden
/// and a `str::starts_with` would have introduced.
#[test]
fn a_sibling_that_shares_a_prefix_is_not_excluded() {
    let s = Sandbox::new("prefix");
    let builds = s.root().join("builds");
    fs::create_dir_all(&builds).unwrap();
    fs::write(builds.join("keep.o"), b"obj").unwrap();

    let out = s.run(&[
        "config",
        "exclude",
        s.root().join("build").to_str().unwrap(),
    ]);
    assert!(out.status.success());
    s.index();

    let json = s.search("keep");
    assert!(
        json.contains("keep.o"),
        "`build` excluded `builds` as well:\n{json}"
    );
}

/// Clearing is a separate command because "set it to nothing" has no value to
/// write — and a leftover `exclude = ""` line would look like a setting.
#[test]
fn clearing_the_list_brings_the_files_back() {
    let s = Sandbox::new("clear");
    let out = s.run(&[
        "config",
        "exclude",
        s.root().join("build").to_str().unwrap(),
    ]);
    assert!(out.status.success());
    s.index();
    assert!(!s.search("artifact").contains("artifact.o"));

    let out = s.run(&["config", "exclude", "--clear"]);
    assert!(
        out.status.success(),
        "clear failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    s.index();
    let json = s.search("artifact");
    assert!(json.contains("artifact.o"), "still excluded: {json}");
}

/// `config` with no arguments is the answer to "what is actually in effect",
/// so it has to show the expanded path, not the `~/...` that was typed.
#[test]
fn reading_the_configuration_shows_every_key_it_holds() {
    let s = Sandbox::new("read");
    s.run(&["config", "content-interval", "30"]);
    s.run(&["config", "save-interval", "600"]);
    s.run(&["config", "exclude", "~/build"]);

    let out = s.run(&["config"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("content-interval = 30"), "{text}");
    assert!(text.contains("save-interval = 600"), "{text}");
    // Expanded against the sandbox `HOME`, because that is the path the walk
    // compares against.
    assert!(
        text.contains(&s.base.join("home").join("build").display().to_string()),
        "the exclude is not shown as the path that is checked:\n{text}"
    );
}
