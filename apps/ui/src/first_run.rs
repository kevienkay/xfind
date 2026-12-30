//! The panel that appears when there is no index yet.
//!
//! # Why this exists
//!
//! The window used to answer "no index" with a red line saying
//! `run: fastfind index --all --db ~/.fastfind`. For anyone who built the thing
//! from source that is a complete answer. For anyone who dragged `WingFind.app`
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
//! # Why the content pass stays inside the panel
//!
//! Because the alternative is worse in both directions. Closing the panel after
//! the names are indexed and reading text in the background gives the one thing
//! the user cannot check: a window that searches names and silently finds no
//! contents for the first hour. Keeping the panel but showing a spinner hides
//! the only number that says whether it is nearly done. So the panel stays, the
//! phase is named, and the fraction is real — the denominator is measured by
//! `content --progress` rather than guessed, which is why that flag exists.
//!
//! It is finite and interruptible by closing the window: the name index is
//! already saved, `content` commits as it goes, and the daemon's follower picks
//! up whatever is left. Nothing here is a commitment.
//!
//! # Why progress comes from stderr of a child process
//!
//! Because there is no daemon yet — that is what "no index" means. The indexer
//! is `fastfind index --progress`, the same binary the CLI runs, so the number
//! on screen is the number the terminal would print, and there is no second
//! implementation of "how far along is the scan" to drift.

use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use fastfind_app::process::background_command;

use gpui_kit::prelude::*;
use gpui_kit::{div, App, Window};

use crate::i18n::{t, tf, Key};

/// How much of the disk to index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The home directory. Needs no permission, covers what people search.
    Home,
    /// `/`. Needs Full Disk Access, or the index is missing every directory the
    /// system protects — including, for most people, the interesting ones.
    WholeDisk,
    AllVolumes,
}

/// The CLI accepts either a specific root or all eligible mounted volumes.
pub enum IndexTarget {
    Root(PathBuf),
    AllVolumes,
}

impl Scope {
    pub fn default_for_platform() -> Self {
        if cfg!(windows) {
            Self::AllVolumes
        } else {
            Self::Home
        }
    }

    fn choices() -> [Self; 2] {
        if cfg!(windows) {
            [Self::AllVolumes, Self::Home]
        } else {
            [Self::Home, Self::WholeDisk]
        }
    }

