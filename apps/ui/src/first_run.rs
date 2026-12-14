//! The panel that appears when there is no index yet.
//!
//! # Why this exists
//!
//! The window used to answer "no index" with a red line saying
//! `run: fastfind index --all --db ~/.fastfind`. For anyone who built the thing
//! from source that is a complete answer. For anyone who dragged `FastFind.app`
//! into `/Applications` it is not an answer at all: there is no terminal, and
//! the only thing the product does — search — does nothing, permanently, with
//! no way out from inside it.
//!
//! So the first run gets one panel instead of a dead window: what is about to
//! happen, how much of the disk it will cover, a progress number while it
//! happens, and the one permission that changes the outcome.
//!
//! # Why a panel and not a wizard
//!
//! A wizard is a sequence of screens for a sequence of decisions. There are
//! two decisions here (how much of the disk, and whether to index text), and
//! one of them is a checkbox. Three screens to set a checkbox is how a launcher
//! becomes an app you configure instead of an app you use.
//!
//! # Why two scopes and not a folder picker
//!
//! A folder picker is a dependency (a native dialog crate) and a fourth kind of
//! state (the chosen path). `fastfind index <path>` already covers the case, and
//! the two scopes here are the two answers a person actually has: my files, or
//! the whole disk. Anything else is a shell command by definition.
//!
//! # Why progress comes from stderr of a child process
//!
//! Because there is no daemon yet — that is what "no index" means. The indexer
//! is `fastfind index --progress`, the same binary the CLI runs, so the number
//! on screen is the number the terminal would print, and there is no second
//! implementation of "how far along is the scan" to drift.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gpui_kit::prelude::*;
use gpui_kit::{div, rgb, App, Window};

/// How much of the disk to index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The home directory. Needs no permission, covers what people search.
    Home,
    /// `/`. Needs Full Disk Access, or the index is missing every directory the
    /// system protects — including, for most people, the interesting ones.
    WholeDisk,
}

impl Scope {
    pub fn root(self, home: Option<&Path>) -> Option<PathBuf> {
        match self {
            Scope::Home => home.map(|h| h.to_path_buf()),
            // The root of the boot volume, not `/Volumes/...`: the walk follows
            // the same tree the Finder shows.
            Scope::WholeDisk => Some(PathBuf::from(std::path::MAIN_SEPARATOR.to_string())),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Scope::Home => "My files",
            Scope::WholeDisk => "The whole disk",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Scope::Home => "Your home folder. Fastest, and needs no permission.",
            Scope::WholeDisk => "Every disk. Needs Full Disk Access to see everything.",
        }
    }
}

/// What the indexer says it has looked at so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub files: u64,
    pub dirs: u64,
    pub ms: u128,
}

/// One line of `fastfind index --progress`, parsed.
///
/// The format is `progress files=N dirs=N ms=N` on stderr, and it is parsed
/// rather than trusted: a line that does not match is not an error, it is a
/// line this function does not care about. `index` prints other things to
/// stderr too (`excluding …`, the Full Disk Access hint), and a parser that
/// treated "not a progress line" as a failure would report a broken indexer
/// every time someone had an exclusion configured.
pub fn parse_progress(line: &str) -> Option<Progress> {
    let rest = line.trim().strip_prefix("progress ")?;
    let mut p = Progress::default();
    let mut seen = 0;
    for field in rest.split_whitespace() {
        let (key, value) = field.split_once('=')?;
        let n: u64 = value.parse().ok()?;
        match key {
            "files" => {
                p.files = n;
                seen += 1;
            }
            "dirs" => {
                p.dirs = n;
                seen += 1;
            }
            "ms" => p.ms = n as u128,
            // Unknown keys are ignored, not fatal: a newer `index` that adds a
            // field must not make this window say "indexing failed".
            _ => {}
        }
    }
    // Both counts, or it is not a progress line. `progress ms=5` alone would
    // otherwise parse into a valid-looking zero.
    (seen == 2).then_some(p)
}

/// The argv that builds the index for `scope`.
///
/// Split out and tested: the argument list is the whole contract between this
/// window and the binary beside it, and a wrong one fails at the worst possible
/// moment — the first run, on a machine whose owner has no terminal to read the
/// error in.
pub fn argv(db: &Path, root: &Path) -> Vec<String> {
    vec![
        "index".to_string(),
        root.to_string_lossy().into_owned(),
        "--db".to_string(),
        db.to_string_lossy().into_owned(),
        "--progress".to_string(),
    ]
}

/// What the worker thread tells the window.
#[derive(Debug, Clone)]
pub enum Event {
    Progress(Progress),
    /// The child exited 0. The window reconnects; it does not need a node
    /// count here, because the status bar reports the real one a moment later
    /// and two sources for one number is one source too many.
    Finished,
    Failed(String),
}

