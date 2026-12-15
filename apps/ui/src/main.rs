//! Desktop search over the local index service.
//!
//! Connections are attached when they become available, including after a
//! first-run build or a service restart. Queries run in the background so
//! reading content snippets never blocks text input. A revision prevents an
//! older reply from replacing the current query.

mod first_run;
mod hotkey;
mod settings;
mod summon;
mod tray;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use gpui_kit::assets::Assets;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName, Theme, ThemeMode};
use gpui_kit::prelude::*;
use gpui_kit::{
    div, px, rgb, size, uniform_list, App, Bounds, ClipboardItem, Context, Entity, KeyBinding,
    ScrollStrategy, SharedString, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
};

use fastfind_app::ipc::{Conn, Request};
use fastfind_app::paths::{default_db, find_index_dir, has_native};
use fastfind_app::single;
use fastfind_app::{MatchedField, SearchMode, SearchResult};

use hotkey::Hotkey;

const ROW: f32 = 26.0;

/// How many rows one request returns.
///
/// The list virtualizes rendering but not the request: every row here is
/// decoded from one JSON reply on every keystroke. This used to be 1000 — "250
/// KB, 2 ms, invisible next to the query" — which was true and also the whole
/// of what a search could ever show. A query matching thirty thousand files
/// stopped at a thousand with nothing on screen to say so.
///
/// So the page is small and the list asks for the next one when the viewport
/// reaches the end (`maybe_page`). 200 rows is ~50 KB and ~0.4 ms, and it is
/// the same top-200 of the same ranking, so nothing is lost by asking for less.
const PAGE: usize = 200;

/// Fetch the next page when the viewport is this many rows from the end.
///
/// One screen is ~25 rows, so this is about two screens of slack: the reply
/// arrives before the user can scroll into the part that does not exist yet.
const PREFETCH: usize = 40;

gpui_kit::actions!(
    fastfind,
    [MoveUp, MoveDown, OpenSelected, Dismiss, ToggleMode]
);

// The row menu's items carry the path they act on.
//
// The alternative — remembering "which row was right-clicked" in the view and
// reading it when a unit action arrives — is one shared mutable field for an
// operation that is inherently about one row, and it goes wrong the moment two
// menus are open or a re-render moves the selection. An action that names its
// own target cannot be pointed at the wrong file.
//
// They are dispatched from the row's own dispatch node (`ContextMenuExt` sets
// the menu's action context to the trigger), so the root element's `on_action`
// sees them exactly as it sees the keyboard actions.
#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct OpenFile {
    path: SharedString,
}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct RevealInFinder {
    path: SharedString,
}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct OpenInTerminal {
    path: SharedString,
}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct CopyPath {
    text: SharedString,
}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct CopyName {
    text: SharedString,
}

fn main() {
    let Startup {
        db,
        query,
        hotkey: hotkey_spec,
        hidden,
        unknown_settings,
    } = parse_args();

    // Before GPUI is even initialised: a second launch must not build a window
    // it cannot make reachable. `crates/app/src/single.rs` explains why this is
    // a file lock rather than an "is there a socket file" check.
    let owner = match single::claim(&db, &query) {
        single::Role::Primary(p) => p,
        // The other window has been told to show itself. Nothing left to do,
        // and a success, because the user's intent — see the window — happened.
        single::Role::HandedOff => return,
        single::Role::Refused(why) => {
            eprintln!("fastfind-ui: {why}");
            std::process::exit(1);
        }
    };

    gpui_kit::platform::application()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            // Components read colours from the theme; without this the input
            // renders in the light palette on our dark background.
            Theme::change(ThemeMode::Dark, None, cx);

            // Before the window opens, so the Dock icon never flashes. This is
            // also the only piece of UI that survives the window being hidden,
            // which is why it comes before anything that can fail: an app with
            // no Dock icon and no menu bar item cannot be quit.
            if !tray::install() {
                eprintln!("fastfind-ui: no menu bar item; quitting needs a terminal");
            }

            // The input binds up/down/escape/tab in its own `Input` context,
            // and GPUI resolves key bindings *before* dispatching the key to
            // any listener — so a capture-phase handler on the root would
            // never see them. At equal context depth the later registration
            // wins, so binding after `init` takes these keys back. That
            // ordering is load-bearing.
            cx.bind_keys([
                KeyBinding::new("up", MoveUp, Some("Input")),
                KeyBinding::new("down", MoveDown, Some("Input")),
                KeyBinding::new("enter", OpenSelected, Some("Input")),
                KeyBinding::new("escape", Dismiss, Some("Input")),
                KeyBinding::new("tab", ToggleMode, Some("Input")),
            ]);

            // Registered before the window exists: if the key is taken
            // (another launcher, another index) the window still opens, and
            // the status bar carries the reason instead of the app failing to
            // start.
            let (hotkey, hotkey_error) = match Hotkey::install(&hotkey_spec) {
                Ok(h) => (Some(h), None),
                Err(e) => (None, Some(e)),
            };
            // A misspelled setting is a startup problem, not a query warning:
            // it will still be true after the tenth search, and it explains
            // why the key the user edited did nothing.
            let hotkey_error = match (hotkey_error, unknown_settings.is_empty()) {
                (Some(e), _) => Some(e),
                (None, false) => Some(format!(
                    "config: unknown setting {} (known: {})",
                    fastfind_app::config::known().join(", "),
                    unknown_settings
                        .iter()
                        .map(|k| format!("{k:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                (None, true) => None,
            };
            let hotkey_label = hotkey.as_ref().map(|h| h.label());

            let bounds = Bounds::centered(None, size(px(760.), px(520.)), cx);
            let (handle, view) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(560.), px(320.))),
                    // `--hidden` is what the login item passes. Both halves
                    // matter: `show: false` keeps the window off screen, and
                    // `focus: false` keeps the app from stealing the keyboard
                    // from whatever the user is doing at login — which, at
                    // login, is often typing a password.
                    show: !hidden,
                    focus: !hidden,
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        FastFind::new(window, db, query.clone(), hotkey_label, hotkey_error, cx)
                    })
                },
            )
            .expect("open window");

            // The search field is the reason the window exists; typing must
            // work before the first click. The title is not decoration:
            // `summon.rs` uses it to find the window in AppKit.
            handle
                .update(cx, |_, window, cx| {
                    window.set_window_title(summon::TITLE);
                    // The close button dismisses, it does not end the app. A
                    // launcher whose red button kills the process behind the
                    // hotkey is a launcher you have to restart to use again.
                    window.on_window_should_close(cx, |window, _cx| {
                        summon::hide(window);
                        false
                    });
                    view.update(cx, |view, cx| view.focus_input(window, cx));
                })
                .ok();

            // The claim token lives here rather than in a local: `run` returns
            // as soon as setup finishes, and a dropped token would release the
            // lock while the window is still on screen — so the next launch
            // would open a second one. This task never completes.
            cx.spawn({
                // `handle` is `Copy`; only the entity needs cloning.
                let view = view.clone();
                async move |cx: &mut gpui_kit::AsyncApp| {
                    // `owner` is captured by the `move`, which is the point:
                    // it is alive for as long as this task is, and this task
                    // outlives the window.
                    while let Ok(request) = owner.requests.recv().await {
                        let reached = handle
                            .update(cx, |_, window, cx| {
                                view.update(cx, |view, cx| view.handoff(request.query, window, cx))
                            })
                            .is_ok();
                        if !reached {
                            break;
                        }
                    }
                }
            })
            .detach();

            // The first-run indexer's progress. One task for the life of the
            // window, awaiting a channel the worker thread feeds — the same
            // shape as the two loops above, and the reason a click only has to
            // spawn the child.
            cx.spawn({
                let view = view.clone();
                async move |cx: &mut gpui_kit::AsyncApp| {
                    let rx = view.update(cx, |v, _| v.first_run_rx.clone());
                    loop {
                        let Ok(event) = rx.recv().await else { break };
                        let reached = handle
                            .update(cx, |_, _, cx| {
                                view.update(cx, |view, cx| view.on_first_run(event, cx))
                            })
                            .is_ok();
                        if !reached {
                            break;
                        }
                    }
                }
            })
            .detach();

            // One foreground task owns the hotkey for the life of the app. It
            // awaits a channel the listener thread feeds, so it costs nothing
            // while the window is hidden.
            if let Some(hotkey) = hotkey {
                let presses = hotkey.presses();
                view.update(cx, |view, _| view.hotkey_handle = Some(hotkey));
                cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
                    while presses.recv().await.is_ok() {
                        // A closed window ends the loop; `Err` means the app is
                        // going away, not that this press was lost.
                        let toggled = handle
                            .update(cx, |_, window, cx| {
                                view.update(cx, |view, cx| view.toggle(window, cx))
                            })
                            .is_ok();
                        if !toggled {
                            break;
                        }
                    }
                })
                .detach();
            }

            // The app does not raise itself when the login item started it.
            // `activate` is what puts the window in front of the eyes that
            // asked for it — and at login nobody asked.
            if !hidden {
                cx.activate(true);
            }
        });
}