    pub fn target(self, home: Option<&Path>) -> Option<IndexTarget> {
        Some(match self {
            Scope::Home => IndexTarget::Root(home?.to_path_buf()),
            Scope::WholeDisk => {
                IndexTarget::Root(PathBuf::from(std::path::MAIN_SEPARATOR.to_string()))
            }
            Scope::AllVolumes => IndexTarget::AllVolumes,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Scope::Home => t(Key::ScopeHomeLabel),
            Scope::WholeDisk => t(Key::ScopeDiskLabel),
            Scope::AllVolumes => t(Key::ScopeVolumesLabel),
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Scope::Home => t(Key::ScopeHomeDetail),
            Scope::WholeDisk => t(Key::ScopeDiskDetail),
            Scope::AllVolumes => t(Key::ScopeVolumesDetail),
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

/// What the content pass says it has read so far.
///
/// `total` is exact, unlike the scan's count: `content` surveys the table before
/// reading anything (no file is opened, it is one pass over a contiguous array),
/// so the window can draw a fraction. That asymmetry is why this is a separate
/// type rather than three more fields on `Progress` — a denominator that is
/// sometimes known and sometimes not is the kind of thing that ends up drawn as
/// a bar at the wrong width.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContentProgress {
    pub considered: u64,
    pub indexed: u64,
    pub total: u64,
    pub ms: u128,
}

impl ContentProgress {
    fn plus(self, other: Self) -> Self {
        Self {
            considered: self.considered + other.considered,
            indexed: self.indexed + other.indexed,
            total: self.total + other.total,
            ms: self.ms + other.ms,
        }
    }
}

/// Which of the two passes the panel is showing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    /// Walking the disk, building the name index.
    #[default]
    Names,
    /// Reading the text of the files the name index found.
    Content,
}

impl Phase {
    /// The heading. Changes with the phase because "nothing to search yet" stops
    /// being true the moment the name index is saved — and a screen that keeps
    /// saying it while a second pass runs is a screen that is not describing
    /// itself.
    pub fn heading(self) -> &'static str {
        match self {
            Phase::Names => heading(),
            Phase::Content => t(Key::FirstRunContentHeading),
        }
    }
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

/// One line of `fastfind content --progress`, parsed.
///
/// Same shape as [`parse_progress`] and for the same reason — one `key=value`
/// grammar across the two commands means one reader in this file, and a newer
/// `content` that adds a field cannot make the window say "failed". The three
/// counts are required; a line with two of them is a line this function does not
/// understand, and half a fraction is worse than none.
pub fn parse_content_progress(line: &str) -> Option<ContentProgress> {
    let rest = line.trim().strip_prefix("progress ")?;
    let mut p = ContentProgress::default();
    let mut seen = 0;
    for field in rest.split_whitespace() {
        let (key, value) = field.split_once('=')?;
        let n: u64 = value.parse().ok()?;
        match key {
            "considered" => {
                p.considered = n;
                seen += 1;
            }
            "indexed" => {
                p.indexed = n;
                seen += 1;
            }
            "total" => {
                p.total = n;
                seen += 1;
            }
            "ms" => p.ms = n as u128,
            _ => {}
        }
    }
    (seen == 3).then_some(p)
}

/// The argv that builds the content index once the names are in.
///
/// Select the individual volume's index and confirm that the whole volume
/// can be processed without an interactive terminal.
pub fn argv_content(db: &Path, root: &Path) -> Vec<String> {
    vec![
        "content".into(),
        "--volume".into(),
        root.to_string_lossy().into_owned(),
        "--db".into(),
        db.to_string_lossy().into_owned(),
        "--yes".into(),
        "--progress".into(),
    ]
}

fn argv(db: &Path, target: &IndexTarget) -> Vec<String> {
    vec![
        "index".into(),
        match target {
            IndexTarget::Root(root) => root.to_string_lossy().into_owned(),
            IndexTarget::AllVolumes => "--all".into(),
        },
        "--db".into(),
        db.to_string_lossy().into_owned(),
        "--progress".into(),
    ]
}

impl IndexTarget {
    fn content_roots(&self, db: &Path) -> Vec<PathBuf> {
        match self {
            Self::Root(root) => vec![root.clone()],
            Self::AllVolumes => fastfind_app::paths::indexed_volumes(db)
                .into_iter()
                .map(|(_, root)| root)
                .filter(|root| root.is_dir())
                .collect(),
        }
    }

    pub fn can_resume_content(&self, db: &Path) -> bool {
        match self {
            Self::Root(root) => {
                let root = root.canonicalize().unwrap_or_else(|_| root.clone());
                fastfind_app::paths::indexed_volumes(db)
                    .iter()
                    .any(|(_, indexed)| *indexed == root)
            }
            Self::AllVolumes => !self.content_roots(db).is_empty(),
        }
    }
}

/// What the worker thread tells the window.
#[derive(Debug, Clone)]
pub enum Event {
    Progress(Progress),
    /// The names are in; the text pass is starting. Sent only when the content
    /// pass was asked for, so the panel does not announce a phase that will
    /// never arrive.
    Phase(Phase),
    ContentProgress(ContentProgress),
    /// Both passes are done. The window reconnects; it does not need a node
    /// count here, because the status bar reports the real one a moment later
    /// and two sources for one number is one source too many.
    Finished,
    Failed(String),
}

/// Run the indexer, then optionally the content pass, reporting as they go.
/// Blocks: call it on a thread.
#[cfg(test)]
pub fn run(bin: &Path, db: &Path, root: &Path, content: bool, tx: async_channel::Sender<Event>) {
    run_cancellable(
        bin,
        db,
        &IndexTarget::Root(root.to_path_buf()),
        content,
        false,
        tx,
        &std::sync::atomic::AtomicBool::new(false),
    );
}

pub fn run_cancellable(
    bin: &Path,
    db: &Path,
    target: &IndexTarget,
    content: bool,
    resume_content: bool,
    tx: async_channel::Sender<Event>,
    cancel: &std::sync::atomic::AtomicBool,
) {
    let result = (|| {
        if !resume_content {
            let mut cmd = background_command(bin);
            cmd.args(argv(db, target));
            let mut diagnostic = String::new();
            let status = crate::job_process::run(&mut cmd, cancel, |line| {
                if let Some(progress) = parse_progress(line) {
                    tx.send_blocking(Event::Progress(progress)).is_ok()
                } else {
                    if !line.trim().is_empty() {
                        diagnostic = line.trim().to_owned();
                    }
                    true
                }
            })?;
            if !status.success() {
                let message = tf(Key::IndexerExited, &[&status.to_string()]);
                return Err(if diagnostic.is_empty() {
                    message
                } else {
                    format!("{message} · {diagnostic}")
                });
            }
        }
        if content {
            tx.send_blocking(Event::Phase(Phase::Content))
                .map_err(|_| crate::job_process::cancelled().to_string())?;
            let mut completed = ContentProgress::default();
            for root in target.content_roots(db) {
                let mut cmd = background_command(bin);
                cmd.args(argv_content(db, &root));
                let mut last = ContentProgress::default();
                let result = crate::job_process::run(&mut cmd, cancel, |line| {
                    parse_content_progress(line).is_none_or(|p| {
                        last = p;
                        tx.send_blocking(Event::ContentProgress(completed.plus(p)))
                            .is_ok()
                    })
                });
                match result {
                    Ok(status) if status.success() => completed = completed.plus(last),
                    Ok(status) => return Err(tf(Key::TextPassExited, &[&status.to_string()])),
                    Err(reason) => return Err(tf(Key::TextPassFailed, &[&reason])),
                }
            }
        }
        Ok(())
    })();
    let _ = tx.send_blocking(match result {
        Ok(()) => Event::Finished,
        Err(error) => Event::Failed(error),
    });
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
    pub scroll: gpui_kit::ScrollHandle,
    pub entry_focus: Option<gpui_kit::FocusHandle>,
    pub scope: Scope,
    /// Whether to read the text inside the files as well. Off by default: it is
    /// the slow half, and name search is the thing the product is.
    pub content: bool,
    pub phase: Phase,
    /// `None` before the indexer starts.
    pub progress: Option<Progress>,
    /// `None` until the text pass reports. Separate from `progress` so a phase
    /// change cannot leave the previous pass's numbers on screen under the new
    /// phase's heading.
    pub content_progress: Option<ContentProgress>,
    pub running: bool,
    pub failed: Option<String>,
}

impl Panel {
    /// The number under the progress bar, in the words the window uses
    /// elsewhere.
    pub fn status_line(&self) -> String {
        if let Some(e) = &self.failed {
            // The prefix follows the phase, because the two failures leave the
            // machine in different states: a failed scan leaves nothing to
            // search, a failed text pass leaves every file name searchable.
            // One sentence for both would overstate the second.
            return match self.phase {
                Phase::Names => tf(Key::StatusIndexingFailed, &[e]),
                Phase::Content => tf(Key::StatusTextPassStopped, &[e]),
            };
        }
        match self.phase {
            Phase::Names => match self.progress {
                Some(p) if self.running => tf(
                    Key::StatusScanRunning,
                    &[
                        &thousands(p.files),
                        &thousands(p.dirs),
                        &format!("{:.0}", p.ms as f64 / 1000.0),
                    ],
                ),
                Some(p) => tf(
                    Key::StatusScanDone,
                    &[&thousands(p.files), &thousands(p.dirs)],
                ),
                None if self.running => t(Key::StatusStarting).to_string(),
                None => t(Key::StatusNothingIndexed).to_string(),
            },
            Phase::Content => match self.content_progress {
                // "of" only when the denominator is real. `total` is 0 when the
                // survey found no text files at all, and "0 of 0" reads as a
                // stuck pass rather than an empty one.
                Some(c) if self.running && c.total > 0 => tf(
                    Key::StatusContentRunning,
                    &[
                        &thousands(c.considered),
                        &thousands(c.total),
                        &format!("{:.0}", c.ms as f64 / 1000.0),
                    ],
                ),
                Some(c) if self.running => tf(
                    Key::StatusContentRunningNoTotal,
                    &[
                        &thousands(c.considered),
                        &format!("{:.0}", c.ms as f64 / 1000.0),
                    ],
                ),
                Some(c) => tf(Key::StatusContentDone, &[&thousands(c.considered)]),
                None if self.running => t(Key::StatusReadingContents).to_string(),
                None => t(Key::StatusNothingRead).to_string(),
            },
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

/// The panel's accessible heading. A function rather than a constant because
/// the text depends on the current language, and a test asserts the panel is
/// on screen by looking for it.
pub fn heading() -> &'static str {
    t(Key::FirstRunHeading)
}

/// The button's accessible name, fixed across its three visible labels
/// ("Build the index" / "Indexing…" / "Try again"): the test asks whether the
/// button is there, and the text it shows is a function of state the test sets.
pub fn start_label() -> &'static str {
    t(Key::StartLabel)
}

/// The checkbox's accessible name. Fixed across checked and unchecked so a test
/// asks "is the checkbox there" and the state it reports is the one the panel
/// was given.
pub fn content_label() -> &'static str {
    t(Key::ContentLabel)
}

/// The panel itself.
///
/// Rendered from the view's state, with two callbacks rather than a view
/// reference: the panel does not need to know what a `WingFind` is, and the
/// click handlers it takes are the same shape a test can record.
pub fn render(
    panel: &Panel,
    palette: crate::appearance::Palette,
    target: Option<&IndexTarget>,
    // `Rc<dyn Fn>` rather than a generic: there are two scope buttons and the
    // callback is shared between them, and GPUI's own listeners are not `Clone`
    // — so a generic `+ Clone` bound cannot be satisfied by the thing the view
    // actually has.
    on_scope: ScopeHandler,
    on_content: impl Fn(&mut Window, &mut App) + 'static,
    on_start: impl Fn(&mut Window, &mut App) + 'static,
    on_privacy: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let root_line = match target {
        Some(IndexTarget::Root(root)) => crate::display_path(root),
        Some(IndexTarget::AllVolumes) => t(Key::ScopeVolumesLabel).to_string(),
        None => t(Key::NoHomeDirectory).to_string(),
    };

    let mut scopes = div().flex().flex_row().gap_2();
    for (index, scope) in Scope::choices().into_iter().enumerate() {
        let selected = panel.scope == scope;
        let on_scope = std::rc::Rc::clone(&on_scope);
        scopes = scopes.child(
            super::control(("scope", index), scope.label(), panel.running, palette)
                .when(index == 0 && panel.failed.is_none(), |b| {
                    if let Some(focus) = &panel.entry_focus {
                        b.track_focus(focus)
                    } else {
                        b
                    }
                })
                .h_auto()
                .flex()
                .flex_col()
                .gap_1()
                .flex_1()
                .min_w_0()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(if selected {
                    palette.accent
                } else {
                    palette.border
                })
                .bg(if selected {
                    palette.selected
                } else {
                    palette.surface
                })
                .cursor_pointer()
                .on_click(move |_, window, cx| on_scope(scope, window, cx))
                // The accessible name is the visible one: a test that looks
                // for "The whole disk" is then looking at what a person sees,
                // not at an id nobody can read.
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.subtle)
                        .child(scope.detail()),
                ),
        );
    }