/// Run the indexer, reporting progress until it exits. Blocks: call it on a
/// thread.
pub fn run(bin: &Path, db: &Path, root: &Path, tx: async_channel::Sender<Event>) {
    let args = argv(db, root);
    let child = Command::new(bin)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send_blocking(Event::Failed(format!(
                "cannot start {}: {e}",
                bin.display()
            )));
            return;
        }
    };
    // Line by line, not read-to-end: the point is a number that moves while the
    // scan runs, and a `read_to_string` would deliver all of it at the end.
    if let Some(stderr) = child.stderr.take() {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if let Some(p) = parse_progress(&line) {
                if tx.send_blocking(Event::Progress(p)).is_err() {
                    // The window is gone. Stop the child rather than let it
                    // finish indexing for a process nobody is watching.
                    let _ = child.kill();
                    return;
                }
            }
        }
    }
    match child.wait() {
        Ok(s) if s.success() => {
            let _ = tx.send_blocking(Event::Finished);
        }
        Ok(s) => {
            let _ = tx.send_blocking(Event::Failed(format!(
                "the indexer exited with {}",
                s.code().map(|c| c.to_string()).unwrap_or("a signal".into())
            )));
        }
        Err(e) => {
            let _ = tx.send_blocking(Event::Failed(format!("cannot wait for the indexer: {e}")));
        }
    }
}

/// Open the Full Disk Access pane.
///
/// There is no API to *grant* it — that is the point of the setting — so the
/// most a program can do is put the switch in front of the person who has to
/// flip it. macOS only; elsewhere the scope needs no permission and the button
/// is not drawn.
pub fn open_privacy_settings() {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
            .spawn();
    }
}

/// What the panel needs to draw itself.
pub struct Panel {
    pub scope: Scope,
    /// `None` before the indexer starts.
    pub progress: Option<Progress>,
    pub running: bool,
    pub failed: Option<String>,
}

impl Panel {
    /// The number under the progress bar, in the words the window uses
    /// elsewhere.
    pub fn status_line(&self) -> String {
        if let Some(e) = &self.failed {
            return format!("Indexing failed — {e}");
        }
        match self.progress {
            Some(p) if self.running => format!(
                "{} files, {} folders · {:.0} s",
                thousands(p.files),
                thousands(p.dirs),
                p.ms as f64 / 1000.0
            ),
            Some(p) => format!(
                "{} files, {} folders",
                thousands(p.files),
                thousands(p.dirs)
            ),
            None if self.running => "Starting…".to_string(),
            None => "Nothing indexed yet.".to_string(),
        }
    }
}

/// `1,234,567`. The window has no locale support and neither does anything else
/// in this crate, so this is the one place a number becomes text.
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A scope click, as the view hands it over. Named because the closure type
/// appears in a signature and clippy is right that it is unreadable inline.
pub type ScopeHandler = std::rc::Rc<dyn Fn(Scope, &mut Window, &mut App)>;

/// The panel's accessible heading. A constant because a test asserts the panel
/// is on screen by looking for it, and two copies of the sentence is two things
/// to keep in step.
pub const HEADING: &str = "FastFind has nothing to search yet";

/// The button's accessible name, fixed across its three visible labels
/// ("Build the index" / "Indexing…" / "Try again"): the test asks whether the
/// button is there, and the text it shows is a function of state the test sets.
pub const START_LABEL: &str = "Build the index";