/// What the command line and the settings file together asked for.
struct Startup {
    db: PathBuf,
    query: String,
    hotkey: String,
    /// Started by the login item: off screen, and not taking focus.
    hidden: bool,
    /// Settings in the file that this build does not have. Reported in the
    /// window rather than swallowed — a misspelled key is otherwise
    /// indistinguishable from a setting that did not take effect.
    unknown_settings: Vec<String>,
}

fn parse_args() -> Startup {
    let mut db = None;
    let mut query = String::new();
    let mut hotkey: Option<String> = None;
    let mut hidden = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => {
                if let Some(v) = args.next() {
                    db = Some(PathBuf::from(v));
                }
            }
            "--query" | "-q" => {
                if let Some(v) = args.next() {
                    query = v;
                }
            }
            "--hotkey" => {
                if let Some(v) = args.next() {
                    hotkey = Some(v);
                }
            }
            // Passed by the login item. A launcher that appears at login has
            // to appear *behind* whatever the user is doing, which is the
            // whole of `docs/ROADMAP.md`'s A6.
            "--hidden" => hidden = true,
            "-h" | "--help" => {
                println!(
                    "fastfind-ui [--db DIR] [--query TEXT] [--hotkey SPEC] [--hidden]\n\n\
                     --hotkey   system-wide key, e.g. cmd+shift+space (default: {};\n\
                     \x20          the file <db>/config wins over this default)\n\
                     --hidden   start with the window off screen, and do not take focus",
                    hotkey::default_spec()
                );
                std::process::exit(0);
            }
            _ => {}
        }
    }
    let db = db.unwrap_or_else(default_db);
    let settings = fastfind_app::config::Config::load(&db);
    // Flag, then file, then default. The file is in the middle on purpose: a
    // one-off `--hotkey` has to be able to override what is configured, and
    // the login item runs with no arguments at all, so the file is the only
    // way it can be configured.
    let hotkey = hotkey
        .or(settings.hotkey)
        .unwrap_or_else(|| hotkey::default_spec().to_string());
    Startup {
        db,
        query,
        hotkey,
        hidden,
        unknown_settings: settings.unknown,
    }
}

struct FastFind {
    conn: Option<Conn>,
    input: Entity<InputState>,
    /// Shared with the list's render closure, which outlives the frame.
    results: Rc<Vec<SearchResult>>,
    list: UniformListScrollHandle,
    selected: usize,
    /// Set when the selection moves; the list scrolls on the next frame and
    /// then clears it, so user scrolling is not fought every frame.
    scroll_to: Option<usize>,
    nodes: usize,
    /// How many rows the query actually matched, when the engine counted them
    /// instead of ranking them. Zero for a ranked query, where the count is not
    /// known without scoring everything — that is why the status bar says
    /// "200+ shown" instead.
    matches: usize,
    /// The page is in index order, not ranked: a one-byte query. See
    /// `fastfind_core::eval::one_byte_name_query`.
    unranked: bool,
    took_ms: f64,
    mode: SearchMode,
    /// Set once, at startup, and never cleared: the hotkey did not register,
    /// the index is missing, the daemon would not start. All of these stay true
    /// for the life of the process, so a later success must not erase them.
    ///
    /// This used to share one slot with the query warning below, and
    /// `search()` cleared that slot on success — so the first keystroke deleted
    /// the only evidence of why the hotkey was dead, and the window went quiet.
    startup: Option<String>,
    /// The last thing that went wrong with a *query*: a warning from the
    /// engine, a filter it could not parse, a daemon that went away. Replaced
    /// on every search, because the next search answers this one.
    query_notice: Option<String>,
    /// The summoning key as the user reads it, when it registered.
    hotkey: Option<String>,
    hotkey_handle: Option<Hotkey>,
    settings: Option<settings::Settings>,
    searching: bool,
    query_revision: u64,
    connection_revision: u64,
    recovery_attempted: bool,
    /// A daemon that is still starting.
    ///
    /// Resuming a whole disk is not instant — 3.1M nodes takes ~20 s, most of
    /// it stat-ing every directory to find what changed. Waiting for that in
    /// the window's constructor meant the window did not exist yet, so a
    /// launcher summoned by a hotkey would do nothing for twenty seconds and
    /// then appear. The constructor now only takes the cheap path and hands
    /// the slow one to a thread; `run` collects the result and searches.
    pending: Option<Pending>,
    /// The last page came back shorter than `PAGE`: there is nothing after
    /// `results`, and asking again would return an empty page forever.
    exhausted: bool,
    /// Where the index lives. Kept because the first-run panel has to hand it
    /// to `fastfind index --db …`.
    db: PathBuf,
    /// The panel that replaces a dead window when there is no index yet.
    /// `None` once one exists — including on every run after the first.
    first_run: Option<first_run::Panel>,
    /// The worker thread's channel. The receiver is cloned out in `run` and
    /// drained by one task for the life of the window, so a click only has to
    /// spawn the child, not a listener.
    first_run_tx: async_channel::Sender<first_run::Event>,
    /// Cloned by `run` into the task that drains it. It lives in the view
    /// rather than being handed to `run` because `new` is what creates it and
    /// `run` only has the entity.
    first_run_rx: async_channel::Receiver<first_run::Event>,
    /// The last row the list actually painted, written by the render closure.
    ///
    /// This is how "the viewport has reached the end" gets from the element
    /// back to the view. The alternative — reading the scroll handle — means
    /// reproducing uniform_list's arithmetic on `last_item_size` and the
    /// viewport height, which is the element's business, not ours. The value
    /// is one frame behind; with `PREFETCH` rows of slack that cannot be seen.
    visible_end: Rc<Cell<usize>>,
}

