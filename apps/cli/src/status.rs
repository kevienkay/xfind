//! What the background work last did, in files a reader can open cheaply.
//!
//! The question `doctor` could not answer was "is the content index current?".
//! The numbers that answer it lived in one process's memory (`ContentFollower`)
//! and in a log nothing pointed at (`content-pass.log`), so the honest answer
//! was a path to a directory. The same was true of the scan: `skipped N
//! (unreadable)` was printed once by `index` and then forgotten, so nothing
//! could answer "did this machine lose directories to Full Disk Access?"
//! afterwards.
//!
//! Everything here is written once and read by `doctor`; none of it is a log.
//!
//! Files, and where they live:
//!
//! * `content-last-pass` — next to `content-state.bin`. Rewritten at the end of
//!   every pass, including the ones that find nothing to do. Written by
//!   `content`, which is also the child the follower spawns, so a pass started
//!   by the daemon reports itself exactly the way a hand-typed one does.
//! * `content-follow-problem` — the same directory. A latch: written by the
//!   follower when it stops (or drops paths), removed by the follower when a
//!   pass succeeds. Only the current problem is in it, and its presence means
//!   the daemon has stopped keeping the content index fresh.
//! * `scan-report` — next to `snapshot.bin`. What the last full scan saw,
//!   including what it could not read.
//!
//! Plain text rather than JSON on purpose: this crate has no serde, and a file
//! with one reader does not need a schema. One `key value` per line; every
//! value is a single token except `what` and `root`, which take the rest of
//! their line.

use std::path::Path;

/// Where the last pass left its numbers.
const PASS_FILE: &str = "content-last-pass";

/// Where the follower says it has stopped.
const PROBLEM_FILE: &str = "content-follow-problem";

/// Where the last full scan left its numbers.
const SCAN_FILE: &str = "scan-report";

/// One completed pass.
///
/// `finished` is unix seconds, not the file's mtime: a `cp -R` of the data
/// directory rewrites every mtime, and a status file that lies about when it
/// was written is worse than no status file.
pub struct Pass {
    pub finished: i64,
    /// Paths the pass looked at.
    pub files: usize,
    pub indexed: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Paths in the work list that were gone from disk by the time it ran.
    pub gone: usize,
    /// `manual`, `work-list` (the daemon) or `whole-index`.
    pub trigger: &'static str,
}

impl Pass {
    pub fn write(&self, dir: &Path) {
        let text = format!(
            "finished {}\nfiles {}\nindexed {}\nskipped {}\nfailed {}\ngone {}\ntrigger {}\n",
            self.finished,
            self.files,
            self.indexed,
            self.skipped,
            self.failed,
            self.gone,
            self.trigger
        );
        // Not an error worth failing a pass over: the pass already did the
        // work, and this file is only how a later reader finds out about it.
        let _ = write_atomic(&dir.join(PASS_FILE), &text);
    }

    pub fn read(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(PASS_FILE)).ok()?;
        let mut p = Pass {
            finished: 0,
            files: 0,
            indexed: 0,
            skipped: 0,
            failed: 0,
            gone: 0,
            trigger: "unknown",
        };
        let mut finished = false;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let n = || value.trim().parse::<usize>().unwrap_or(0);
            match key {
                // A pass with no time is not a pass: this is the one field the
                // reader actually needs, so a file missing it reads as absent
                // rather than as "0, which is 1970".
                "finished" => {
                    p.finished = value.trim().parse().ok()?;
                    finished = true;
                }
                "files" => p.files = n(),
                "indexed" => p.indexed = n(),
                "skipped" => p.skipped = n(),
                "failed" => p.failed = n(),
                "gone" => p.gone = n(),
                "trigger" => {
                    p.trigger = match value.trim() {
                        "manual" => "manual",
                        "work-list" => "work-list",
                        "whole-index" => "whole-index",
                        _ => "unknown",
                    }
                }
                _ => {}
            }
        }
        finished.then_some(p)
    }
}

/// What the last full scan saw, including what it could not read.
///
/// `index` printed `skipped N (unreadable)` once and then forgot it, so the
/// only moment anyone could learn that a directory had been dropped was while
/// watching the scan run. This is the same number, written down.
pub struct Scan {
    pub finished: i64,
    pub root: String,
    pub files: u64,
    pub dirs: u64,
    /// Paths the walk could not read at all.
    pub skipped: u64,
    /// How many of those the filesystem refused. The rest raced away, which is
    /// normal on a live system.
    pub denied: u64,
    pub mounts: u64,
    /// Files with more than one name. See `ScanReport::hardlinks`: on POSIX
    /// every name is indexed, on Windows base-record long names are included.
    pub hardlinks: u64,
    /// Records whose names may be split across extension records.
    pub attr_list: u64,
    pub elapsed_ms: u128,
}

impl Scan {
    pub fn write(&self, dir: &Path) {
        let text = format!(
            "finished {}\nroot {}\nfiles {}\ndirs {}\nskipped {}\ndenied {}\nmounts {}\n\
             hardlinks {}\nattr_list {}\nelapsed_ms {}\n",
            self.finished,
            self.root.replace('\n', " "),
            self.files,
            self.dirs,
            self.skipped,
            self.denied,
            self.mounts,
            self.hardlinks,
            self.attr_list,
            self.elapsed_ms
        );
        let _ = write_atomic(&dir.join(SCAN_FILE), &text);
    }