/// The panel itself.
///
/// Rendered from the view's state, with two callbacks rather than a view
/// reference: the panel does not need to know what a `FastFind` is, and the
/// click handlers it takes are the same shape a test can record.
pub fn render(
    panel: &Panel,
    root: Option<&Path>,
    // `Rc<dyn Fn>` rather than a generic: there are two scope buttons and the
    // callback is shared between them, and GPUI's own listeners are not `Clone`
    // — so a generic `+ Clone` bound cannot be satisfied by the thing the view
    // actually has.
    on_scope: ScopeHandler,
    on_start: impl Fn(&mut Window, &mut App) + 'static,
    on_privacy: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let root_line = root
        .map(|r| r.display().to_string())
        .unwrap_or_else(|| "no home directory".to_string());

    let mut scopes = div().flex().flex_row().gap_2();
    for scope in [Scope::Home, Scope::WholeDisk] {
        let selected = panel.scope == scope;
        let on_scope = std::rc::Rc::clone(&on_scope);
        scopes = scopes.child(
            div()
                .id(("scope", scope as usize))
                .flex()
                .flex_col()
                .gap_1()
                .flex_1()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(if selected {
                    rgb(0x3b82f6)
                } else {
                    rgb(0x232733)
                })
                .bg(if selected {
                    rgb(0x16202f)
                } else {
                    rgb(0x15181f)
                })
                .cursor_pointer()
                .hover(|d| d.bg(rgb(0x1b2130)))
                .on_click(move |_, window, cx| on_scope(scope, window, cx))
                // The accessible name is the visible one: a test that looks
                // for "The whole disk" is then looking at what a person sees,
                // not at an id nobody can read.
                .aria_label(scope.label())
                .child(
                    div()
                        .text_sm()
                        .text_color(if selected {
                            rgb(0xe6e8ec)
                        } else {
                            rgb(0xb9c0cd)
                        })
                        .child(scope.label()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x8b93a7))
                        .child(scope.detail()),
                ),
        );
    }

    let mut start = div()
        .id("first-run-start")
        .px_4()
        .py_2()
        .rounded_md()
        .bg(if panel.running {
            rgb(0x232733)
        } else {
            rgb(0x2563eb)
        })
        .text_sm()
        .text_color(if panel.running {
            rgb(0x6b7280)
        } else {
            rgb(0xffffff)
        })
        .child(if panel.running {
            "Indexing…"
        } else if panel.failed.is_some() {
            "Try again"
        } else {
            "Build the index"
        })
        .aria_label(START_LABEL);
    if !panel.running {
        start = start
            .cursor_pointer()
            .hover(|d| d.bg(rgb(0x1d4ed8)))
            .on_click(move |_, window, cx| on_start(window, cx));
    }

    let mut body = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .text_lg()
                .text_color(rgb(0xe6e8ec))
                .child(HEADING),
        )
        .child(
            div()
                .text_sm()
                .text_color(rgb(0x8b93a7))
                .child("Pick how much of this Mac to index. It runs once, in the background, and stays current from then on."),
        )
        .child(scopes)
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x5f6a7d))
                .child(format!("Will index: {root_line}")),
        );

    // The one permission that changes the outcome, offered only when it
    // matters: on the home folder a missing Full Disk Access costs a few
    // protected subfolders, and a button that opens System Settings for that is
    // noise on the screen where the user is trying to get started.
    if panel.scope == Scope::WholeDisk {
        body =
            body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(
                        div().flex_1().text_xs().text_color(rgb(0xd97757)).child(
                            "Without Full Disk Access, protected folders are indexed as empty.",
                        ),
                    )
                    .child(
                        div()
                            .id("first-run-privacy")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(0x2f3644))
                            .text_xs()
                            .text_color(rgb(0xb9c0cd))
                            .cursor_pointer()
                            .hover(|d| d.bg(rgb(0x1b2130)))
                            .on_click(move |_, window, cx| on_privacy(window, cx))
                            .aria_label("Open Privacy settings")
                            .child("Open Privacy settings"),
                    ),
            );
    }

    body = body.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(start)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(if panel.failed.is_some() {
                        rgb(0xf87171)
                    } else {
                        rgb(0x8b93a7)
                    })
                    .child(panel.status_line()),
            ),
    );

    div().flex_1().p_6().child(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_progress_line_parses_into_its_fields() {
        let p = parse_progress("progress files=34664 dirs=1741 ms=250").unwrap();
        assert_eq!(p.files, 34_664);
        assert_eq!(p.dirs, 1_741);
        assert_eq!(p.ms, 250);
    }

    /// `index` writes other things to stderr — `excluding …`, the Full Disk
    /// Access hint, the human report on stdout. None of them are progress, and
    /// a parser that called them errors would report a broken indexer on every
    /// machine that had an exclusion configured.
    #[test]
    fn other_lines_are_not_progress_and_are_not_errors() {
        for line in [
            "excluding /Users/alice/build",
            "scanning /Users/alice",
            "  files                 137,154",
            "",
            "progress",
            "progress ms=250",
            "progress files=x dirs=1 ms=2",
            // One field missing: half a progress line is not one.
            "progress files=10 ms=250",
        ] {
            assert!(parse_progress(line).is_none(), "{line:?}");
        }
    }

    /// The argument list is the entire contract with the binary next to this
    /// app. A wrong one fails on the first run, on a machine whose owner has no
    /// terminal to read the error in.
    #[test]
    fn the_indexer_is_asked_for_progress() {
        let argv = argv(Path::new("/tmp/db"), Path::new("/Users/alice"));
        assert_eq!(
            argv,
            vec!["index", "/Users/alice", "--db", "/tmp/db", "--progress",]
        );
    }

    #[test]
    fn the_two_scopes_point_at_two_different_trees() {
        let home = Path::new("/Users/alice");
        assert_eq!(Scope::Home.root(Some(home)), Some(home.to_path_buf()));
        assert_eq!(
            Scope::WholeDisk.root(Some(home)),
            Some(PathBuf::from(std::path::MAIN_SEPARATOR.to_string()))
        );
        // No home, no home scope: guessing `/` for "my files" would index the
        // whole disk on a machine that has no HOME, which is not what was
        // clicked.
        assert_eq!(Scope::Home.root(None), None);
    }

    #[test]
    fn numbers_are_grouped_the_way_the_status_bar_groups_them() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(1_502_413), "1,502,413");
    }

    #[test]
    fn the_status_line_says_what_is_happening() {
        let mut p = Panel {
            scope: Scope::Home,
            progress: None,
            running: false,
            failed: None,
        };
        assert_eq!(p.status_line(), "Nothing indexed yet.");
        p.running = true;
        assert_eq!(p.status_line(), "Starting…");
        p.progress = Some(Progress {
            files: 1_000,
            dirs: 20,
            ms: 1_200,
        });
        assert_eq!(p.status_line(), "1,000 files, 20 folders · 1 s");
        // A failure wins over the last number: a stale count beside an error
        // reads as "still working".
        p.failed = Some("disk full".into());
        assert_eq!(p.status_line(), "Indexing failed — disk full");
    }
}