impl FastFind {
    fn new(
        window: &mut Window,
        db: PathBuf,
        query: String,
        hotkey: Option<String>,
        startup_notice: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search files…"));
        if !query.is_empty() {
            // `set_value` suppresses the change event, so this does not fire a
            // search before the connection exists.
            input.update(cx, |state, cx| state.set_value(query.clone(), window, cx));
        }
        let (conn, pending, notice, first_run) = match connect_or_start(&db) {
            Connect::Ready(c) => (Some(c), None, None, None),
            Connect::Starting(rx) => (None, Some(rx), None, None),
            // Not a startup *problem*: a problem is something that is wrong.
            // This is a thing that has not happened yet, and the panel is where
            // it happens.
            Connect::NoIndex => (
                None,
                None,
                None,
                Some(first_run::Panel {
                    scope: first_run::Scope::Home,
                    content: false,
                    phase: first_run::Phase::Names,
                    progress: None,
                    content_progress: None,
                    running: false,
                    failed: None,
                }),
            ),
        };
        let (first_run_tx, first_run_rx) = async_channel::unbounded();
        let mut this = Self {
            conn,
            pending,
            db,
            first_run,
            first_run_tx,
            first_run_rx,
            input,
            results: Rc::new(Vec::new()),
            list: UniformListScrollHandle::new(),
            selected: 0,
            scroll_to: None,
            nodes: 0,
            matches: 0,
            unranked: false,
            took_ms: 0.0,
            mode: SearchMode::Filename,
            startup: startup_notice.or(notice),
            query_notice: None,
            hotkey,
            hotkey_handle: None,
            settings: None,
            searching: false,
            query_revision: 0,
            connection_revision: 0,
            recovery_attempted: false,
            exhausted: false,
            visible_end: Rc::new(Cell::new(0)),
        };

        // Typing is the only input event that matters, and it is the one event
        // the component does emit — no per-frame string comparison.
        cx.subscribe(&this.input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.search(cx);
            }
        })
        .detach();

        if let Some(rx) = this.pending.clone() {
            this.await_connection(rx, cx);
        }
        this.search(cx);
        this
    }

    /// Pick a scope on the first-run panel.
    fn choose_scope(&mut self, scope: first_run::Scope, cx: &mut Context<Self>) {
        if let Some(panel) = self.first_run.as_mut() {
            // Not while it runs: the root is already in the child's argv, and a
            // selection that changes the label but not the work is worse than
            // one that refuses to move.
            if panel.running {
                return;
            }
            panel.scope = scope;
            cx.notify();
        }
    }

    /// Turn the text pass on or off. Same refusal as the scope cards while
    /// something runs: the answer is already in the child's argv, and a checkbox
    /// that moves after the pass has started is a checkbox that lies about what
    /// is happening.
    fn toggle_content(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.first_run.as_mut() {
            if panel.running {
                return;
            }
            panel.content = !panel.content;
            cx.notify();
        }
    }

    /// Start `fastfind index` for the chosen scope.
    ///
    /// The child, not a call: the indexer is the CLI's own code path, and a
    /// second implementation of "walk the disk and build a snapshot" inside the
    /// window would be a second thing to get wrong. It is also what makes the
    /// progress number on screen the same number a terminal would print.
    fn start_first_run(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self.first_run.as_mut() else {
            return;
        };
        if panel.running {
            return;
        }
        let Some(root) = panel.scope.root(fastfind_app::paths::home().as_deref()) else {
            panel.failed = Some("no home directory".into());
            cx.notify();
            return;
        };
        panel.running = true;
        panel.failed = None;
        panel.progress = None;
        panel.content_progress = None;
        panel.phase = first_run::Phase::Names;
        let content = panel.content;

        let bin = match std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join(exe_name())))
            .filter(|b| b.exists())
        {
            Some(b) => b,
            None => {
                if let Some(panel) = self.first_run.as_mut() {
                    panel.running = false;
                    panel.failed =
                        Some("cannot find the `fastfind` binary next to this app".into());
                }
                cx.notify();
                return;
            }
        };
        let db = self.db.clone();
        let tx = self.first_run_tx.clone();
        std::thread::spawn(move || first_run::run(&bin, &db, &root, content, tx));
        cx.notify();
    }

    /// One event from the indexer.
    fn on_first_run(&mut self, event: first_run::Event, cx: &mut Context<Self>) {
        let Some(panel) = self.first_run.as_mut() else {
            return;
        };
        match event {
            first_run::Event::Progress(p) => {
                panel.progress = Some(p);
                cx.notify();
            }
            first_run::Event::Phase(phase) => {
                panel.phase = phase;
                // The name count belongs to the pass that just ended; leaving it
                // set would let `status_line` fall back to it if the content
                // pass never reports, and the two are not interchangeable.
                panel.progress = None;
                panel.content_progress = None;
                cx.notify();
            }
            first_run::Event::ContentProgress(p) => {
                panel.content_progress = Some(p);
                cx.notify();
            }
            first_run::Event::Failed(e) => {
                panel.running = false;
                panel.failed = Some(e);
                cx.notify();
            }
            first_run::Event::Finished => {
                panel.running = false;
                // The panel's job is done: from here the window is the window
                // it always was. It does not report a node count, because the
                // status bar reports the real one a moment later and two
                // sources for one number is one too many.
                self.first_run = None;
                self.reconnect(cx);
                cx.notify();
            }
        }
    }

    /// The hotkey's whole purpose: one key, either here or gone.
    ///
    /// Coming back keeps the query and the selection — a launcher that forgets
    /// what you typed the moment you look away cannot be used to continue a
    /// search. The text is selected so the first keystroke replaces it, which
    /// is the behaviour of every other launcher.
    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if summon::is_hidden() {
            self.reveal(window, cx);
        } else {
            summon::hide(window);
        }
    }

    /// Put the window in front of the eyes that asked for it.
    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        summon::show(window);
        window.activate_window();
        self.focus_input(window, cx);
        self.input
            .update(cx, |input, cx| input.select_all(window, cx));
        cx.notify();
    }

    /// A second launch asked for the window — see `single.rs`.
    ///
    /// This is the hotkey with a payload: a launch that carries `--query` puts
    /// its text in the box, which is what makes `fastfind-ui -q report`
    /// mean something when the app is already running.
    fn handoff(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        if !query.is_empty() && query != self.input.read(cx).value() {
            self.input
                .update(cx, |input, cx| input.set_value(query, window, cx));
            // `set_value` suppresses the change event, so the search a human
            // typing would have triggered has to be asked for explicitly.
            self.search(cx);
        }
        self.reveal(window, cx);
    }

    fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn clear_results(&mut self) {
        self.results = Rc::new(Vec::new());
        self.selected = 0;
        self.scroll_to = None;
        self.matches = 0;
        self.unranked = false;
        self.took_ms = 0.0;
        self.exhausted = false;
        self.visible_end.set(0);
    }

    fn await_connection(&mut self, rx: Pending, cx: &mut Context<Self>) {
        self.connection_revision += 1;
        let revision = self.connection_revision;
        cx.spawn(async move |this, cx| {
            let result = rx.recv().await;
            let _ = this.update(cx, |this, cx| {
                if revision != this.connection_revision {
                    return;
                }
                this.pending = None;
                match result {
                    Ok(Ok(conn)) => this.attach(conn, cx),
                    Ok(Err(e)) => {
                        this.query_notice = Some(e);
                        cx.notify();
                    }
                    Err(_) => {
                        this.query_notice =
                            Some("Could not connect to the index. Try again.".into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.conn = None;
        self.clear_results();
        self.query_notice = None;
        match connect_or_start(&self.db) {
            Connect::Ready(conn) => self.attach(conn, cx),
            Connect::Starting(rx) => {
                self.pending = Some(rx.clone());
                self.await_connection(rx, cx);
            }
            Connect::NoIndex => {
                self.query_notice =
                    Some("No index is available. Open Settings to build one.".into());
            }
        }
        cx.notify();
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        self.query_revision += 1;
        self.clear_results();
        self.query_notice = None;
        if self.first_run.is_some()
            || self.pending.is_some()
            || self.searching
            || self.settings.as_ref().is_some_and(|s| s.busy)
        {
            cx.notify();
            return;
        }
        if self.conn.is_none() {
            self.reconnect(cx);
            return;
        }
        self.run_query(0, cx);
    }

    /// Content snippets read files, so queries run off the UI thread. One
    /// connection has one request in flight. A changed query invalidates that
    /// reply and runs the latest input as soon as the connection returns.
    fn run_query(&mut self, offset: usize, cx: &mut Context<Self>) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let req = Request {
            query: self.input.read(cx).value().to_string(),
            mode: self.mode,
            limit: PAGE,
            offset,
            filters: Vec::new(),
            snippets: self.mode == SearchMode::FullText,
        };
        let empty_query = req.query.trim().is_empty();
        let revision = self.query_revision;
        let connection_revision = self.connection_revision;
        self.searching = true;
        let task = cx.background_executor().spawn(async move {
            let result = conn.send(&req);
            (conn, result)
        });
        cx.spawn(async move |this, cx| {
            let (conn, result) = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.connection_revision != connection_revision {
                    return;
                }
                this.searching = false;
                this.conn = Some(conn);
                if revision != this.query_revision {
                    this.search(cx);
                    return;
                }
                match result {
                    Ok(reply) if reply.ok => {
                        this.recovery_attempted = false;
                        this.nodes = reply.nodes;
                        this.query_notice = None;
                        if let Some(resp) = reply.response {
                            this.took_ms = resp.took_ms;
                            this.matches = resp.candidates;
                            this.unranked = resp.unranked;
                            this.exhausted = resp.results.len() < PAGE;
                            this.query_notice = resp.warnings.first().map(|warning| {
                                if warning.starts_with("no content index") {
                                    "File contents have not been indexed. Open Settings and choose Index file contents.".to_string()
                                } else { warning.clone() }
                            });
                            if offset == 0 {
                                this.results = Rc::new(if empty_query { Vec::new() } else { resp.results });
                                this.selected = 0;
                                this.scroll_to = Some(0);
                                this.visible_end.set(0);
                            } else {
                                Rc::make_mut(&mut this.results).extend(resp.results);
                            }
                        }
                    }
                    Ok(reply) => {
                        this.clear_results();
                        this.query_notice = Some(
                            reply
                                .error
                                .unwrap_or_else(|| "The search could not be completed.".into()),
                        );
                    }
                    Err(_) => {
                        this.conn = None;
                        this.clear_results();
                        if this.recovery_attempted {
                            this.query_notice = Some(
                                "The index service disconnected. Try connecting again.".into(),
                            );
                        } else {
                            this.recovery_attempted = true;
                            this.reconnect(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn attach(&mut self, conn: Conn, cx: &mut Context<Self>) {
        self.conn = Some(conn);
        self.pending = None;
        self.query_notice = None;
        self.search(cx);
    }

    fn maybe_page(&mut self, at: usize, cx: &mut Context<Self>) {
        if self.searching || !wants_more(self.results.len(), self.exhausted, at) {
            return;
        }
        self.run_query(self.results.len(), cx);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.results.is_empty() {
            return;
        }
        let last = self.results.len() - 1;
        let next = (self.selected as isize + delta).clamp(0, last as isize) as usize;
        if next == self.selected {
            return;
        }
        self.selected = next;
        self.scroll_to = Some(next);
        cx.notify();
        // Walking down with the arrow keys reaches the end of the page the
        // same way scrolling does, and it reaches it one row at a time — so
        // this is the path where an empty gap at the bottom is most visible.
        self.maybe_page(next, cx);
    }

    fn open_selected(&mut self) {
        if let Some(r) = self
            .results
            .get(self.selected)
            .filter(|r| !r.volume_missing)
        {
            open_path(&r.path);
        }
    }

    fn toggle_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = next_mode(self.mode);
        self.search(cx);
    }
}

/// What Tab switches to.
///
/// Two states, not three: the window is asking the user to choose between
/// *search names* and *search contents*, and those are the only two things a
/// launcher is choosing between. `Combined` still exists — the CLI names it
/// explicitly with `--mode combined`, and `SearchMode` keeps all three — but a
/// toggle with three stops and one word in the status bar is a toggle nobody
/// can predict, so the fused mode is not one of the stops.
///
/// The consequence is worth stating because it is visible: in `content` a word
/// that only appears in a file name returns nothing. That is the mode doing
/// what it says, and the status bar says `content` while it happens.
fn next_mode(mode: SearchMode) -> SearchMode {
    match mode {
        SearchMode::Filename => SearchMode::FullText,
        // `Combined` cannot be reached from here, but a window that somehow
        // starts in it must not get stuck outside the two states.
        _ => SearchMode::Filename,
    }
}

impl Render for FastFind {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let nodes = self.nodes;
        let took = self.took_ms;
        let mode = self.mode;
        let count = self.results.len();
        let more = !self.exhausted && count > 0;
        let selected = self.selected;
        let notice = self.query_notice.clone();
        let startup = self.startup.clone();
        let hotkey = self.hotkey.clone();
        let empty_query = self.input.read(cx).value().trim().is_empty();
        let results = Rc::clone(&self.results);
        let scroll_to = self.scroll_to.take();

        // The list has to be a direct child of the window's flex column.
        // Nested one level deeper — inside a `flex_1` wrapper — its measured
        // height comes out as zero and it paints nothing, because the
        // wrapper's `flex-basis: 0` is what the inner layout is measured
        // against.
        let visible_end = Rc::clone(&self.visible_end);
        let list = uniform_list("results", count, move |range, _window, _cx| {
            // The element knows which rows it is about to paint; the view does
            // not. Recording it here is cheaper than re-deriving it from the
            // scroll offset, and it is the only place the range exists.
            visible_end.set(range.end);
            range
                .map(|i| row(i, &results[i], i == selected))
                .collect::<Vec<_>>()
        })
        .flex_1()
        .track_scroll(&self.list)
        // Scrolling is the only way a mouse reaches the end of the list, so it
        // is where the next page is asked for. The handler runs before this
        // frame's layout, so `visible_end` is the previous frame's — with
        // `PREFETCH` rows of slack, a frame of lag cannot be reached.
        .on_scroll(cx.listener(|this, _, _window, cx| {
            let at = this.visible_end.get();
            this.maybe_page(at, cx);
        }));
        if let Some(target) = scroll_to {
            self.list.scroll_to_item(target, ScrollStrategy::Nearest);
        }

        // An empty list would take the space and say nothing, so the hint
        // replaces it rather than sitting above it.
        //
        // Three states, not two: while a daemon is being started there is
        // nothing to have matched *yet*, and "No matches" would be a lie about
        // a query that has not run.
        let starting = self.pending.is_some();
        // The first run takes the whole body. Not a modal over the search box:
        // there is nothing to search, so a search box above a panel that says
        // so is a field that swallows keystrokes and answers nothing.
        let first_run_panel = self.first_run.as_ref().map(|panel| {
            let scope_root = panel.scope.root(fastfind_app::paths::home().as_deref());
            let on_scope = cx.listener(|this, scope: &first_run::Scope, _window, cx| {
                this.choose_scope(*scope, cx)
            });
            let on_start = cx.listener(|this, _: &(), _window, cx| this.start_first_run(cx));
            let on_content = cx.listener(|this, _: &(), _window, cx| this.toggle_content(cx));
            let on_privacy = cx
                .listener(|_: &mut Self, _: &(), _window, _cx| first_run::open_privacy_settings());
            first_run::render(
                panel,
                scope_root.as_deref(),
                std::rc::Rc::new(move |scope, window, cx| on_scope(&scope, window, cx)),
                move |window, cx| on_content(&(), window, cx),
                move |window, cx| on_start(&(), window, cx),
                move |window, cx| on_privacy(&(), window, cx),
            )
            .into_any_element()
        });
        if self.settings.is_some() {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .bg(rgb(0x111318))
                .text_color(rgb(0xe6e8ec))
                .child(self.render_settings(cx))
                .into_any_element();
        }
        if let Some(panel) = first_run_panel {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .bg(rgb(0x111318))
                .text_color(rgb(0xe6e8ec))
                .child(panel)
                .into_any_element();
        }
        let body = if count == 0 {
            div()
                .flex_1()
                .p_4()
                .text_sm()
                .text_color(rgb(0x6b7280))
                .child(if self.searching {
                    "Searching…".to_string()
                } else {
                    empty_state(empty_query, starting, notice.as_deref())
                })
                .into_any_element()
        } else {
            list.into_any_element()
        };

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x111318))
            .text_color(rgb(0xe6e8ec))
            .child(
                // Search bar.
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(0x232733))
                    .child(
                        Icon::new(IconName::Search)
                            .size_4()
                            .text_color(rgb(0x6b7280)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .ml_2()
                            .child(Input::new(&self.input).appearance(false).bordered(false)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .ml_2()
                            .child(
                                control("mode-filename", "Names", false)
                                    .when(mode == SearchMode::Filename, |d| d.bg(rgb(0x263b59)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mode = SearchMode::Filename;
                                        this.search(cx);
                                    })),
                            )
                            .child(
                                control("mode-content", "Contents", false)
                                    .when(mode == SearchMode::FullText, |d| d.bg(rgb(0x263b59)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mode = SearchMode::FullText;
                                        this.search(cx);
                                    })),
                            ),
                    )
                    .child(control("open-settings", "Settings", false).ml_2().on_click(
                        cx.listener(|this, _, window, cx| this.open_settings(window, cx)),
                    )),
            )
            .child(body);

        if let Some(result) = self.results.get(self.selected) {
            root = root.child(
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(rgb(0x232733))
                    .text_xs()
                    .text_color(rgb(0xa8b4c8))
                    .child(result.path.clone()),
            );
        }
        if let Some(message) = notice.clone() {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(rgb(0x3a2226))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(rgb(0xfca5a5))
                            .child(message),
                    )
                    .when(
                        self.conn.is_none() && self.pending.is_none() && !self.searching,
                        |d| {
                            d.child(control("retry-connect", "Try again", false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.recovery_attempted = false;
                                    this.reconnect(cx);
                                }),
                            ))
                        },
                    ),
            );
        }
        // A startup problem is not a status line. It is true for the life of
        // the process, it is the answer to "why does the hotkey do nothing",
        // and it gets its own row so that neither the status bar's overflow nor
        // a later query warning can take it off screen.
        if let Some(problem) = startup {
            root = root.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .px_4()
                    .py_1()
                    .border_t_1()
                    .border_color(rgb(0x3a2226))
                    .bg(rgb(0x1c1417))
                    .text_xs()
                    .text_color(rgb(0xf87171))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(truncate(&problem, 140)),
            );
        }

        root.child(
            // Status bar.
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px_4()
                .py_1()
                .border_t_1()
                .border_color(rgb(0x232733))
                .text_xs()
                .text_color(rgb(0x8b93a7))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .gap_3()
                        .child(status_text(count, more, nodes, self.matches, self.unranked))
                        .child(format!("{:.1} ms", took))
                        .child(mode_label(mode)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .justify_end()
                        .gap_3()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .children(hotkey.map(|k| {
                            div()
                                .text_color(rgb(0x5f6a7d))
                                .child(format!("{k} to summon"))
                        }))
                        .child("↑↓ ⏎ · tab · esc"),
                ),
        )
        .on_action(cx.listener(|this, _: &MoveDown, _window, cx| this.move_selection(1, cx)))
        .on_action(cx.listener(|this, _: &MoveUp, _window, cx| this.move_selection(-1, cx)))
        .on_action(cx.listener(|this, _: &OpenSelected, _window, _cx| this.open_selected()))
        .on_action(cx.listener(|_this, _: &Dismiss, window, _cx| summon::hide(window)))
        .on_action(cx.listener(|this, _: &ToggleMode, _window, cx| this.toggle_mode(cx)))
        // The row menu. Each action names its own target, so there is no
        // "which row was clicked" state to get out of step with the list.
        .on_action(cx.listener(|_this, a: &OpenFile, _window, _cx| open_path(&a.path)))
        .on_action(cx.listener(|_this, a: &RevealInFinder, _window, _cx| reveal_path(&a.path)))
        .on_action(cx.listener(|_this, a: &OpenInTerminal, _window, _cx| open_in_terminal(&a.path)))
        .on_action(cx.listener(|_this, a: &CopyPath, _window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(a.text.to_string()));
        }))
        .on_action(cx.listener(|_this, a: &CopyName, _window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(a.text.to_string()));
        }))
        .into_any_element()
    }
}

