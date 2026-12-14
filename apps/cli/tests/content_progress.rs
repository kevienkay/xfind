//! `content --progress`, which exists so the first-run window can show a
//! fraction instead of a spinner.
//!
//! Two properties, and both are about the *shape* of what comes out rather than
//! the number in it:
//!
//! 1. Every line is `progress key=value …` on stderr, with `total` exact. A
//!    reader that has to guess the denominator cannot draw a bar.
//! 2. No carriage returns. The terminal path rewrites one row in place with
//!    `\r` every 500 files, and `\r` without `\n` never reaches a line-oriented
//!    reader — it stays in the pipe buffer and lands on the front of the next
//!    line. The two outputs cannot both be on, so `--progress` turns the
//!    chatter off. Without that, the parser in `apps/ui/src/first_run.rs` sees
//!    `500 considered · 3 indexedprogress considered=…` and reports nothing,
//!    forever, on a pass that is running perfectly.
//!
//! The cadence (first line immediately, then every 250 ms) is unit-tested in
//! `main.rs` against an injected clock; a test here would have to sleep to see
//! the second line, and a sleeping test that asserts "at least one line" passes
//! for the wrong reason.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_fastfind");

/// Enough text files that the terminal path would have printed its `\r` line
/// at least once (it fires every 500), so "no carriage return" is a property of
/// the flag and not of a pass too short to have printed one.
const FILES: usize = 620;

struct Sandbox {
    base: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("ff-cprog-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tree").join("a")).unwrap();
        fs::create_dir_all(base.join("db")).unwrap();
        for i in 0..FILES {
            fs::write(
                base.join("tree").join("a").join(format!("n{i}.md")),
                format!("the quick brown fox {i}"),
            )
            .unwrap();
        }
        // Not text: counted by the index, skipped by the survey, so a `total`
        // that counted nodes instead of text files would say 621.
        fs::write(base.join("tree").join("a").join("picture.png"), b"not text").unwrap();
        Self { base }
    }

    fn root(&self) -> PathBuf {
        self.base.join("tree")
    }

    fn db(&self) -> PathBuf {
        self.base.join("db")
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(BIN)
            .args(args)
            .arg("--db")
            .arg(self.db())
            .output()
            .expect("cannot run fastfind");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn index(&self) {
        let (code, out, err) = self.run(&["index", self.root().to_str().unwrap()]);
        assert_eq!(code, 0, "index failed:\n{out}\n{err}");
    }
}

/// `progress considered=0 indexed=0 total=620 ms=0` → the four numbers.
fn parse(line: &str) -> Option<(u64, u64, u64, u64)> {
    let rest = line.trim().strip_prefix("progress ")?;
    let mut got = [None; 4];
    for field in rest.split_whitespace() {
        let (k, v) = field.split_once('=')?;
        let n: u64 = v.parse().ok()?;
        let slot = match k {
            "considered" => 0,
            "indexed" => 1,
            "total" => 2,
            "ms" => 3,
            _ => return None,
        };
        got[slot] = Some(n);
    }
    Some((got[0]?, got[1]?, got[2]?, got[3]?))
}

#[test]
fn progress_lines_parse_and_the_total_counts_text_files() {
    let sb = Sandbox::new("total");
    sb.index();
    let (code, out, err) = sb.run(&[
        "content",
        sb.root().to_str().unwrap(),
        "--yes",
        "--progress",
    ]);
    assert_eq!(code, 0, "content failed:\n{out}\n{err}");

    let lines: Vec<&str> = err
        .lines()
        .filter(|l| l.trim_start().starts_with("progress "))
        .collect();
    assert!(!lines.is_empty(), "no progress lines in:\n{err}");

    // Every one of them, not just the first: a line that is only sometimes
    // parseable is worse than one that never is, because it makes the reader
    // look correct in a test and go blank in the window.
    for line in &lines {
        let (considered, indexed, total, _) =
            parse(line).unwrap_or_else(|| panic!("not a progress line: {line:?}"));
        assert_eq!(total, FILES as u64, "the denominator must be exact");
        assert!(indexed <= considered, "{line:?}");
    }

    // The first line is printed before the first file is read, so the window has
    // a denominator during the part that looks like a hang.
    let (considered, indexed, _, ms) = parse(lines[0]).unwrap();
    assert_eq!((considered, indexed, ms), (0, 0, 0), "{:?}", lines[0]);
}

/// The terminal's `\r` line and the machine-readable one cannot share a pipe:
/// the carriage return never ends a line, so it prefixes the next `progress …`
/// and makes it unreadable. Only one of the two may be on at a time.
#[test]
fn progress_suppresses_the_carriage_return_chatter() {
    let sb = Sandbox::new("cr");
    sb.index();

    let (code, _, quiet) = sb.run(&[
        "content",
        sb.root().to_str().unwrap(),
        "--yes",
        "--progress",
    ]);
    assert_eq!(code, 0, "{quiet}");
    assert!(
        !quiet.contains('\r'),
        "a carriage return in the machine-readable stream:\n{quiet:?}"
    );

    // And the other half: without the flag the in-place line is still there, so
    // the assertion above is about the flag and not about a pass that never
    // reached 500 files.
    let (code, _, loud) = sb.run(&["content", sb.root().to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{loud}");
    assert!(
        loud.contains("considered"),
        "the terminal line is gone:\n{loud:?}"
    );
}

/// No flag, no lines — `content` run by hand ends with a report meant to be read,
/// and progress noise in it would be noise in the thing a person is reading.
#[test]
fn without_the_flag_there_is_no_progress_line() {
    let sb = Sandbox::new("off");
    sb.index();
    let (code, out, err) = sb.run(&["content", sb.root().to_str().unwrap(), "--yes"]);
    assert_eq!(code, 0, "{out}\n{err}");
    assert!(
        !err.lines().any(|l| l.trim_start().starts_with("progress ")),
        "unexpected progress lines:\n{err}"
    );
}