    let start = super::control(
        "first-run-start",
        if panel.running {
            t(Key::Indexing)
        } else if panel.failed.is_some() {
            t(Key::TryAgain)
        } else {
            start_label()
        },
        panel.running,
        palette,
    )
    .when(panel.failed.is_some(), |b| {
        if let Some(focus) = &panel.entry_focus {
            b.track_focus(focus)
        } else {
            b
        }
    })
    .on_click(move |_, window, cx| on_start(window, cx));

    let scroll = panel.scroll.clone();
    let mut body = div()
        .on_children_prepainted(move |_, window, _| {
            crate::controls::reveal_requested(&scroll, window)
        })
        .id("first-run-page")
        .track_scroll(&panel.scroll)
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_lg()
                .text_color(palette.text)
                .child(crate::brand_icon().size_8().flex_none())
                .child(panel.phase.heading()),
        )
        .child(
            div()
                .text_sm()
                .text_color(palette.subtle)
                .child(t(Key::FirstRunIntro)),
        )
        .child(scopes)
        .child(
            div()
                .text_xs()
                .text_color(palette.subtle)
                .child(tf(Key::WillIndex, &[&root_line])),
        );

    // The second decision, and the only one that costs time rather than
    // permission. A checkbox and not a second screen: see the note at the top
    // about wizards.
    let toggle = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(crate::controls::CheckControl {
            id: "first-run-content",
            label: content_label(),
            checked: panel.content,
            disabled: panel.running,
            palette,
            on_toggle: std::rc::Rc::new(on_content),
        })
        .child(
            div()
                .text_xs()
                .text_color(palette.subtle)
                .child(t(Key::ContentDetail)),
        );

    body = body.child(toggle);

    // The one permission that changes the outcome, offered only when it
    // matters: on the home folder a missing Full Disk Access costs a few
    // protected subfolders, and a button that opens System Settings for that is
    // noise on the screen where the user is trying to get started.
    if cfg!(target_os = "macos") && panel.scope == Scope::WholeDisk {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(palette.warning)
                        .child(t(Key::PrivacyWarning)),
                )
                .child(
                    super::control("first-run-privacy", t(Key::OpenPrivacy), false, palette)
                        .on_click(move |_, window, cx| on_privacy(window, cx)),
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
                    .id("first-run-status")
                    .role(gpui_kit::Role::Status)
                    .aria_label(panel.status_line())
                    .text_color(if panel.failed.is_some() {
                        palette.danger
                    } else {
                        palette.subtle
                    })
                    .child(panel.status_line()),
            ),
    );

    div()
        .id("first-run-panel")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_6()
        .child(body)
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

    /// The two passes are announced in order, and `Finished` comes last.
    ///
    /// This is the half of `run` that can go wrong without any visible symptom:
    /// send `Finished` before `Phase(Content)` and the view closes the panel and
    /// reconnects, so the text pass runs with nowhere to report — the window
    /// searches names and silently finds no contents, which is the exact state
    /// the panel exists to avoid.
    ///
    /// Driven by a stand-in for `fastfind` rather than the real binary: this
    /// crate cannot name it (`CARGO_BIN_EXE_` is per-package), and what is under
    /// test here is the ordering, not the indexing. The script answers by
    /// looking at its first argument, which is the same thing the two `argv`
    /// functions decide and which they have their own tests for.
    #[cfg(unix)]
    #[test]
    fn the_two_passes_are_announced_in_order() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("ff-fr-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let bin = base.join("fastfind");
        std::fs::write(
            &bin,
            "#!/bin/sh\n\
             if [ \"$1\" = content ]; then\n\
               echo 'progress considered=3 indexed=3 total=7 ms=9' >&2\n\
             else\n\
               echo 'progress files=10 dirs=2 ms=5' >&2\n\
             fi\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, rx) = async_channel::unbounded();
        run(&bin, &base, &base, true, tx);

        let mut seen = Vec::new();
        while let Ok(e) = rx.try_recv() {
            seen.push(e);
        }
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert!(matches!(seen[0], Event::Progress(p) if p.files == 10 && p.dirs == 2));
        assert!(matches!(seen[1], Event::Phase(Phase::Content)));
        assert!(matches!(seen[2], Event::ContentProgress(c) if c.total == 7));
        assert!(matches!(seen[3], Event::Finished));

        // And without the opt-in there is no second pass at all — not a phase
        // announced and never entered, which would leave the panel on a heading
        // that never resolves.
        let (tx, rx) = async_channel::unbounded();
        run(&bin, &base, &base, false, tx);
        let mut seen = Vec::new();
        while let Ok(e) = rx.try_recv() {
            seen.push(e);
        }
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(matches!(seen[0], Event::Progress(_)));
        assert!(matches!(seen[1], Event::Finished));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn all_volumes_builds_names_once_and_content_for_each_online_index() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("db");
        let bin = temp.path().join("fastfind");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
case "$1 $2" in
    "index --all")
        echo 'progress files=10 dirs=2 ms=5' >&2
        ;;
    "content --volume")
        case "$3" in
            */one) echo 'progress considered=3 indexed=2 total=3 ms=9' >&2 ;;
            */two) echo 'progress considered=4 indexed=3 total=4 ms=7' >&2 ;;
            *) exit 65 ;;
        esac
        ;;
    *) exit 64 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["one", "two", "offline"] {
            let root = temp.path().join(name);
            if name != "offline" {
                std::fs::create_dir(&root).unwrap();
            }
            let dir = fastfind_app::paths::volume_dir(&db, &root);
            let native = fastfind_app::paths::native_dir(&dir);
            fastfind_app::paths::write_root(&dir, &root);
            std::fs::write(native.join("snapshot.bin"), []).unwrap();
        }

        let (tx, rx) = async_channel::unbounded();
        run_cancellable(
            &bin,
            &db,
            &IndexTarget::AllVolumes,
            true,
            false,
            tx,
            &std::sync::atomic::AtomicBool::new(false),
        );
        assert!(matches!(rx.try_recv().unwrap(), Event::Progress(_)));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::Phase(Phase::Content)
        ));
        assert!(matches!(rx.try_recv().unwrap(), Event::ContentProgress(p) if p.total == 3));
        assert!(matches!(rx.try_recv().unwrap(), Event::ContentProgress(p)
            if p.considered == 7 && p.indexed == 5 && p.total == 7 && p.ms == 16));
        assert!(matches!(rx.try_recv().unwrap(), Event::Finished));
    }

    /// The argument list is the entire contract with the binary next to this
    /// app. A wrong one fails on the first run, on a machine whose owner has no
    /// terminal to read the error in.
    #[test]
    fn the_indexer_is_asked_for_progress() {
        let argv = argv(
            Path::new("/tmp/db"),
            &IndexTarget::Root("/Users/alice".into()),
        );
        assert_eq!(
            argv,
            vec!["index", "/Users/alice", "--db", "/tmp/db", "--progress",]
        );
    }

    #[test]
    fn default_scope_matches_the_platform_and_routes_to_the_indexer() {
        let home = Path::new("/Users/alice");
        let db = Path::new("/tmp/db");
        let target = Scope::default_for_platform().target(Some(home)).unwrap();
        assert_eq!(
            argv(db, &target)[1],
            if cfg!(windows) {
                "--all"
            } else {
                "/Users/alice"
            }
        );
        assert_eq!(
            argv(db, &Scope::AllVolumes.target(None).unwrap()),
            ["index", "--all", "--db", "/tmp/db", "--progress"]
        );
        assert!(Scope::Home.target(None).is_none());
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
            scroll: gpui_kit::ScrollHandle::new(),
            entry_focus: None,
            scope: Scope::Home,
            content: false,
            phase: Phase::Names,
            progress: None,
            content_progress: None,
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

    /// The text pass has a denominator, and the two phases must not borrow each
    /// other's numbers — a name count left on screen under "now reading what is
    /// inside those files" is a number about the wrong pass.
    #[test]
    fn the_content_phase_reports_a_fraction_not_a_count() {
        let mut p = Panel {
            scroll: gpui_kit::ScrollHandle::new(),
            entry_focus: None,
            scope: Scope::Home,
            content: true,
            phase: Phase::Content,
            progress: Some(Progress {
                files: 9_000,
                dirs: 400,
                ms: 30_000,
            }),
            content_progress: None,
            running: true,
            failed: None,
        };
        // No report yet: the heading is the content one, so the line must be
        // too — the name count above is right there in `progress` and must not
        // be used.
        assert_eq!(p.status_line(), "Reading file contents…");
        p.content_progress = Some(ContentProgress {
            considered: 1_234,
            indexed: 1_200,
            total: 58_900,
            ms: 12_400,
        });
        assert_eq!(p.status_line(), "1,234 of 58,900 files read · 12 s");
        // A survey that found nothing is 0 of 0, which reads as a stuck pass.
        p.content_progress = Some(ContentProgress {
            considered: 0,
            indexed: 0,
            total: 0,
            ms: 0,
        });
        assert_eq!(p.status_line(), "0 files read · 0 s");
        // A failure in the second pass must not claim the first one failed:
        // every name is indexed and searchable at that point.
        p.failed = Some("the text pass exited with 2".into());
        assert_eq!(
            p.status_line(),
            "Text pass stopped — the text pass exited with 2"
        );
    }

    #[test]
    fn the_two_progress_lines_parse_into_their_own_types() {
        let c = parse_content_progress("progress considered=42 indexed=40 total=900 ms=2500")
            .expect("a content line");
        assert_eq!(
            c,
            ContentProgress {
                considered: 42,
                indexed: 40,
                total: 900,
                ms: 2_500,
            }
        );
        // The name-index line is not a content line, and vice versa: the two
        // commands share a prefix, so a reader that only looked at the prefix
        // would report zeroes for the other pass.
        assert!(parse_content_progress("progress files=1 dirs=1 ms=1").is_none());
        assert!(parse_progress("progress considered=1 indexed=1 total=1 ms=1").is_none());
        // Two of three counts is half a fraction.
        assert!(parse_content_progress("progress considered=1 indexed=1 ms=1").is_none());
        // Unknown keys are still ignored, so a newer `content` cannot break the
        // window it is being watched from.
        assert!(
            parse_content_progress("progress considered=1 indexed=1 total=2 ms=0 bytes=7")
                .is_some()
        );
    }

    /// The two passes are two different commands, and the content one has to be
    /// told `--yes`: both scopes resolve to the whole index, so without it
    /// `content` stops to ask a question on a stdin that is not a terminal.
    #[test]
    fn the_text_pass_is_asked_for_progress_and_told_yes() {
        assert_eq!(
            argv_content(Path::new("/tmp/db"), Path::new("/Users/alice")),
            vec![
                "content",
                "--volume",
                "/Users/alice",
                "--db",
                "/tmp/db",
                "--yes",
                "--progress",
            ]
        );
    }
}