fn row(index: usize, r: &SearchResult, selected: bool) -> impl IntoElement {
    let content_hit = r.matched.contains(&MatchedField::Content);
    let offline = r.volume_missing;
    let path = SharedString::from(r.path.clone());
    let full_path = path.clone();
    let menu_path = path.clone();
    let menu_name = SharedString::from(r.name.clone());
    div()
        .id(("row", index))
        .flex()
        .flex_col()
        .justify_center()
        .w_full()
        .h(px(if content_hit { 60.0 } else { ROW }))
        .px_4()
        .text_sm()
        .when(selected, |d| d.bg(rgb(0x1f2e43)))
        .hover(|d| d.bg(rgb(0x1b2433)))
        .tooltip(move |window, cx| Tooltip::new(full_path.clone()).build(window, cx))
        .on_click(move |_, _, _| {
            if !offline {
                open_path(&path);
            }
        })
        .context_menu(move |menu, _, _| row_menu(menu, menu_path.clone(), menu_name.clone()))
        .child(
            div()
                .flex()
                .items_center()
                .w_full()
                .gap_3()
                .child(
                    div()
                        .w(px(240.0))
                        .min_w_0()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(r.name.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(rgb(0xa1aec4))
                        .child(parent_location(&r.path)),
                )
                .when(offline, |d| {
                    d.child(div().text_xs().text_color(rgb(0xfbbf24)).child("offline"))
                })
                .child(
                    div()
                        .w(px(64.0))
                        .flex_shrink_0()
                        .text_right()
                        .text_color(rgb(0x91a0b6))
                        .child(match r.size {
                            Some(size) if !r.is_dir => human_bytes(size),
                            _ => String::new(),
                        }),
                ),
        )
        .when(content_hit, |d| {
            d.child(
                div()
                    .mt_1()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(rgb(0x9cbbad))
                    .child(
                        r.snippet
                            .as_deref()
                            .unwrap_or("Content match · preview unavailable")
                            .replace(['\n', '\r'], " "),
                    ),
            )
        })
}

fn parent_location(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let Some((parent, _)) = normalized.rsplit_once('/') else {
        return String::new();
    };
    let components: Vec<_> = parent.split('/').filter(|part| !part.is_empty()).collect();
    if components.len() > 3 {
        format!("…/{}", components[components.len() - 3..].join("/"))
    } else {
        parent.to_string()
    }
}

/// The left half of the status bar.
///
/// Two different claims, and the difference is the point. A ranked query has
/// only shown a *page* — "200+ shown" says so, and the "+" is the honest part.
/// A one-byte query ranks nothing and counts everything, so the count is the
/// answer and the page is where to start reading.
fn status_text(count: usize, more: bool, nodes: usize, matches: usize, unranked: bool) -> String {
    if unranked {
        format!(
            "{} of {} matches · unranked",
            num(count as u64),
            num(matches as u64)
        )
    } else {
        format!(
            "{}{} shown · {} indexed",
            num(count as u64),
            if more { "+" } else { "" },
            num(nodes as u64)
        )
    }
}

fn mode_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Filename => "filename",
        // The user-facing word for "search inside the files", not the enum's.
        // `fulltext` is the engine's name for it; nobody types `fulltext` into
        // a launcher and expects it to mean "look at the contents".
        SearchMode::FullText => "content",
        SearchMode::Combined => "combined",
    }
}