    pub fn read(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(SCAN_FILE)).ok()?;
        let mut s = Scan {
            finished: 0,
            root: String::new(),
            files: 0,
            dirs: 0,
            skipped: 0,
            denied: 0,
            mounts: 0,
            hardlinks: 0,
            attr_list: 0,
            elapsed_ms: 0,
        };
        let mut finished = false;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let n = || value.trim().parse::<u64>().unwrap_or(0);
            match key {
                "finished" => {
                    s.finished = value.trim().parse().ok()?;
                    finished = true;
                }
                "root" => s.root = value.to_string(),
                "files" => s.files = n(),
                "dirs" => s.dirs = n(),
                "skipped" => s.skipped = n(),
                "denied" => s.denied = n(),
                "mounts" => s.mounts = n(),
                "hardlinks" => s.hardlinks = n(),
                "attr_list" => s.attr_list = n(),
                "elapsed_ms" => s.elapsed_ms = n() as u128,
                _ => {}
            }
        }
        finished.then_some(s)
    }
}

/// Why the follower stopped, and when.
pub struct Problem {
    pub at: i64,
    pub what: String,
}

impl Problem {
    pub fn record(dir: &Path, what: &str) {
        // One line, because the reader prints it after a prefix: a problem that
        // wraps is a problem nobody finishes reading.
        let what = what.replace('\n', " ");
        let text = format!("at {}\nwhat {}\n", crate::now_unix(), what);
        let _ = write_atomic(&dir.join(PROBLEM_FILE), &text);
    }

    pub fn clear(dir: &Path) {
        // `NotFound` is the normal case — nothing was wrong — so the result is
        // ignored rather than checked.
        let _ = std::fs::remove_file(dir.join(PROBLEM_FILE));
    }

    pub fn read(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(PROBLEM_FILE)).ok()?;
        let mut at = 0;
        let mut what = String::new();
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("at ") {
                at = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("what ") {
                what = v.to_string();
            }
        }
        (!what.is_empty()).then_some(Problem { at, what })
    }
}

/// Write through a temporary name, so a reader never sees half a file.
///
/// Same reason `snapshot.bin` is renamed into place: `doctor` may be reading
/// this while a pass is finishing, and a truncated status file parses as a
/// status file with missing numbers.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ff-status-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_pass_reads_back_as_what_it_wrote() {
        let d = scratch("pass");
        Pass {
            finished: 1_796_000_000,
            files: 12,
            indexed: 9,
            skipped: 2,
            failed: 1,
            gone: 3,
            trigger: "work-list",
        }
        .write(&d);

        let p = Pass::read(&d).expect("a written pass must read back");
        assert_eq!(p.finished, 1_796_000_000);
        assert_eq!(
            (p.files, p.indexed, p.skipped, p.failed, p.gone),
            (12, 9, 2, 1, 3)
        );
        assert_eq!(p.trigger, "work-list");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The reason this file exists: a reader has to be able to say "no pass has
    /// recorded itself" rather than inventing a time. A file with numbers but
    /// no `finished` is the shape a half-written file would have.
    #[test]
    fn a_pass_without_a_time_is_not_a_pass() {
        let d = scratch("partial");
        std::fs::write(d.join(PASS_FILE), "files 3\nindexed 3\n").unwrap();
        assert!(Pass::read(&d).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_problem_is_a_latch_and_not_a_log() {
        let d = scratch("problem");
        assert!(Problem::read(&d).is_none(), "nothing recorded yet");

        Problem::record(&d, "the content pass exited exit status: 1");
        let p = Problem::read(&d).expect("recorded");
        assert!(p.what.contains("exited"));
        assert!(p.at > 0);

        // Recording again replaces: the reader prints one line, so the file
        // must hold one problem.
        Problem::record(&d, "cannot start a content pass");
        assert_eq!(
            Problem::read(&d).unwrap().what,
            "cannot start a content pass"
        );

        Problem::clear(&d);
        assert!(Problem::read(&d).is_none(), "a successful pass clears it");
        // Clearing twice is the normal case, not an error.
        Problem::clear(&d);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A multi-line message would break the one-line contract `doctor` prints
    /// under a prefix.
    #[test]
    fn a_problem_keeps_itself_on_one_line() {
        let d = scratch("oneline");
        Problem::record(&d, "line one\nline two");
        assert_eq!(Problem::read(&d).unwrap().what, "line one line two");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_scan_reads_back_as_what_it_wrote() {
        let d = scratch("scan");
        Scan {
            finished: 1_796_000_000,
            root: "/Users/alice".into(),
            files: 3_112_715,
            dirs: 402_188,
            skipped: 7,
            denied: 5,
            mounts: 3,
            hardlinks: 41,
            attr_list: 2,
            elapsed_ms: 85_120,
        }
        .write(&d);

        let s = Scan::read(&d).expect("a written scan must read back");
        assert_eq!(s.finished, 1_796_000_000);
        // The root is the one value with spaces in it, and the one a reader
        // compares against `read_root` — a truncated path would silently turn
        // every scan into "a different tree".
        assert_eq!(s.root, "/Users/alice");
        assert_eq!((s.files, s.dirs), (3_112_715, 402_188));
        assert_eq!((s.skipped, s.denied, s.mounts), (7, 5, 3));
        assert_eq!((s.hardlinks, s.attr_list), (41, 2));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Denied is a subset of skipped, and a reader that ever sees it larger is
    /// reading a file from a build that disagreed with itself.
    #[test]
    fn a_scan_without_a_denied_line_reports_none() {
        let d = scratch("scan-old");
        std::fs::write(d.join(SCAN_FILE), "finished 17\nroot /\nskipped 4\n").unwrap();
        let s = Scan::read(&d).unwrap();
        assert_eq!((s.skipped, s.denied), (4, 0));
        let _ = std::fs::remove_dir_all(&d);
    }
}