/// What an empty list should say.
///
/// "No matches" is a claim about the corpus, and there are two situations where
/// it is false: the query has not run yet, and the query ran but something it
/// needed was missing. The second one is the common case now that Tab leads to
/// `content` — pressing it without a content index returns nothing, and
/// "No matches" would say the word is not in any file when in fact no file was
/// ever read. The warning from the engine names the missing thing, so it is the
/// honest answer.
fn empty_state(empty_query: bool, starting: bool, notice: Option<&str>) -> String {
    if starting {
        "Starting the index — this takes a few seconds on a full disk.".to_string()
    } else if empty_query {
        "Type to search.".to_string()
    } else if let Some(n) = notice {
        n.to_string()
    } else {
        "No matches.".to_string()
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn human_bytes(v: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut f = v as f64;
    let mut i = 0;
    while f >= 1024.0 && i + 1 < UNITS.len() {
        f /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v} B")
    } else {
        format!("{f:.1} {}", UNITS[i])
    }
}

fn num(n: u64) -> String {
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

fn open_path(path: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("explorer").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(path).spawn();
}

/// Show the file in the file manager, selected.
///
/// This is the "jump to the folder it lives in" that a result list owes the
/// user: the row tells you a name, and the next question is always *where*.
/// Opening the parent folder is not the same thing — it loses which of the
/// forty files there you meant.
fn reveal_path(path: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("explorer")
        .arg(format!("/select,{path}"))
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // No portable "select this file"; the containing folder is the closest
        // honest answer.
        let dir = Path::new(path).parent().unwrap_or(Path::new(path));
        let _ = Command::new("xdg-open").arg(dir).spawn();
    }
}

/// Open a terminal at the file's directory.
fn open_in_terminal(path: &str) {
    let p = Path::new(path);
    // A file's "terminal here" is its directory; a directory's is itself.
    let dir = if p.is_dir() {
        p
    } else {
        p.parent().unwrap_or(p)
    };
    #[cfg(target_os = "macos")]
    let _ = Command::new("open")
        .arg("-a")
        .arg("Terminal")
        .arg(dir)
        .spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("cmd")
        .arg("/c")
        .arg("start")
        .arg("cmd")
        .arg("/k")
        .arg("cd")
        .arg("/d")
        .arg(dir)
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("x-terminal-emulator").arg(dir).spawn();
}

/// The right-click menu for one row.
///
/// Built per row rather than once, because every item carries that row's path.
/// The order is the order of the questions a person asks: *open it*, *where is
/// it*, *put its name somewhere*.
fn row_menu(menu: PopupMenu, path: SharedString, name: SharedString) -> PopupMenu {
    menu.menu("Open", Box::new(OpenFile { path: path.clone() }))
        .menu(
            "Reveal in Finder",
            Box::new(RevealInFinder { path: path.clone() }),
        )
        .menu(
            "Open in Terminal",
            Box::new(OpenInTerminal { path: path.clone() }),
        )
        .separator()
        .menu("Copy Path", Box::new(CopyPath { text: path }))
        .menu("Copy Name", Box::new(CopyName { text: name }))
}

/// A daemon connection that is being established on another thread.
type Pending = async_channel::Receiver<Result<Conn, String>>;

/// Connect to a running daemon, or start one from the index on disk.
///
/// A UI that says "start the daemon first" is a UI that most people never get
/// past. The daemon outlives this window on purpose: quitting the window and
/// reopening it is then instant.
///
/// Returns the connection if there is one already, or a receiver for one that
/// is being started. The split is what keeps the window instant: `Conn::open`
/// on a warm daemon is a socket connect, while *starting* one means resuming a
/// multi-million-node index.
fn connect_or_start(db: &Path) -> Connect {
    let dir = find_index_dir(db, None);
    // The daemon's endpoint is the *database*: it serves every volume indexed
    // under it. `dir` is only used to answer "is there anything indexed at all".
    if let Ok(c) = Conn::open(db) {
        return Connect::Ready(c);
    }
    if !has_native(&dir) {
        return Connect::NoIndex;
    }

    let (tx, rx) = async_channel::bounded(1);
    let db = db.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(start_daemon(&db));
    });
    Connect::Starting(rx)
}

/// What `connect_or_start` found.
///
/// `NoIndex` used to be a string in the third slot of a tuple, which meant the
/// window could only render it — a sentence with a shell command in it, on the
/// screen of somebody who installed an app. It is a variant now because it has
/// a *response*: the first-run panel, which is the only place in this program
/// that can turn "nothing to search" into "there is".
enum Connect {
    Ready(Conn),
    Starting(Pending),
    NoIndex,
}

/// Start a daemon for a database and wait until it answers.
///
/// Runs on its own thread, so the timeout below is a bound on how long the
/// *thread* waits, not how long the window takes to appear. It is generous
/// because the work is: 3.1M nodes resume in ~20 s, and a cold page cache on a
/// spinning disk would be slower than that.
fn start_daemon(db: &Path) -> Result<Conn, String> {
    let bin = cli_binary()?;
    std::fs::create_dir_all(db).map_err(|e| format!("Cannot open the index folder: {e}"))?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(db.join("service.log"))
        .map_err(|e| format!("Cannot write the index service log: {e}"))?;
    let mut child = Command::new(&bin)
        .arg("serve")
        .arg("--db")
        .arg(db)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(log))
        .spawn()
        .map_err(|e| format!("Cannot start the index service: {e}"))?;

    // 90 s. The daemon's own first act is to reconcile the disk, and the index
    // it is reconciling is now every disk rather than one folder.
    for _ in 0..900 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(c) = Conn::open(db) {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(c);
        }
        if child
            .try_wait()
            .ok()
            .flatten()
            .is_some_and(|status| !status.success())
        {
            return Err(
                "The index service could not start. Try again or rebuild the index in Settings."
                    .into(),
            );
        }
    }
    Err("The index could not be opened. Try again or rebuild it in Settings.".to_string())
}

fn cli_binary() -> Result<PathBuf, String> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(exe_name())))
        .filter(|bin| bin.exists())
        .ok_or_else(|| "The indexing component is missing. Reinstall FastFind.".to_string())
}

fn control(
    id: impl Into<gpui_kit::ElementId>,
    label: &str,
    disabled: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(rgb(0x394357))
        .text_sm()
        .text_color(if disabled {
            rgb(0x647086)
        } else {
            rgb(0xdbe3f0)
        })
        .when(!disabled, |d| {
            d.cursor_pointer().hover(|d| d.bg(rgb(0x263247)))
        })
        .child(label.to_string())
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "fastfind.exe"
    } else {
        "fastfind"
    }
}

/// Whether the page after the rows we hold is worth asking for.
///
/// Split out of `maybe_page` because it is arithmetic with three ways to be
/// wrong and no way to see it: too eager and every frame asks the daemon for
/// the same page; too shy by one row and the list ends early with nothing on
/// screen saying why. The transport around it needs a live daemon, so the test
/// covers this and the wire is covered by the CLI's own tests.
fn wants_more(held: usize, exhausted: bool, at: usize) -> bool {
    !exhausted && held >= PAGE && at + PREFETCH >= held
}

#[cfg(test)]
mod menu {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{point, Modifiers, MouseButton};
    use std::cell::RefCell;

    /// A row, and a record of what its menu asked for.
    ///
    /// The three shell commands are one-liners around `Command::new`; the part
    /// that can break silently is whether a right click opens the menu at all,
    /// and whether the item that fires names the row it was opened on. So the
    /// handlers here record instead of launching — a test that opens Finder
    /// would be a worse bug than the one this is looking for.
    struct Harness {
        seen: Rc<RefCell<Vec<String>>>,
    }

    impl Render for Harness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(row(0, &fixture(), false))
                .on_action(cx.listener(|this, a: &RevealInFinder, _w, _cx| {
                    this.seen.borrow_mut().push(format!("reveal {}", a.path));
                }))
                .on_action(cx.listener(|this, a: &OpenInTerminal, _w, _cx| {
                    this.seen.borrow_mut().push(format!("terminal {}", a.path));
                }))
                .on_action(cx.listener(|this, a: &CopyPath, _w, _cx| {
                    this.seen.borrow_mut().push(format!("path {}", a.text));
                }))
                .on_action(cx.listener(|this, a: &CopyName, _w, _cx| {
                    this.seen.borrow_mut().push(format!("name {}", a.text));
                }))
        }
    }

    fn fixture() -> SearchResult {
        SearchResult {
            file_id: 1,
            name: "report.md".into(),
            path: "/Users/alice/Documents/report.md".into(),
            score: 1.0,
            native_score: Some(97),
            matched: vec![MatchedField::Name],
            snippet: None,
            size: Some(2048),
            modified_at: Some(0),
            is_dir: false,
            volume_missing: false,
        }
    }

    /// The harness draws one row at the top of a maximised window, so a point
    /// inside it is a fixed offset rather than a lookup.
    fn on_the_row() -> gpui_kit::Point<gpui_kit::Pixels> {
        point(px(120.), px(13.))
    }

    /// Right-click through the native pointer path, the way a person does.
    ///
    /// Not `right_click(id)`: that needs the element to be observable, and
    /// making production rows observable just for a test would be a change to
    /// the thing under test.
    fn right_click_the_row(vx: &mut gpui_kit::VisualTestContext) {
        let at = on_the_row();
        vx.simulate_mouse_move(at, None, Modifiers::default());
        vx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
        vx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
        vx.update(|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn right_click_opens_the_row_menu(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (_view, vx) = cx.add_window_view({
            let seen = seen.clone();
            move |_, _| Harness { seen }
        });
        vx.update(|window, cx| window.render_frame(cx));

        // Nothing is open until it is asked for. Without this the assertions
        // below would pass on a menu that was always on screen.
        assert!(
            vx.update(|window, _| window.try_find_by_label("Copy Path").is_none()),
            "the menu was on screen before the row was right-clicked"
        );

        right_click_the_row(vx);

        for label in [
            "Open",
            "Reveal in Finder",
            "Open in Terminal",
            "Copy Path",
            "Copy Name",
        ] {
            assert!(
                vx.update(|window, _| window.try_find_by_label(label).is_some()),
                "the row menu is missing {label:?}"
            );
        }
    }

    #[gpui_kit::test]
    fn a_menu_item_carries_the_row_it_was_opened_on(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (_view, vx) = cx.add_window_view({
            let seen = seen.clone();
            move |_, _| Harness { seen }
        });
        vx.update(|window, cx| window.render_frame(cx));
        right_click_the_row(vx);

        // Click the item, not the action: this is the chain a person takes —
        // right click, menu, item — and it has to end at a handler holding the
        // path the row was showing.
        let item = vx
            .update(|window, _| {
                window
                    .find_by_label("Reveal in Finder")
                    .path()
                    .last()
                    .cloned()
            })
            .expect("the menu item has an element id");
        vx.update(|window, cx| window.click(item, cx));
        vx.update(|window, cx| window.render_frame(cx));

        assert_eq!(
            seen.borrow().as_slice(),
            ["reveal /Users/alice/Documents/report.md"]
        );
    }
}

#[cfg(test)]
mod paging {
    use super::*;

    #[test]
    fn a_full_page_does_not_page_again_while_the_top_is_visible() {
        // 200 rows held, 25 on screen: there is nothing to fetch yet, and
        // fetching here is the bug that would ask on every frame.
        assert!(!wants_more(PAGE, false, 0));
        assert!(!wants_more(PAGE, false, PAGE / 2));
    }

    #[test]
    fn the_last_rows_of_a_page_ask_for_the_next_one() {
        assert!(wants_more(PAGE, false, PAGE));
        assert!(wants_more(PAGE, false, PAGE - PREFETCH));
        // One row short of the prefetch window is still nothing to do.
        assert!(!wants_more(PAGE, false, PAGE - PREFETCH - 1));
    }

    #[test]
    fn a_short_page_is_the_whole_answer() {
        // The first reply was shorter than a page, so `search` marked the list
        // exhausted; reaching the end of it must not ask for page two.
        assert!(!wants_more(PAGE, true, PAGE));
        assert!(!wants_more(0, true, 0));
    }

    #[test]
    fn a_list_shorter_than_a_page_never_pages() {
        // Belt and braces: even with `exhausted` unset, 5 rows is the whole
        // answer and a request for offset 5 would only confirm it.
        assert!(!wants_more(5, false, 5));
    }
}

/// The half of pagination that `wants_more` cannot answer: does scrolling the
/// real list actually move the number the decision is made from?
///
/// `visible_end` is written by the list's paint closure and read by the scroll
/// handler, and both halves are GPUI behaviour rather than ours. A unit test of
/// `wants_more` passes happily while `visible_end` stays at 0 forever, which
/// would mean the list never asks for page two — the exact failure this round
/// was supposed to fix.
#[cfg(test)]
mod scroll_pages {
    use super::*;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};

    fn result(i: usize) -> SearchResult {
        SearchResult {
            file_id: i as u64,
            name: format!("file{i:03}.txt"),
            path: format!("/tmp/file{i:03}.txt"),
            score: 1.0,
            native_score: Some(97),
            matched: vec![MatchedField::Name],
            snippet: None,
            size: Some(1),
            modified_at: Some(0),
            is_dir: false,
            volume_missing: false,
        }
    }

    /// A view holding exactly one full page, and no connection.
    ///
    /// Built field by field rather than through `FastFind::new`, which calls
    /// `connect_or_start` — that would try to spawn a daemon inside a unit
    /// test. `conn: None` is also what keeps `maybe_page` from sending: this
    /// test is about the scroll reaching the decision, not about the wire.
    fn one_page(window: &mut Window, cx: &mut Context<FastFind>) -> FastFind {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search files…"));
        let (first_run_tx, first_run_rx) = async_channel::unbounded();
        FastFind {
            conn: None,
            pending: None,
            db: PathBuf::from("/nonexistent"),
            first_run: None,
            first_run_tx,
            first_run_rx,
            input,
            results: Rc::new((0..PAGE).map(result).collect()),
            list: UniformListScrollHandle::new(),
            selected: 0,
            scroll_to: None,
            nodes: 0,
            matches: 0,
            unranked: false,
            took_ms: 0.0,
            mode: SearchMode::Filename,
            startup: None,
            query_notice: None,
            hotkey: None,
            hotkey_handle: None,
            settings: None,
            searching: false,
            query_revision: 0,
            connection_revision: 0,
            recovery_attempted: false,
            exhausted: false,
            visible_end: Rc::new(Cell::new(0)),
        }
    }

    #[gpui_kit::test]
    fn scrolling_to_the_end_is_what_asks_for_the_next_page(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(one_page);
        vx.update(|window, cx| window.render_frame(cx));

        let first = vx.update(|_, cx| view.read(cx).visible_end.get());
        assert!(
            first > 0,
            "the list painted no rows at all, so `visible_end` is never set"
        );
        assert!(
            first < PAGE,
            "one screen cannot show all {PAGE} rows; reported {first}"
        );
        assert!(
            !wants_more(PAGE, false, first),
            "a page was due before anything was scrolled ({first} of {PAGE})"
        );

        // Far enough that no window height could still show the top.
        //
        // `simulate_scroll` lives on `TestApp`, which this context does not
        // reach, so the event is dispatched through the same public door
        // `simulate_mouse_move` uses.
        vx.simulate_event(ScrollEvent {
            position: point(px(120.), px(120.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-40_000.))),
            modifiers: Default::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        vx.update(|window, cx| window.render_frame(cx));

        let at_end = vx.update(|_, cx| view.read(cx).visible_end.get());
        assert!(
            wants_more(PAGE, false, at_end),
            "scrolled to the end and the list still reports {at_end} of {PAGE} rows, \
             so the next page would never be asked for"
        );
    }
}

/// The Tab toggle is two states, and it is a pure function so the test can
/// reach it.
///
/// The interesting failure is not "Tab does nothing" — that one is visible in a
/// second. It is "Tab moves between two modes that both search names", which
/// looks like a working toggle and silently makes the content index unreachable
/// from the window.
/// The first run: what the window decides, and what it does with the answer.
///
/// The panel's buttons are not asserted by finding them. GPUI's test harness
/// only sees elements that opt into observation (`.test_support()`), and this
/// project does not opt production elements in for the sake of a test — the row
/// menu is tested by clicking a point instead, and the same reasoning applies
/// here. So this covers the halves that can be wrong invisibly: the decision to
/// show the panel at all, and the state machine that ends it.
#[cfg(test)]
mod first_run_flow {
    use super::*;
    use gpui_kit::test::TestWindowExt as _;

    /// A view with a first-run panel and no connection, built field by field:
    /// `FastFind::new` would call `connect_or_start`, which can spawn a daemon.
    fn with_panel(window: &mut Window, cx: &mut Context<FastFind>) -> FastFind {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search files…"));
        let (first_run_tx, first_run_rx) = async_channel::unbounded();
        FastFind {
            conn: None,
            pending: None,
            db: PathBuf::from("/nonexistent"),
            first_run: Some(first_run::Panel {
                scope: first_run::Scope::Home,
                content: false,
                phase: first_run::Phase::Names,
                progress: None,
                content_progress: None,
                running: false,
                failed: None,
            }),
            first_run_tx,
            first_run_rx,
            input,
            results: Rc::new(Vec::new()),
            list: UniformListScrollHandle::new(),
            selected: 0,
            scroll_to: None,
            nodes: 0,
            matches: 0,
            unranked: false,
            took_ms: 0.0,
            mode: SearchMode::Filename,
            startup: None,
            query_notice: None,
            hotkey: None,
            hotkey_handle: None,
            settings: None,
            searching: false,
            query_revision: 0,
            connection_revision: 0,
            recovery_attempted: false,
            exhausted: false,
            visible_end: Rc::new(Cell::new(0)),
        }
    }

    /// The decision the whole round turns on: a database with nothing indexed
    /// in it is a *first run*, not an error.
    ///
    /// It used to be a string — `run: fastfind index --all --db …` — rendered
    /// in red on the screen of somebody who installed an app and has no
    /// terminal to type it in.
    #[test]
    fn a_database_with_no_index_is_a_first_run_and_not_an_error() {
        let base = std::env::temp_dir().join(format!("ff-ui-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        match connect_or_start(&base) {
            Connect::NoIndex => {}
            Connect::Ready(_) => panic!("a daemon answered for an empty database"),
            Connect::Starting(_) => panic!("it tried to start a daemon over no index"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_late_connection_runs_the_latest_query_and_clears_stale_results(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        cx.update(gpui_kit::init);
        let db = std::env::temp_dir().join(format!("ff-ui-late-connect-{}", std::process::id()));
        std::fs::create_dir_all(&db).unwrap();
        let mut builder = fastfind_core::IndexBuilder::new(4, 1, b'/');
        builder.upsert(1, 1, "/", 0, 0, 0, fastfind_core::model::ATTR_DIRECTORY);
        builder.upsert(2, 1, "old.txt", 1, 0, 0, 0);
        builder.upsert(3, 1, "latest.txt", 1, 0, 0, 0);
        let live = Arc::new(fastfind_core::LiveIndex::new(builder.finish()));
        let server_db = db.clone();
        let server = std::thread::spawn(move || {
            fastfind_app::ipc::serve(
                live,
                None,
                &server_db,
                fastfind_app::ipc::ServeOptions {
                    idle_exit: Some(Duration::from_secs(10)),
                    on_exit: None,
                },
            )
            .unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while fastfind_app::ipc::probe(&fastfind_app::ipc::endpoint(&db)).is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let (view, vx) = cx.add_window_view(with_panel);
        let (tx, rx) = async_channel::bounded(1);
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.db = db.clone();
                view.first_run = None;
                view.pending = Some(rx.clone());
                view.input
                    .update(cx, |input, cx| input.set_value("old", window, cx));
                view.await_connection(rx, cx);
            })
        });
        tx.send_blocking(Ok(Conn::open(&db).unwrap())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            vx.run_until_parked();
            if vx.update(|_, cx| view.read(cx).results.len() == 1) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the late connection was never attached"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.input
                    .update(cx, |input, cx| input.set_value("latest", window, cx));
                view.search(cx);
                assert!(view.results.is_empty(), "old rows survived a new query");
                view.input
                    .update(cx, |input, cx| input.set_value("old", window, cx));
                view.search(cx);
                view.input
                    .update(cx, |input, cx| input.set_value("latest", window, cx));
                view.search(cx);
            })
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            vx.run_until_parked();
            if vx.update(|_, cx| {
                view.read(cx)
                    .results
                    .first()
                    .is_some_and(|r| r.name == "latest.txt")
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "an obsolete reply replaced the latest query"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                view.search(cx);
            })
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            vx.run_until_parked();
            if vx.update(|_, cx| !view.read(cx).searching) {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            vx.update(|_, cx| view.read(cx).results.is_empty()),
            "an empty search displayed arbitrary files"
        );
        assert_eq!(vx.update(|_, cx| view.read(cx).nodes), 3);
        fastfind_app::ipc::shutdown(&db).unwrap();
        server.join().unwrap();
        std::fs::remove_dir_all(db).unwrap();
    }

    /// Drawing the panel must not panic.
    ///
    /// Not a layout assertion — a smoke test with teeth: `render` builds the
    /// callbacks, the scope rows and the button on every frame, and anything
    /// that panics in there takes the whole window down. A first run that
    /// crashes is worse than the dead end this replaces, because the dead end
    /// at least explains itself.
    #[gpui_kit::test]
    fn the_panel_renders_without_taking_the_window_down(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (_view, vx) = cx.add_window_view(with_panel);
        // Three frames: the first lays out, the second re-renders from the same
        // state, and the third is after a state change — the shape a click
        // produces.
        vx.update(|window, cx| window.render_frame(cx));
        vx.update(|window, cx| window.render_frame(cx));
        vx.update(|_, cx| {
            _view.update(cx, |v, cx| {
                v.on_first_run(
                    first_run::Event::Progress(first_run::Progress {
                        files: 12,
                        dirs: 3,
                        ms: 250,
                    }),
                    cx,
                )
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
    }

    /// A failure is a failure: the panel stays, says what happened, and stops
    /// claiming to be working. A stale "Indexing…" beside an error is how a
    /// first run turns into a hang nobody can explain.
    #[gpui_kit::test]
    fn a_failed_index_leaves_the_panel_saying_so(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(with_panel);
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.first_run.as_mut().unwrap().running = true;
                v.on_first_run(first_run::Event::Failed("disk full".into()), cx);
            });
        });
        let (running, failed) = vx.update(|_, cx| {
            let p = view
                .read(cx)
                .first_run
                .as_ref()
                .expect("the panel must stay");
            (p.running, p.failed.clone())
        });
        assert!(!running, "it still claims to be indexing");
        assert_eq!(failed.as_deref(), Some("disk full"));
    }

    /// ...and success ends it. The panel's whole job is to make itself
    /// unnecessary.
    #[gpui_kit::test]
    fn a_finished_index_takes_the_panel_away(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(with_panel);
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.first_run.as_mut().unwrap().running = true;
                v.on_first_run(first_run::Event::Finished, cx);
            });
        });
        assert!(
            vx.update(|_, cx| view.read(cx).first_run.is_none()),
            "the panel outlived the index it exists to build"
        );
    }

    /// Progress replaces the previous number rather than accumulating: it is a
    /// snapshot of what the indexer last said, not a counter.
    #[gpui_kit::test]
    fn progress_is_what_the_indexer_last_said(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(with_panel);
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                for (files, dirs, ms) in [(10, 1, 0), (900, 40, 250), (4_000, 120, 500)] {
                    v.on_first_run(
                        first_run::Event::Progress(first_run::Progress { files, dirs, ms }),
                        cx,
                    );
                }
            });
        });
        let p = vx.update(|_, cx| view.read(cx).first_run.as_ref().unwrap().progress.unwrap());
        assert_eq!((p.files, p.dirs, p.ms), (4_000, 120, 500));
    }

    /// A scope click is ignored while the indexer runs. The root is already in
    /// the child's argv, so a selection that moved the highlight but not the
    /// work would be a lie the progress bar then contradicts.
    #[gpui_kit::test]
    fn a_scope_click_does_nothing_while_indexing(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(with_panel);
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.first_run.as_mut().unwrap().running = true;
                v.choose_scope(first_run::Scope::WholeDisk, cx);
            });
        });
        assert_eq!(
            vx.update(|_, cx| view.read(cx).first_run.as_ref().unwrap().scope),
            first_run::Scope::Home
        );
    }

    /// The text pass takes the panel over: heading, line, and no name count left
    /// behind. A phase change that kept `progress` would let the content
    /// heading sit above a number about the pass that already finished.
    #[gpui_kit::test]
    fn the_second_pass_takes_the_panel_over(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(with_panel);
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let panel = v.first_run.as_mut().unwrap();
                panel.content = true;
                panel.running = true;
                panel.progress = Some(first_run::Progress {
                    files: 9_000,
                    dirs: 400,
                    ms: 30_000,
                });
                v.on_first_run(first_run::Event::Phase(first_run::Phase::Content), cx);
            });
        });
        let panel = vx.update(|_, cx| {
            let p = view.read(cx).first_run.as_ref().unwrap();
            (p.phase, p.progress, p.status_line())
        });
        assert_eq!(panel.0, first_run::Phase::Content);
        assert!(panel.1.is_none(), "the name count outlived its pass");
        assert_eq!(panel.2, "Reading file contents…");

        // And a report from the new pass lands where the line reads from.
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.on_first_run(
                    first_run::Event::ContentProgress(first_run::ContentProgress {
                        considered: 1_234,
                        indexed: 1_200,
                        total: 58_900,
                        ms: 12_400,
                    }),
                    cx,
                );
            });
        });
        assert_eq!(
            vx.update(|_, cx| view.read(cx).first_run.as_ref().unwrap().status_line()),
            "1,234 of 58,900 files read · 12 s"
        );
    }

    /// Same rule as the scope cards: the answer is already in the child's argv,
    /// so a checkbox that moves mid-pass would be describing work it did not
    /// change.
    #[gpui_kit::test]
    fn the_content_checkbox_does_nothing_while_indexing(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(with_panel);
        vx.update(|_, cx| {
            view.update(cx, |v, cx| {
                // Before: it flips.
                v.toggle_content(cx);
                assert!(v.first_run.as_ref().unwrap().content);
                // During: it does not.
                v.first_run.as_mut().unwrap().running = true;
                v.toggle_content(cx);
            });
        });
        assert!(vx.update(|_, cx| view.read(cx).first_run.as_ref().unwrap().content));
    }
}

#[cfg(test)]
mod mode_toggle {
    use super::*;

    #[test]
    fn tab_goes_from_names_to_contents_and_back() {
        assert_eq!(next_mode(SearchMode::Filename), SearchMode::FullText);
        assert_eq!(next_mode(SearchMode::FullText), SearchMode::Filename);
    }

    #[test]
    fn a_window_in_the_fused_mode_returns_to_names() {
        // `Combined` is reachable only through the CLI now, so this is the
        // escape hatch rather than a state anyone lands in: the point is that
        // no mode can trap the toggle outside the two stops.
        assert_eq!(next_mode(SearchMode::Combined), SearchMode::Filename);
    }

    #[test]
    fn an_empty_list_says_why_it_is_empty() {
        // The one that matters after this round: Tab leads to `content`, and
        // without a content index every query returns nothing. "No matches"
        // would blame the corpus for a missing index.
        assert_eq!(
            empty_state(
                false,
                false,
                Some("no content index; build one with `fastfind content`")
            ),
            "no content index; build one with `fastfind content`"
        );
        assert_eq!(empty_state(false, false, None), "No matches.");
        // The other two states outrank it: a query that has not run has no
        // notice worth showing, and an empty box is not an empty result.
        assert_eq!(
            empty_state(true, false, Some("no content index")),
            "Type to search."
        );
        assert_eq!(
            empty_state(false, true, Some("no content index")),
            "Starting the index — this takes a few seconds on a full disk."
        );
    }

    #[test]
    fn the_status_bar_tells_a_page_apart_from_a_count() {
        // A ranked query has not counted anything, so it must not imply it has.
        assert_eq!(
            status_text(200, true, 3_070_499, 0, false),
            "200+ shown · 3,070,499 indexed"
        );
        // The last page: nothing more to ask for, so no "+".
        assert_eq!(
            status_text(37, false, 3_070_499, 0, false),
            "37 shown · 3,070,499 indexed"
        );
        // A one-byte query: the count is the answer, and the page is a slice of
        // it. "20 of 2,018,167" cannot be misread as "20 matched".
        assert_eq!(
            status_text(20, true, 3_070_499, 2_018_167, true),
            "20 of 2,018,167 matches · unranked"
        );
    }

    #[test]
    fn the_status_bar_says_content_not_fulltext() {
        // The label is what tells the user why a filename-only word returned
        // nothing. `fulltext` is the engine's word, not theirs.
        assert_eq!(mode_label(SearchMode::FullText), "content");
        assert_eq!(mode_label(SearchMode::Filename), "filename");
    }
}
