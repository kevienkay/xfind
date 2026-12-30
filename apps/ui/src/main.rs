//! Desktop search over the local index service.
//!
//! Connections are attached when they become available, including after a
//! first-run build or a service restart. Queries run in the background so
//! reading content snippets never blocks text input. A revision prevents an
//! older reply from replacing the current query.

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod appearance;
mod controls;
mod documents;
mod filters;
mod first_run;
mod hotkey;
mod i18n;
mod job_process;
mod metrics;
mod probe;
mod results;
mod searches;
mod settings;
mod summon;
mod tray;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use appearance::Palette;
use gpui_kit::assets::Assets;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::*;
use gpui_kit::Focusable;
use gpui_kit::{
    div, px, size, uniform_list, App, Bounds, ClipboardItem, Context, Entity, KeyBinding,
    ScrollStrategy, SharedString, UniformListScrollHandle, Window, WindowBounds, WindowOptions,
};

use fastfind_app::ipc::{Conn, Request};
use fastfind_app::lock::{LockError, VolumeLock};
use fastfind_app::paths::{default_db, find_index_dir, has_native, indexed_volumes, native_dir};
use fastfind_app::process::background_command;
use fastfind_app::single;
#[cfg(test)]
use fastfind_app::MatchedField;
use fastfind_app::{SearchMode, SearchResult};

use hotkey::Hotkey;
use i18n::{t, tf, Key};

const ROW: f32 = 32.0;
const SERVICE_START_TIMEOUT: Duration = Duration::from_secs(600);

const APP_ICON: &[u8] = include_bytes!("../../../assets/branding/wingfind.png");

fn brand_icon() -> gpui_kit::Img {
    static ICON: LazyLock<Arc<gpui_kit::Image>> = LazyLock::new(|| {
        Arc::new(gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Png,
            APP_ICON.to_vec(),
        ))
    });
    gpui_kit::img(Arc::clone(&ICON))
}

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
    [
        MoveUp,
        MoveDown,
        PageUp,
        PageDown,
        OpenSelected,
        Dismiss,
        ToggleMode,
        FocusNext,
        FocusPrevious,
        FocusSearch,
        ShowSettings,
        RevealSelected,
        CopySelectedPath,
        RenameSelected,
        ToggleFilePreview
    ]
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
struct RenameFile {
    path: SharedString,
}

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

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct SelectResult {
    index: usize,
    revision: u64,
    open: bool,
    toggle: bool,
    extend: bool,
}

fn bind_search_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("alt-p", ToggleFilePreview, Some("Input")),
        KeyBinding::new("f2", RenameSelected, Some("Input")),
        KeyBinding::new("enter", OpenSelected, Some("Input")),
        KeyBinding::new("up", MoveUp, Some("Input")),
        KeyBinding::new("down", MoveDown, Some("Input")),
        KeyBinding::new("pageup", PageUp, Some("Input")),
        KeyBinding::new("pagedown", PageDown, Some("Input")),
        KeyBinding::new("escape", Dismiss, Some("Input")),
        KeyBinding::new("ctrl-tab", ToggleMode, Some("WingFind")),
        KeyBinding::new("tab", FocusNext, Some("WingFind")),
        KeyBinding::new("shift-tab", FocusPrevious, Some("WingFind")),
        KeyBinding::new("tab", FocusNext, Some("Input")),
        KeyBinding::new("shift-tab", FocusPrevious, Some("Input")),
    ]);
    let (find, settings, reveal, copy) = if cfg!(target_os = "macos") {
        ("cmd-f", "cmd-,", "cmd-enter", "cmd-shift-c")
    } else {
        ("ctrl-f", "ctrl-,", "ctrl-enter", "ctrl-shift-c")
    };
    cx.bind_keys([
        KeyBinding::new(find, FocusSearch, Some("WingFind")),
        KeyBinding::new(settings, ShowSettings, Some("WingFind")),
        KeyBinding::new(reveal, RevealSelected, Some("WingFind")),
        KeyBinding::new(copy, CopySelectedPath, Some("WingFind")),
        KeyBinding::new(reveal, RevealSelected, Some("Input")),
        KeyBinding::new("escape", Dismiss, Some("WingFind")),
    ]);
}

fn main() {
    let Startup {
        db,
        query,
        hotkey: hotkey_spec,
        hidden,
        unknown_settings,
    } = parse_args();
    // Before anything can put a word on screen or in a log a user reads.
    // `language = system` (or no setting) follows the OS locale.
    i18n::set(i18n::resolve(
        fastfind_app::config::Config::load(&db).language.as_deref(),
    ));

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
            cx.set_app_identity("dev.fastfind.app", summon::TITLE);
            gpui_kit::init(cx);
            appearance::apply(fastfind_app::config::Config::load(&db).theme, None, cx);

            // Before the window opens, so the Dock icon never flashes. This is
            // also the only piece of UI that survives the window being hidden,
            // which is why it comes before anything that can fail: an app with
            // no Dock icon and no menu bar item cannot be quit.
            let tray_available = tray::install();
            if !tray_available {
                eprintln!("fastfind-ui: system tray unavailable; closing the window quits the app");
            }

            // The input binds up/down/escape/tab in its own `Input` context,
            // and GPUI resolves key bindings *before* dispatching the key to
            // any listener — so a capture-phase handler on the root would
            // never see them. At equal context depth the later registration
            // wins, so binding after `init` takes these keys back. That
            // ordering is load-bearing.
            bind_search_keys(cx);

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
                (None, false) => Some(tf(
                    Key::ConfigUnknownSetting,
                    &[
                        &unknown_settings
                            .iter()
                            .map(|k| format!("{k:?}"))
                            .collect::<Vec<_>>()
                            .join(", "),
                        &fastfind_app::config::known().join(", "),
                    ],
                )),
                (None, true) => None,
            };
            let hotkey_label = hotkey.as_ref().map(|h| h.label());

            let bounds = Bounds::centered(None, size(px(760.), px(520.)), cx);
            let (handle, view) = gpui_kit::open_window(
                WindowOptions {
                    // Match the installed fastfind.desktop launcher on Wayland and X11.
                    #[cfg(target_os = "linux")]
                    app_id: Some("fastfind".into()),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(560.), px(320.))),
                    // `--hidden` is what the login item passes. Both halves
                    // matter: `show: false` keeps the window off screen, and
                    // `focus: false` keeps the app from stealing the keyboard
                    // from whatever the user is doing at login — which, at
                    // login, is often typing a password.
                    show: !hidden || !tray_available,
                    focus: !hidden,
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        WingFind::new(window, db, query.clone(), hotkey_label, hotkey_error, cx)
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
                    appearance::follow_system(window, cx);
                    window
                        .observe_window_appearance(appearance::follow_system)
                        .detach();
                    // The close button dismisses, it does not end the app. A
                    // launcher whose red button kills the process behind the
                    // hotkey is a launcher you have to restart to use again.
                    window.on_window_should_close(cx, move |window, cx| {
                        if tray_available {
                            summon::hide(window);
                            false
                        } else {
                            cx.quit();
                            true
                        }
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
            probe::start(&view, handle, cx);

            // Tray clicks on Windows arrive on the tray thread; this task is
            // where they become window actions. macOS runs its menu items on
            // the main thread and sends nothing here.
            if let Some(tray_events) = tray::events() {
                let view = view.clone();
                cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
                    while let Ok(event) = tray_events.recv().await {
                        match event {
                            tray::TrayEvent::Show => {
                                let reached = handle
                                    .update(cx, |_, window, cx| {
                                        view.update(cx, |view, cx| view.reveal(window, cx))
                                    })
                                    .is_ok();
                                if !reached {
                                    break;
                                }
                            }
                            tray::TrayEvent::Quit => {
                                tray::shutdown();
                                let _ = handle.update(cx, |_, _, cx| cx.quit());
                                break;
                            }
                        }
                    }
                })
                .detach();
            }

            if let Some(hotkey) = hotkey {
                let presses = hotkey.presses();
                let problems = hotkey.problems();
                view.update(cx, |view, _| view.hotkey_handle = Some(hotkey));
                let late_view = view.clone();
                // Failures that arrive after startup: on Wayland the portal
                // asks the user to confirm the key in a dialog, and a refusal
                // lands here. The key is dead from then on, so the status bar
                // has to say why, exactly like a startup failure.
                cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
                    while let Ok(message) = problems.recv().await {
                        let reached = handle
                            .update(cx, |_, _, cx| {
                                late_view.update(cx, |view, cx| {
                                    view.hotkey = None;
                                    view.hotkey_handle = None;
                                    view.startup = Some(message);
                                    cx.notify();
                                })
                            })
                            .is_ok();
                        if !reached {
                            break;
                        }
                    }
                })
                .detach();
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
                    "WingFind desktop search\n\n\
                     fastfind-ui [--db DIR] [--query TEXT] [--hotkey SPEC] [--hidden]\n\n\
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

struct WingFind {
    conn: Option<Conn>,
    input: Entity<InputState>,
    /// Shared with the list's render closure, which outlives the frame.
    results: Rc<Vec<SearchResult>>,
    list: UniformListScrollHandle,
    selected: usize,
    selection: results::Selection,
    searches: searches::Searches,
    sort: Option<fastfind_app::Sort>,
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
    documents: Option<Entity<documents::Documents>>,
    excerpt: Option<String>,
    excerpt_target: Option<(u64, usize)>,
    excerpt_busy: bool,
    file_preview: bool,
    filters: filters::Filters,
    metrics: metrics::Metrics,
    #[cfg(test)]
    opened: Vec<String>,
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
    file_notice: Option<(String, bool)>,
    /// The summoning key as the user reads it, when it registered.
    hotkey: Option<String>,
    hotkey_handle: Option<Hotkey>,
    settings: Option<settings::Settings>,
    searching: bool,
    query_revision: u64,
    results_revision: Option<u64>,
    connection_revision: u64,
    recovery_attempted: bool,
    ime_shortcut_blocked: bool,
    restore_focus: bool,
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
    first_run_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The last row the list actually painted, written by the render closure.
    ///
    /// This is how "the viewport has reached the end" gets from the element
    /// back to the view. The alternative — reading the scroll handle — means
    /// reproducing uniform_list's arithmetic on `last_item_size` and the
    /// viewport height, which is the element's business, not ours. The value
    /// is one frame behind; with `PREFETCH` rows of slack that cannot be seen.
    visible_end: Rc<Cell<usize>>,
}

impl WingFind {
    fn new(
        window: &mut Window,
        db: PathBuf,
        query: String,
        hotkey: Option<String>,
        startup_notice: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::SearchPlaceholder)));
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
                    scroll: gpui_kit::ScrollHandle::new(),
                    entry_focus: Some(cx.focus_handle()),
                    scope: first_run::Scope::default_for_platform(),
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
            first_run_cancel: None,
            input,
            results: Rc::new(Vec::new()),
            list: UniformListScrollHandle::new(),
            selected: 0,
            selection: Default::default(),
            sort: None,
            searches: Default::default(),
            scroll_to: None,
            nodes: 0,
            matches: 0,
            unranked: false,
            took_ms: 0.0,
            mode: SearchMode::Filename,
            documents: None,
            excerpt: None,
            excerpt_target: None,
            excerpt_busy: false,
            file_preview: false,
            filters: filters::Filters::default(),
            metrics: metrics::Metrics::default(),
            #[cfg(test)]
            opened: Vec::new(),
            startup: startup_notice.or(notice),
            query_notice: None,
            file_notice: None,
            hotkey,
            hotkey_handle: None,
            settings: None,
            searching: false,
            query_revision: 0,
            results_revision: None,
            connection_revision: 0,
            recovery_attempted: false,
            ime_shortcut_blocked: false,
            restore_focus: false,
            exhausted: false,
            visible_end: Rc::new(Cell::new(0)),
        };

        this.searches = searches::Searches::load(&this.db);
        if documents::Documents::configured(&this.db) {
            this.ensure_documents(window, cx);
        }

        // Typing is the only input event that matters, and it is the one event
        // the component does emit — no per-frame string comparison.
        cx.subscribe(&this.input, |this, _, event: &InputEvent, cx| {
            match event {
                InputEvent::Change => this.search(cx),
                // Enter is guarded before the input can clear its preedit.
                // A PressEnter emitted while confirming IME text never opens a file.
                _ => {}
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
            if panel.scope != scope {
                panel.phase = first_run::Phase::Names;
                panel.failed = None;
                panel.progress = None;
                panel.content_progress = None;
                panel.scope = scope;
            }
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
        if self.settings_job_running() {
            return;
        }
        let Some(panel) = self.first_run.as_mut() else {
            return;
        };
        if panel.running {
            return;
        }
        let Some(target) = panel.scope.target(fastfind_app::paths::home().as_deref()) else {
            panel.failed = Some(t(Key::NoHomeDirectory).into());
            cx.notify();
            return;
        };
        panel.running = true;
        panel.failed = None;
        panel.progress = None;
        panel.content_progress = None;
        let resume_content =
            panel.phase == first_run::Phase::Content && target.can_resume_content(&self.db);
        if !resume_content {
            panel.phase = first_run::Phase::Names;
        }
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
                    panel.failed = Some(t(Key::MissingCliBinary).into());
                }
                cx.notify();
                return;
            }
        };
        let db = self.db.clone();
        let tx = self.first_run_tx.clone();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.first_run_cancel = Some(cancel.clone());
        std::thread::spawn(move || {
            first_run::run_cancellable(&bin, &db, &target, content, resume_content, tx, &cancel)
        });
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
                self.restore_focus = true;
                self.first_run_cancel = None;
                panel.running = false;
                panel.failed = Some(e);
                cx.notify();
            }
            first_run::Event::Finished => {
                self.restore_focus = true;
                self.first_run_cancel = None;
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
        if summon::is_hidden(window) {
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
        if let Some(focus) = self
            .first_run
            .as_ref()
            .filter(|_| !self.settings_job_running())
            .and_then(|panel| panel.entry_focus.as_ref())
        {
            window.focus(focus, cx);
            return;
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn clear_results(&mut self) {
        self.results = Rc::new(Vec::new());
        self.results_revision = None;
        self.excerpt = None;
        self.excerpt_target = None;
        self.selection = Default::default();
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
                        this.query_notice = Some(t(Key::ConnectFailed).into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.settings_job_running() {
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
                self.query_notice = Some(t(Key::NoIndexAvailable).into());
            }
        }
        cx.notify();
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        self.query_revision += 1;
        self.file_notice = None;
        self.metrics.begin(self.query_revision);
        if self.input.read(cx).value().trim().is_empty() && !self.filters.active() {
            self.clear_results();
        }
        self.query_notice = None;
        if self.first_run.is_some()
            || self.pending.is_some()
            || self.searching
            || self.settings_job_running()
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

    /// Queries and preview reads run off the UI thread. One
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
            filters: self.filters.wire(),
            sort: self.sort.filter(|_| self.mode == SearchMode::Filename),
            snippets: false,
        };
        let empty_query = req.query.trim().is_empty() && req.filters.is_empty();
        let revision = self.query_revision;
        let connection_revision = self.connection_revision;
        self.searching = true;
        let task = cx.background_executor().spawn(async move {
            let worker_start = std::time::Instant::now();
            let result = conn.send(&req);
            (conn, result, worker_start, std::time::Instant::now())
        });
        cx.spawn(async move |this, cx| {
            let (conn, result, worker_start, received) = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.connection_revision != connection_revision {
                    return;
                }
                this.searching = false;
                this.conn = Some(conn);
                if revision != this.query_revision {
                    this.run_query(0, cx);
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
                                    t(Key::ContentNotIndexed).to_string()
                                } else {
                                    warning.clone()
                                }
                            });
                            if offset == 0 {
                                this.metrics.reply(
                                    revision,
                                    worker_start,
                                    received,
                                    resp.took_ms,
                                    resp.results.len(),
                                );
                                this.results_revision = Some(revision);
                                this.results = Rc::new(if empty_query {
                                    Vec::new()
                                } else {
                                    resp.results
                                });
                                this.selection = Default::default();
                                this.selected = 0;
                                this.scroll_to = Some(0);
                                this.visible_end.set(0);
                                this.request_excerpt(cx);
                            } else {
                                Rc::make_mut(&mut this.results).extend(resp.results);
                            }
                        }
                    }
                    Ok(reply) => {
                        this.clear_results();
                        this.query_notice =
                            Some(reply.error.unwrap_or_else(|| t(Key::SearchFailed).into()));
                    }
                    Err(_) => {
                        this.conn = None;
                        this.clear_results();
                        if this.recovery_attempted {
                            this.query_notice = Some(t(Key::ServiceDisconnected).into());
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

    fn toggle_file_preview(&mut self, cx: &mut Context<Self>) {
        if self.mode != SearchMode::Filename
            || self.settings_open()
            || self.preserve_composition(cx)
        {
            return;
        }
        self.file_preview = !self.file_preview;
        self.excerpt = None;
        self.excerpt_target = None;
        self.request_excerpt(cx);
        cx.notify();
    }

    fn request_excerpt(&mut self, cx: &mut Context<Self>) {
        let filename = self.mode == SearchMode::Filename;
        let target = (self.query_revision, self.selected);
        if self.excerpt_target != Some(target) {
            self.excerpt_target = None;
            self.excerpt = None;
        }
        if self.excerpt_busy
            || self.excerpt_target == Some(target)
            || (self.mode != SearchMode::FullText && !(filename && self.file_preview))
            || !self.results_current()
        {
            return;
        }
        let Some(result) = self
            .results
            .get(self.selected)
            .filter(|row| !row.volume_missing && !row.is_dir)
        else {
            return;
        };
        let db = self.db.clone();
        let path = PathBuf::from(&result.path);
        let query = if filename {
            String::new()
        } else {
            self.input.read(cx).value().to_string()
        };
        self.excerpt_target = Some(target);
        self.excerpt_busy = true;
        let job = cx.background_executor().spawn(async move {
            let is_document = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("pdf") || ext.eq_ignore_ascii_case("docx")
                });
            if is_document {
                fastfind_app::content_search::library(&db)
                    .preview_path(&path, &query)
                    .ok()
                    .flatten()
                    .map(|preview| {
                        let unit = if path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                        {
                            t(Key::DocPage)
                        } else {
                            t(Key::DocParagraph)
                        };
                        format!("{unit} {} · {}", preview.position, preview.excerpt)
                    })
            } else if filename {
                results::text_preview(&path)
            } else {
                fastfind_app::content_excerpt(&path, &query)
            }
        });
        cx.spawn(async move |this, cx| {
            let excerpt = job.await;
            let _ = this.update(cx, |view, cx| {
                view.excerpt_busy = false;
                if (!filename || view.file_preview)
                    && view.results_current()
                    && target == (view.query_revision, view.selected)
                {
                    view.excerpt_target = Some(target);
                    if excerpt.is_some() {
                        view.metrics.preview_ready(target.0);
                    }
                    view.excerpt = excerpt;
                } else if view.excerpt_target == Some(target) {
                    view.excerpt_target = None;
                }
                view.request_excerpt(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn ensure_documents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.documents.is_none() {
            let db = self.db.clone();
            let panel = cx.new(|cx| documents::Documents::new(db, window, cx));
            cx.subscribe(&panel, |view, _, _: &documents::Changed, cx| {
                if view.mode == SearchMode::FullText && !view.settings_open() {
                    view.search(cx);
                }
                cx.notify();
            })
            .detach();
            self.documents = Some(panel);
        }
    }

    fn attach(&mut self, conn: Conn, cx: &mut Context<Self>) {
        self.conn = Some(conn);
        self.pending = None;
        self.query_notice = None;
        self.run_query(0, cx);
    }

    fn maybe_page(&mut self, at: usize, cx: &mut Context<Self>) {
        if !self.results_current()
            || self.searching
            || !wants_more(self.results.len(), self.exhausted, at)
        {
            return;
        }
        self.run_query(self.results.len(), cx);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.results_current() || self.results.is_empty() {
            return;
        }
        let last = self.results.len() - 1;
        let next = (self.selected as isize + delta).clamp(0, last as isize) as usize;
        if next == self.selected {
            return;
        }
        self.selection = Default::default();
        self.selected = next;
        self.scroll_to = Some(next);
        self.request_excerpt(cx);
        cx.notify();
        // Walking down with the arrow keys reaches the end of the page the
        // same way scrolling does, and it reaches it one row at a time — so
        // this is the path where an empty gap at the bottom is most visible.
        self.maybe_page(next, cx);
    }

    fn page_step(&self) -> isize {
        let list = self.list.0.borrow();
        (list.base_handle.bounds().size.height / px(ROW))
            .floor()
            .max(1.0) as isize
    }

    fn results_current(&self) -> bool {
        self.results_revision == Some(self.query_revision)
    }

    fn search_keys_allowed(&self, window: &Window, cx: &App) -> bool {
        let input = self.input.read(cx);
        input.focus_handle(cx).is_focused(window) && !input.is_composing()
    }

    fn select_result(
        &mut self,
        action: &SelectResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.results_current()
            || action.revision != self.query_revision
            || action.index >= self.results.len()
        {
            return;
        }
        self.selected =
            self.selection
                .select(self.selected, action.index, action.toggle, action.extend);
        self.request_excerpt(cx);
        self.focus_input(window, cx);
        if action.open {
            self.open_selected(cx);
        }
        cx.notify();
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        if self.input.read(cx).is_composing() {
            return;
        }
        if let Some(path) = self.results.get(self.selected).map(|r| r.path.clone()) {
            self.open_file(path, cx);
        }
    }

    fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.results_current()
            || !self
                .results
                .iter()
                .any(|r| r.path == path && !r.volume_missing)
        {
            return;
        }
        self.remember_search(cx);
        #[cfg(test)]
        {
            self.opened.push(path);
            let _ = cx;
        }
        #[cfg(not(test))]
        {
            let task = cx
                .background_executor()
                .spawn(async move { open_path(&path) });
            cx.spawn(async move |this, cx| {
                if let Err(error) = task.await {
                    let _ = this.update(cx, |this, cx| {
                        this.query_notice = Some(error);
                        cx.notify();
                    });
                }
            })
            .detach();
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

impl Drop for WingFind {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.close();
        }
        if let Some(cancel) = &self.first_run_cancel {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(cancel) = self.settings.as_ref().and_then(|s| s.cancel.as_ref()) {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Render for WingFind {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.restore_focus) {
            if let Some(settings) = self.settings.as_ref().filter(|s| s.visible) {
                window.focus(&settings.back_focus, cx);
            } else {
                self.focus_input(window, cx);
            }
        }
        let trace = if self.results_current() {
            self.metrics.take_frame(self.query_revision)
        } else {
            None
        };
        let this = cx.entity().downgrade();
        let paint_marker = trace.map(move |trace| {
            gpui_kit::canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    // Last child: after the result list has been painted on the CPU.
                    // No hitbox, drawing command or GPU allocation is added.
                    let painted = std::time::Instant::now();
                    if trace.log_manual_paint(painted) {
                        return;
                    }
                    window.on_next_frame(move |_, cx| {
                        let _ = this.update(cx, |this, cx| {
                            if this.results_current() && this.query_revision == trace.revision {
                                this.metrics.frame(trace, painted);
                                cx.notify();
                            }
                        });
                    });
                },
            )
            .absolute()
            .size_full()
        });
        let screen = self.render_screen(window, cx);
        div()
            .id("fastfind-shell")
            .relative()
            .key_context("WingFind")
            .tab_group()
            .size_full()
            .child(screen)
            .children(paint_marker)
            .on_action(
                cx.listener(|this, action: &documents::ApplySavedSearch, window, cx| {
                    this.hide_settings(cx);
                    this.mode = SearchMode::FullText;
                    let mut wire = action.filters.clone();
                    if let Some(format) = &action.format {
                        wire.push(format!("ext:{format}"));
                    }
                    this.filters = filters::Filters::from_wire(
                        &wire,
                        action.folder.as_ref().map(PathBuf::from),
                    );
                    this.input.update(cx, |input, cx| {
                        input.set_value(action.query.clone(), window, cx)
                    });
                    this.focus_input(window, cx);
                    this.search(cx);
                }),
            )
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if this.preserve_composition(cx) {
                    return;
                }
                if this.settings_open() {
                    this.close_settings(window, cx);
                } else {
                    summon::hide(window);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusNext, window, cx| {
                if !this.preserve_composition(cx) {
                    window.focus_next(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusPrevious, window, cx| {
                if !this.preserve_composition(cx) {
                    window.focus_prev(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if this.preserve_composition(cx) {
                    return;
                }
                if this.settings_open() {
                    this.close_settings(window, cx);
                } else {
                    this.focus_input(window, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &ShowSettings, window, cx| {
                if !this.preserve_composition(cx) {
                    this.open_settings(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RevealSelected, _, cx| {
                if let Some(result) = this.actionable_result(cx) {
                    reveal_path(&result.path);
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleFilePreview, _, cx| this.toggle_file_preview(cx)),
            )
            .on_action(cx.listener(|this, _: &RenameSelected, _, cx| {
                if this.selection.extra.is_empty() {
                    if let Some(path) = this.actionable_result(cx).map(|r| r.path.clone()) {
                        this.rename_file(&path, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &CopySelectedPath, _, cx| {
                this.copy_paths(cx);
            }))
            .on_action(cx.listener(|this, a: &searches::SearchAction, window, cx| {
                this.search_action(a, window, cx)
            }))
            .on_action(cx.listener(|this, a: &filters::SetFilter, _, cx| this.set_filter(a, cx)))
            .on_action(cx.listener(|this, a: &settings::SetLanguage, window, cx| {
                this.set_language(a, window, cx)
            }))
    }
}

impl WingFind {
    /// A native input handler can clear preedit and propagate to another
    /// matching binding during the same key event. Remember the guard until
    /// that whole event has finished, rather than checking the mutated input.
    fn preserve_composition(&mut self, cx: &mut Context<Self>) -> bool {
        if self.ime_shortcut_blocked {
            return true;
        }
        if self.composing(cx) {
            self.ime_shortcut_blocked = true;
            let this = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = this.update(cx, |this, _| this.ime_shortcut_blocked = false);
            });
            cx.propagate();
            return true;
        }
        false
    }
    fn composing(&self, cx: &App) -> bool {
        self.input.read(cx).is_composing()
            || self
                .settings
                .as_ref()
                .is_some_and(|s| s.visible && s.hotkey.read(cx).is_composing())
    }
    fn actionable_result(&self, cx: &App) -> Option<&SearchResult> {
        if !self.results_current()
            || self.settings_open()
            || self.composing(cx)
            || self.ime_shortcut_blocked
        {
            return None;
        }
        self.results
            .get(self.selected)
            .filter(|r| !r.volume_missing)
    }
}

impl WingFind {
    fn render_screen(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::palette(cx);
        let current = self.results_current();
        let query = self.input.read(cx).value().to_string();
        let revision = self.query_revision;
        let nodes = self.nodes;
        let took = self.took_ms;
        let mode = self.mode;
        let count = self.results.len();
        let more = !self.exhausted && count > 0;
        let selected = self.selected;
        let notice = self.query_notice.clone();
        let startup = self.startup.clone();
        let hotkey = self.hotkey.clone();
        let empty_query = self.input.read(cx).value().trim().is_empty() && !self.filters.active();
        let results = Rc::clone(&self.results);
        let scroll_to = self.scroll_to.take();

        // The list has to be a direct child of the window's flex column.
        // Nested one level deeper — inside a `flex_1` wrapper — its measured
        // height comes out as zero and it paints nothing, because the
        // wrapper's `flex-basis: 0` is what the inner layout is measured
        // against.
        let visible_end = Rc::clone(&self.visible_end);
        let selection = self.selection.clone();
        let wide = mode == SearchMode::Filename && _window.viewport_size().width >= px(680.);
        let list = uniform_list("results", count, move |range, _window, _cx| {
            // The element knows which rows it is about to paint; the view does
            // not. Recording it here is cheaper than re-deriving it from the
            // scroll offset, and it is the only place the range exists.
            visible_end.set(range.end);
            range
                .map(|i| {
                    row(
                        i,
                        &results[i],
                        (i == selected || selection.extra.contains(&i)) && current,
                        current,
                        revision,
                        palette,
                        &query,
                        wide,
                    )
                })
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
        let indexing = self.settings_job_running();
        // The first run takes the whole body. Not a modal over the search box:
        // there is nothing to search, so a search box above a panel that says
        // so is a field that swallows keystrokes and answers nothing.
        let first_run_panel = self.first_run.as_ref().map(|panel| {
            let target = panel.scope.target(fastfind_app::paths::home().as_deref());
            let on_scope = cx.listener(|this, scope: &first_run::Scope, _window, cx| {
                this.choose_scope(*scope, cx)
            });
            let on_start = cx.listener(|this, _: &(), _window, cx| this.start_first_run(cx));
            let on_content = cx.listener(|this, _: &(), _window, cx| this.toggle_content(cx));
            let on_privacy = cx
                .listener(|_: &mut Self, _: &(), _window, _cx| first_run::open_privacy_settings());
            first_run::render(
                panel,
                palette,
                target.as_ref(),
                std::rc::Rc::new(move |scope, window, cx| on_scope(&scope, window, cx)),
                move |window, cx| on_content(&(), window, cx),
                move |window, cx| on_start(&(), window, cx),
                move |window, cx| on_privacy(&(), window, cx),
            )
            .into_any_element()
        });
        if self.settings_open() {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .bg(palette.background)
                .text_color(palette.text)
                .child(self.render_settings(cx))
                .into_any_element();
        }
        if let Some(panel) = first_run_panel.filter(|_| !indexing) {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .bg(palette.background)
                .text_color(palette.text)
                .child(panel)
                .when(self.first_run.as_ref().is_some_and(|p| p.running), |d| {
                    d.child(
                        control(
                            "stop-first-run",
                            if self
                                .first_run_cancel
                                .as_ref()
                                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                            {
                                t(Key::Stopping)
                            } else {
                                t(Key::StopIndexing)
                            },
                            self.first_run_cancel
                                .as_ref()
                                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)),
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(cancel) = &this.first_run_cancel {
                                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            cx.notify();
                        })),
                    )
                })
                .when(
                    self.first_run.as_ref().is_some_and(|p| !p.running)
                        && !fastfind_app::paths::indexed_volumes(&self.db).is_empty(),
                    |d| {
                        d.child(
                            control("use-saved-index", t(Key::SearchSavedIndex), false, palette)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.first_run = None;
                                    this.reconnect(cx);
                                })),
                        )
                    },
                )
                .into_any_element();
        }
        let needs_content = mode == SearchMode::FullText
            && !starting
            && !self.searching
            && notice.as_deref() == Some(t(Key::ContentNotIndexed));
        let body = if count == 0 {
            let (title, detail) = if indexing {
                let message = self.settings.as_ref().and_then(|s| s.message.clone());
                (t(Key::EmptyPreparingTitle), message.unwrap_or_default())
            } else if starting {
                (
                    t(Key::EmptyPreparingTitle),
                    t(Key::EmptyPreparingDetail).to_string(),
                )
            } else if self.searching {
                (t(Key::Searching), t(Key::EmptySearchingDetail).to_string())
            } else if needs_content {
                (
                    t(Key::EmptyNeedsContentTitle),
                    t(Key::EmptyNeedsContentDetail).to_string(),
                )
            } else if notice.is_some() {
                (
                    t(Key::EmptyNeedsAttentionTitle),
                    empty_state(empty_query, starting, notice.as_deref()),
                )
            } else if empty_query {
                (
                    t(Key::EmptyWelcomeTitle),
                    t(Key::EmptyWelcomeDetail).to_string(),
                )
            } else {
                (
                    t(Key::EmptyNoMatchesTitle),
                    t(Key::EmptyNoMatchesDetail).to_string(),
                )
            };
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .p_6()
                .child(
                    Icon::new(IconName::Search)
                        .size_8()
                        .text_color(palette.subtle),
                )
                .child(div().text_lg().child(title))
                .child(div().text_sm().text_color(palette.muted).child(detail))
                .when(needs_content, |d| {
                    d.child(
                        control(
                            "empty-content-settings",
                            t(Key::SetupFileContents),
                            false,
                            palette,
                        )
                        .self_center()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_content_settings(window, cx);
                        })),
                    )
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
            .bg(palette.background)
            .text_color(palette.text)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(palette.border)
                    .bg(palette.surface)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(brand_icon().size_7().flex_none())
                            .child(
                                div().flex_1().min_w_0().text_lg().child(
                                    Input::new(&self.input).appearance(false).bordered(false),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(
                                        control(
                                            "mode-filename",
                                            t(Key::ModeFileNames),
                                            false,
                                            palette,
                                        )
                                        .when(mode == SearchMode::Filename, |d| {
                                            d.bg(palette.selected).text_color(palette.accent)
                                        })
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.mode = SearchMode::Filename;
                                                this.search(cx);
                                                this.focus_input(window, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        control(
                                            "mode-content",
                                            t(Key::ModeFileContents),
                                            false,
                                            palette,
                                        )
                                        .when(mode == SearchMode::FullText, |d| {
                                            d.bg(palette.selected).text_color(palette.accent)
                                        })
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.mode = SearchMode::FullText;
                                                this.search(cx);
                                                this.focus_input(window, cx);
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                control("open-settings", t(Key::SettingsButton), false, palette)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings(window, cx)
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(self.render_filters(cx)))
                    .when(mode == SearchMode::Filename, |bar| {
                        bar.child(
                            control("file-preview", t(Key::PreviewFile), false, palette)
                                .when(self.file_preview, |d| {
                                    d.bg(palette.selected).text_color(palette.accent)
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_file_preview(cx);
                                    this.focus_input(window, cx);
                                })),
                        )
                        .child(self.search_menu(palette, cx))
                    })
                    .when(self.mode == SearchMode::FullText, |row| {
                        row.child(
                            control(
                                "save-content-search",
                                t(Key::SaveSearch),
                                self.input.read(cx).value().trim().is_empty(),
                                palette,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.ensure_documents(window, cx);
                                    let criteria = fastfind_content::documents::Criteria {
                                        filters: this.filters.wire(),
                                        query: this.input.read(cx).value().to_string(),
                                        folder: this.filters.folder.clone(),
                                        format: None,
                                    };
                                    this.documents
                                        .as_ref()
                                        .unwrap()
                                        .update(cx, |panel, cx| panel.save(criteria, cx));
                                },
                            )),
                        )
                    }),
            )
            .when(mode == SearchMode::Filename && count > 0, |d| {
                d.child(self.column_headers(wide, palette, cx))
            })
            .child(body);

        if let Some(result) = self.results.get(self.selected).filter(|_| current) {
            root = root.child(
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(palette.border)
                    .text_xs()
                    .text_color(palette.muted)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(display_path(&result.path)),
                            )
                            .when(!self.selection.extra.is_empty(), |bar| {
                                bar.child(format!("× {}", self.selection.extra.len() + 1))
                            })
                            .when(
                                !result.is_dir
                                    && !result.volume_missing
                                    && self.selection.extra.iter().all(|i| {
                                        self.results
                                            .get(*i)
                                            .is_some_and(|r| !r.is_dir && !r.volume_missing)
                                    }),
                                |bar| {
                                    bar.child(
                                        control("copy-to", t(Key::CopyFilesTo), false, palette)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.transfer_selected(false, cx)
                                            })),
                                    )
                                    .child(
                                        control("move-to", t(Key::MoveFilesTo), false, palette)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.transfer_selected(true, cx)
                                            })),
                                    )
                                },
                            )
                            .child(
                                control("reveal-selected", t(Key::ShowInFolder), false, palette)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(result) = this.actionable_result(cx) {
                                            reveal_path(&result.path);
                                        }
                                    })),
                            )
                            .child(
                                control("copy-selected", t(Key::CopyPath), false, palette)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.copy_paths(cx);
                                    })),
                            ),
                    )
                    .when(
                        mode == SearchMode::Filename && self.file_preview && !result.is_dir,
                        |detail| {
                            let text = self.excerpt.clone().unwrap_or_else(|| {
                                t(if self.excerpt_busy {
                                    Key::PreviewLoading
                                } else {
                                    Key::NoFilePreview
                                })
                                .to_owned()
                            });
                            detail.child(
                                div()
                                    .id(("file-preview-body", self.selected))
                                    .max_h(px(108.))
                                    .overflow_y_scroll()
                                    .text_color(palette.snippet)
                                    .child(text),
                            )
                        },
                    )
                    .when(mode == SearchMode::FullText, |detail| {
                        detail.child(
                            div()
                                .text_color(palette.snippet)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(
                                    self.excerpt
                                        .as_deref()
                                        .or(result.snippet.as_deref())
                                        .unwrap_or_else(|| {
                                            if self.excerpt_busy {
                                                t(Key::PreviewLoading)
                                            } else {
                                                t(Key::ContentMatchUnavailable)
                                            }
                                        })
                                        .replace(['\n', '\r'], " "),
                                ),
                        )
                    }),
            );
        }
        let maintenance_error = self
            .settings
            .as_ref()
            .filter(|s| s.failed)
            .and_then(|s| s.message.as_ref());
        if let Some((message, failed)) = self
            .file_notice
            .as_ref()
            .map(|(message, failed)| (message, *failed))
            .or(maintenance_error.map(|message| (message, true)))
        {
            root = root.child(
                div()
                    .px_4()
                    .py_2()
                    .text_sm()
                    .text_color(if failed {
                        palette.danger
                    } else {
                        palette.accent
                    })
                    .child(message.clone()),
            );
        }
        if let Some(message) = notice.clone().filter(|_| count > 0 || self.conn.is_none()) {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(palette.danger)
                            .child(message),
                    )
                    .when(
                        self.conn.is_none() && self.pending.is_none() && !self.searching,
                        |d| {
                            d.child(
                                control("retry-connect", t(Key::TryAgain), false, palette)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.recovery_attempted = false;
                                        this.reconnect(cx);
                                    })),
                            )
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
                    .border_color(palette.border)
                    .bg(palette.danger_surface)
                    .text_xs()
                    .text_color(palette.danger)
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
                .border_color(palette.border)
                .text_xs()
                .text_color(palette.subtle)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .gap_3()
                        .child(if !current && count > 0 {
                            t(Key::UpdatingResults).to_string()
                        } else if self.searching {
                            t(Key::Searching).to_string()
                        } else {
                            status_text(count, more, nodes, self.matches, self.unranked)
                        })
                        .when(current, |d| {
                            d.child(if let Some(sample) = self.metrics.latest(revision) {
                                tf(
                                    Key::MsToDraw,
                                    &[&format!("{:.0}", sample.input_to_paint_ms)],
                                )
                            } else {
                                tf(Key::MsEngine, &[&format!("{took:.1}")])
                            })
                        })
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
                        .children(hotkey.map(|k| div().text_color(palette.subtle).child(k)))
                        .child(t(Key::ShortcutHints)),
                ),
        )
        .on_action(
            cx.listener(|this, a: &SelectResult, window, cx| this.select_result(a, window, cx)),
        )
        .on_action(cx.listener(|this, _: &MoveDown, window, cx| {
            if this.search_keys_allowed(window, cx) {
                this.move_selection(1, cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &MoveUp, window, cx| {
            if this.search_keys_allowed(window, cx) {
                this.move_selection(-1, cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &PageDown, window, cx| {
            if this.search_keys_allowed(window, cx) {
                this.move_selection(this.page_step(), cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &PageUp, window, cx| {
            if this.search_keys_allowed(window, cx) {
                this.move_selection(-this.page_step(), cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
            if this.preserve_composition(cx) {
                return;
            }
            if this.search_keys_allowed(window, cx) {
                this.open_selected(cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &ToggleMode, _window, cx| {
            if !this.preserve_composition(cx) {
                this.toggle_mode(cx);
            }
        }))
        // The row menu. Each action names its own target, so there is no
        // "which row was clicked" state to get out of step with the list.
        .on_action(
            cx.listener(|this, a: &OpenFile, _window, cx| this.open_file(a.path.to_string(), cx)),
        )
        .on_action(cx.listener(|this, a: &RenameFile, _, cx| this.rename_file(&a.path, cx)))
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

/// One compact line in either mode; content excerpts live in the selection detail.
fn row(
    index: usize,
    r: &SearchResult,
    selected: bool,
    current: bool,
    revision: u64,
    palette: Palette,
    query: &str,
    wide: bool,
) -> impl IntoElement {
    let display = SharedString::from(display_path(&r.path));
    let parent = parent_location(&display);
    let menu_path = SharedString::from(r.path.clone());
    let menu_name = SharedString::from(r.name.clone());
    let movable = !r.is_dir && !r.volume_missing;
    div()
        .id(("row", index))
        .role(gpui_kit::Role::ListItem)
        .aria_label(r.name.clone())
        .aria_description(display.clone())
        .aria_selected(selected)
        .flex()
        .items_center()
        .gap_2()
        .w_full()
        .h(px(ROW))
        .overflow_hidden()
        .px_4()
        .border_l_2()
        .border_color(if selected {
            palette.accent
        } else {
            palette.background
        })
        .when(selected, |d| d.bg(palette.selected))
        .when(current, |d| {
            d.cursor_pointer().hover(|d| d.bg(palette.hover))
        })
        .when(!current, |d| d.opacity(0.55))
        .tooltip(move |window, cx| Tooltip::new(display.clone()).build(window, cx))
        .on_click(move |event, window, cx| {
            if current {
                window.dispatch_action(
                    Box::new(SelectResult {
                        index,
                        revision,
                        open: event.click_count() == 2,
                        toggle: event.modifiers().control || event.modifiers().platform,
                        extend: event.modifiers().shift,
                    }),
                    cx,
                );
            }
        })
        .context_menu(move |menu, _, _| {
            if current {
                let menu = row_menu(menu, menu_path.clone(), menu_name.clone());
                if movable {
                    menu.separator().menu(
                        t(Key::RenameFile),
                        Box::new(RenameFile {
                            path: menu_path.clone(),
                        }),
                    )
                } else {
                    menu
                }
            } else {
                menu
            }
        })
        .child(
            Icon::new(if r.is_dir {
                IconName::Folder
            } else {
                IconName::FileText
            })
            .size_4()
            .flex_shrink_0()
            .text_color(if r.is_dir {
                palette.accent
            } else {
                palette.muted
            }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(
                            gpui_kit::StyledText::new(r.name.clone()).with_highlights(
                                literal_name_ranges(&r.name, query)
                                    .into_iter()
                                    .map(|range| {
                                        (
                                            range,
                                            gpui_kit::HighlightStyle {
                                                color: Some(palette.accent),
                                                font_weight: Some(gpui_kit::FontWeight::BOLD),
                                                ..Default::default()
                                            },
                                        )
                                    }),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(palette.muted)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(parent),
                ),
        )
        .when(wide, |d| {
            d.child(
                div()
                    .w(px(62.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(palette.muted)
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(if r.is_dir {
                        String::new()
                    } else {
                        fastfind_core::split_ext(&r.name).1.to_string()
                    }),
            )
        })
        .child(
            div()
                .flex_shrink_0()
                .w(px(104.))
                .flex()
                .items_center()
                .justify_end()
                .gap_1()
                .text_xs()
                .text_color(if selected {
                    palette.muted
                } else {
                    palette.subtle
                })
                .child(if r.is_dir {
                    t(Key::Folder).to_string()
                } else {
                    r.size.map(human_bytes).unwrap_or_default()
                })
                .when(r.volume_missing, |d| {
                    d.child(div().text_color(palette.warning).child(t(Key::Offline)))
                }),
        )
        .when(wide, |d| {
            d.child(
                div()
                    .w(px(124.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(palette.muted)
                    .text_right()
                    .child(
                        r.modified_at
                            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                            .map(|dt| {
                                dt.with_timezone(&chrono::Local)
                                    .format("%Y-%m-%d %H:%M")
                                    .to_string()
                            })
                            .unwrap_or_default(),
                    ),
            )
        })
}

fn literal_name_ranges(name: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let query = query.trim();
    if query.is_empty()
        || query
            .chars()
            .any(|c| c.is_whitespace() || ":*?()|!\"".contains(c))
    {
        return Vec::new();
    }
    let folded = name.to_ascii_lowercase();
    let needle = query.to_ascii_lowercase();
    folded
        .match_indices(&needle)
        .map(|(start, value)| start..start + value.len())
        .collect()
}

/// Format an index path for display. The stored path is used for I/O.
fn display_path(path: impl AsRef<Path>) -> String {
    let text = path.as_ref().to_string_lossy();
    #[cfg(windows)]
    return windows_display_path(&text).into_owned();
    #[cfg(not(windows))]
    return text.into_owned();
}

#[cfg(any(windows, test))]
fn windows_display_path(path: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let Some(extended) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    if let [drive, b':', b'\\', ..] = extended.as_bytes() {
        if drive.is_ascii_alphabetic() {
            return Cow::Borrowed(extended);
        }
    }
    if let Some(unc) = extended.strip_prefix(r"UNC\") {
        return Cow::Owned(format!(r"\\{unc}"));
    }
    // Volume GUIDs and other device paths need their namespace prefix.
    Cow::Borrowed(path)
}

fn parent_location(path: &str) -> String {
    let Some(parent) = Path::new(path).parent() else {
        return String::new();
    };
    let text = parent.to_string_lossy();
    let separators = |c| c == '/' || (cfg!(windows) && c == '\\');
    let components: Vec<_> = text
        .split(separators)
        .filter(|part| !part.is_empty())
        .collect();
    if components.len() > 3 {
        let sep = std::path::MAIN_SEPARATOR_STR;
        format!("…{sep}{}", components[components.len() - 3..].join(sep))
    } else {
        text.into_owned()
    }
}

#[cfg(test)]
#[test]
fn windows_path_labels_keep_drive_roots_and_network_shares_readable() {
    for (path, expected) in [
        (r"\\?\D:\", r"D:\"),
        (r"\\?\D:\资料\合同.pdf", r"D:\资料\合同.pdf"),
        (r"\\?\UNC\server\share\合同.pdf", r"\\server\share\合同.pdf"),
        (r"\\?\Volume{example}\", r"\\?\Volume{example}\"),
        (r"\\.\PhysicalDrive0", r"\\.\PhysicalDrive0"),
        (r"D:\", r"D:\"),
        ("/home/alice", "/home/alice"),
    ] {
        assert_eq!(windows_display_path(path), expected);
        assert_eq!(
            display_path(path),
            if cfg!(windows) { expected } else { path }
        );
    }
    #[cfg(windows)]
    assert_eq!(parent_location(r"D:\test.txt"), r"D:\");
}

/// The left half of the status bar.
///
/// Two different claims, and the difference is the point. A ranked query has
/// only shown a *page* — "200+ shown" says so, and the "+" is the honest part.
/// A one-byte query ranks nothing and counts everything, so the count is the
/// answer and the page is where to start reading.
fn status_text(count: usize, more: bool, nodes: usize, matches: usize, unranked: bool) -> String {
    if unranked {
        tf(
            Key::StatusUnranked,
            &[&num(count as u64), &num(matches as u64)],
        )
    } else {
        tf(
            Key::StatusShown,
            &[
                &num(count as u64),
                if more { "+" } else { "" },
                &num(nodes as u64),
            ],
        )
    }
}

fn mode_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Filename => t(Key::ModeFilename),
        // The user-facing word for "search inside the files", not the enum's.
        // `fulltext` is the engine's name for it; nobody types `fulltext` into
        // a launcher and expects it to mean "look at the contents".
        SearchMode::FullText => t(Key::ModeContent),
        SearchMode::Combined => t(Key::ModeCombined),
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
        t(Key::EmptyStarting).to_string()
    } else if empty_query {
        t(Key::EmptyTypeToSearch).to_string()
    } else if let Some(n) = notice {
        n.to_string()
    } else {
        t(Key::EmptyNoMatches).to_string()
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

#[cfg(not(test))]
fn open_path(path: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        return open_path_windows(path);
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let result = Command::new("open").arg(path).output();
        #[cfg(all(unix, not(target_os = "macos")))]
        let result = Command::new("xdg-open").arg(path).output();
        let output = result.map_err(|e| tf(Key::OpenFileFailed, &[&e.to_string()]))?;
        if output.status.success() {
            return Ok(());
        }
        let message = String::from_utf8_lossy(&output.stderr);
        Err(if message.trim().is_empty() {
            t(Key::OpenFileDefaultFailed).into()
        } else {
            tf(Key::OpenFileFailed, &[&truncate(message.trim(), 180)])
        })
    }
}

/// Hand a file to its default program, and report whether the shell took it.
///
/// `explorer <path>` was the old route and it cannot report failure: Explorer
/// exits nonzero for reasons that have nothing to do with the file, so the
/// caller had to treat every exit code as success and a missing file opened
/// nothing while saying nothing. `ShellExecuteExW` returns the actual result,
/// and `SEE_MASK_FLAG_NO_UI` keeps the shell from drawing its own error dialog
/// on top of the one the window already shows.
#[cfg(all(not(test), target_os = "windows"))]
fn open_path_windows(path: &str) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let file: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_FLAG_NO_UI;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.nShow = SW_SHOWNORMAL;
    if unsafe { ShellExecuteExW(&mut info) } != 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        Err(tf(Key::OpenFileFailed, &[&error.to_string()]))
    }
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
fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        t(Key::MenuRevealFinder)
    } else if cfg!(target_os = "windows") {
        t(Key::MenuShowExplorer)
    } else {
        t(Key::MenuOpenContainingFolder)
    }
}

fn row_menu(menu: PopupMenu, path: SharedString, name: SharedString) -> PopupMenu {
    menu.menu(t(Key::MenuOpen), Box::new(OpenFile { path: path.clone() }))
        .menu(
            reveal_label(),
            Box::new(RevealInFinder { path: path.clone() }),
        )
        .menu(
            t(Key::MenuOpenInTerminal),
            Box::new(OpenInTerminal { path: path.clone() }),
        )
        .separator()
        .menu(t(Key::MenuCopyPath), Box::new(CopyPath { text: path }))
        .menu(t(Key::MenuCopyName), Box::new(CopyName { text: name }))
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
        let result = wait_for_daemon(&db, || !tx.is_closed(), || spawn_daemon(&db));
        let _ = tx.send_blocking(result);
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

/// A writer can hold its lock long before the daemon can accept connections.
fn check_index_writers(db: &Path) -> Result<(), LockError> {
    for (dir, _) in indexed_volumes(db) {
        VolumeLock::check_available(&native_dir(&dir))?;
    }
    Ok(())
}

fn spawn_daemon(db: &Path) -> Result<Child, String> {
    let bin = cli_binary()?;
    std::fs::create_dir_all(db).map_err(|e| tf(Key::CannotOpenIndexFolder, &[&e.to_string()]))?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(db.join("service.log"))
        .map_err(|e| tf(Key::CannotWriteServiceLog, &[&e.to_string()]))?;
    background_command(&bin)
        .arg("serve")
        .arg("--db")
        .arg(db)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(log))
        .spawn()
        .map_err(|e| tf(Key::CannotStartService, &[&e.to_string()]))
}

fn wait_for_daemon(
    db: &Path,
    waiting: impl Fn() -> bool,
    mut spawn: impl FnMut() -> Result<Child, String>,
) -> Result<Conn, String> {
    let deadline = Instant::now() + SERVICE_START_TIMEOUT;
    let mut child: Option<Child> = None;
    let mut attempted = false;
    let result = loop {
        if let Ok(conn) = Conn::open(db) {
            break Ok(conn);
        }
        if !waiting() || Instant::now() >= deadline {
            break Err(t(Key::IndexCouldNotOpen).into());
        }
        if let Some(process) = &mut child {
            match process.try_wait() {
                Ok(Some(_)) => child = None,
                Ok(None) => {}
                Err(e) => break Err(tf(Key::CannotStartService, &[&e.to_string()])),
            }
        }
        if child.is_none() {
            match check_index_writers(db) {
                // Another writer may have won the lock between checking and
                // spawning. Wait for its socket or for the lock to clear.
                Err(LockError::Busy { .. }) => attempted = false,
                Err(e) => break Err(e.to_string()),
                Ok(()) if attempted => break Err(t(Key::ServiceCouldNotStart).into()),
                Ok(()) => {
                    child = Some(spawn()?);
                    attempted = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if let Some(mut child) = child {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    result
}

fn cli_binary() -> Result<PathBuf, String> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(exe_name())))
        .filter(|bin| bin.exists())
        .ok_or_else(|| t(Key::IndexingComponentMissing).to_string())
}

fn control(
    id: impl Into<gpui_kit::ElementId>,
    label: &str,
    disabled: bool,
    palette: Palette,
) -> controls::Control {
    controls::Control::new(id, label, disabled, palette)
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
        focus: gpui_kit::FocusHandle,
    }

    impl Render for Harness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .track_focus(&self.focus)
                .child(row(
                    0,
                    &fixture(),
                    false,
                    true,
                    0,
                    appearance::palette(cx),
                    "",
                    false,
                ))
                .on_action(cx.listener(|this, a: &SelectResult, _w, _cx| {
                    this.seen
                        .borrow_mut()
                        .push(format!("select {} {} {}", a.index, a.revision, a.open));
                }))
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
    fn one_click_selects_and_two_clicks_request_open(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (_view, vx) = cx.add_window_view({
            let seen = seen.clone();
            move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                Harness { seen, focus }
            }
        });
        vx.update(|window, cx| window.render_frame(cx));
        vx.simulate_mouse_move(on_the_row(), None, Modifiers::default());
        for count in [1, 2] {
            vx.simulate_event(gpui_kit::MouseDownEvent {
                position: on_the_row(),
                button: MouseButton::Left,
                click_count: count,
                ..Default::default()
            });
            vx.simulate_event(gpui_kit::MouseUpEvent {
                position: on_the_row(),
                button: MouseButton::Left,
                click_count: count,
                ..Default::default()
            });
            vx.update(|window, cx| window.render_frame(cx));
        }
        assert_eq!(
            seen.borrow().as_slice(),
            ["select 0 0 false", "select 0 0 true"]
        );
    }

    #[gpui_kit::test]
    fn right_click_opens_the_row_menu(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (_view, vx) = cx.add_window_view({
            let seen = seen.clone();
            move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                Harness { seen, focus }
            }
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
            reveal_label(),
            "Open in Terminal",
            "Copy Path",
            "Copy Name",
            "Rename or move…",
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
            move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                Harness { seen, focus }
            }
        });
        vx.update(|window, cx| window.render_frame(cx));
        right_click_the_row(vx);

        // Click the item, not the action: this is the chain a person takes —
        // right click, menu, item — and it has to end at a handler holding the
        // path the row was showing.
        let item = vx
            .update(|window, _| window.find_by_label(reveal_label()).path().last().cloned())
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
    /// Built field by field rather than through `WingFind::new`, which calls
    /// `connect_or_start` — that would try to spawn a daemon inside a unit
    /// test. `conn: None` is also what keeps `maybe_page` from sending: this
    /// test is about the scroll reaching the decision, not about the wire.
    pub(super) fn one_page(window: &mut Window, cx: &mut Context<WingFind>) -> WingFind {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::SearchPlaceholder)));
        let (first_run_tx, first_run_rx) = async_channel::unbounded();
        WingFind {
            conn: None,
            pending: None,
            db: PathBuf::from("/nonexistent"),
            first_run: None,
            first_run_tx,
            first_run_rx,
            first_run_cancel: None,
            input,
            results: Rc::new((0..PAGE).map(result).collect()),
            list: UniformListScrollHandle::new(),
            selected: 0,
            selection: Default::default(),
            sort: None,
            searches: Default::default(),
            scroll_to: None,
            nodes: 0,
            matches: 0,
            unranked: false,
            took_ms: 0.0,
            mode: SearchMode::Filename,
            documents: None,
            excerpt: None,
            excerpt_target: None,
            excerpt_busy: false,
            file_preview: false,
            filters: filters::Filters::default(),
            metrics: metrics::Metrics::default(),
            #[cfg(test)]
            opened: Vec::new(),
            startup: None,
            query_notice: None,
            file_notice: None,
            hotkey: None,
            hotkey_handle: None,
            settings: None,
            searching: false,
            query_revision: 0,
            results_revision: Some(0),
            connection_revision: 0,
            recovery_attempted: false,
            ime_shortcut_blocked: false,
            restore_focus: false,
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
        // Target the list, independent of header and filter heights.
        let position =
            vx.update(|_, cx| view.read(cx).list.0.borrow().base_handle.bounds().center());
        vx.simulate_event(ScrollEvent {
            position,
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
    /// `WingFind::new` would call `connect_or_start`, which can spawn a daemon.
    pub(super) fn with_panel(window: &mut Window, cx: &mut Context<WingFind>) -> WingFind {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::SearchPlaceholder)));
        let (first_run_tx, first_run_rx) = async_channel::unbounded();
        WingFind {
            conn: None,
            pending: None,
            db: PathBuf::from("/nonexistent"),
            first_run: Some(first_run::Panel {
                scroll: gpui_kit::ScrollHandle::new(),
                entry_focus: Some(cx.focus_handle()),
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
            first_run_cancel: None,
            input,
            results: Rc::new(Vec::new()),
            list: UniformListScrollHandle::new(),
            selected: 0,
            selection: Default::default(),
            sort: None,
            searches: Default::default(),
            scroll_to: None,
            nodes: 0,
            matches: 0,
            unranked: false,
            took_ms: 0.0,
            mode: SearchMode::Filename,
            documents: None,
            excerpt: None,
            excerpt_target: None,
            excerpt_busy: false,
            file_preview: false,
            filters: filters::Filters::default(),
            metrics: metrics::Metrics::default(),
            #[cfg(test)]
            opened: Vec::new(),
            startup: None,
            query_notice: None,
            file_notice: None,
            hotkey: None,
            hotkey_handle: None,
            settings: None,
            searching: false,
            query_revision: 0,
            results_revision: None,
            connection_revision: 0,
            recovery_attempted: false,
            ime_shortcut_blocked: false,
            restore_focus: false,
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
    #[test]
    fn waits_for_a_resuming_daemon_without_starting_a_second_one() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path();
        let volume = db.join("volume");
        let native = native_dir(&volume);
        fastfind_app::paths::write_root(&volume, db);
        std::fs::write(native.join("snapshot.bin"), []).unwrap();
        let _writer = VolumeLock::acquire(&native).unwrap();
        let (polled, saw_writer) = std::sync::mpsc::sync_channel(1);

        std::thread::scope(|scope| {
            let pending = scope.spawn(|| {
                let polls = Cell::new(0);
                let deadline = Instant::now() + Duration::from_secs(5);
                wait_for_daemon(
                    db,
                    || {
                        if polls.replace(polls.get() + 1) == 1 {
                            polled.send(()).unwrap();
                        }
                        Instant::now() < deadline
                    },
                    || panic!("the existing writer still owns the index"),
                )
                .is_ok()
            });
            saw_writer.recv_timeout(Duration::from_secs(3)).unwrap();
            let endpoint = fastfind_app::ipc::endpoint(db);
            let listener = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
            assert!(pending.join().unwrap());
            drop(listener);
            std::fs::remove_file(endpoint).unwrap();
        });
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_late_connection_runs_the_latest_query_and_disables_stale_results(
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
                assert!(
                    !view.results.is_empty(),
                    "the list flashed empty while updating"
                );
                assert!(!view.results_current(), "old results were still actionable");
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
        vx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.set_filter(&filters::SetFilter { group: 0, value: 1 }, cx)
            })
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            vx.run_until_parked();
            if vx.update(|_, cx| view.read(cx).results.len() == 2 && !view.read(cx).searching) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "a filter without query text never produced results"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        vx.update(|window, cx| window.render_frame(cx));
        use gpui_kit::test::TestQueryExt as _;
        let clear = vx
            .update(|window, _| window.find_by_label("Clear filters").path().last().cloned())
            .unwrap();
        vx.update(|window, cx| window.click(clear, cx));
        vx.run_until_parked();
        assert!(vx.update(|_, cx| !view.read(cx).filters.active()));
        assert!(vx.update(|_, cx| view.read(cx).results.is_empty()));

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

#[cfg(test)]
mod experience {
    use super::*;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::EntityInputHandler;

    #[test]
    fn literal_highlights_preserve_unicode_boundaries_and_do_not_guess_query_syntax() {
        let name = "报告Report-report.md";
        let ranges = literal_name_ranges(name, "REPORT");
        assert_eq!(
            ranges
                .iter()
                .map(|range| &name[range.clone()])
                .collect::<Vec<_>>(),
            ["Report", "report"]
        );
        assert_eq!(&name[literal_name_ranges(name, "报告")[0].clone()], "报告");
        for query in ["", "ext:md", "rep*", "report | doc", "!report", "(report)"] {
            assert!(literal_name_ranges(name, query).is_empty());
        }
    }

    #[gpui_kit::test]
    fn stale_rows_and_events_from_previous_queries_cannot_change_selection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.selected = 3;
                view.query_revision = 1;
                view.select_result(
                    &SelectResult {
                        index: 8,
                        revision: 0,
                        open: true,
                        toggle: false,
                        extend: false,
                    },
                    window,
                    cx,
                );
                assert_eq!(view.selected, 3);
                view.move_selection(1, cx);
                assert_eq!(view.selected, 3);
                view.results_revision = Some(1);
                view.select_result(
                    &SelectResult {
                        index: 8,
                        revision: 0,
                        open: true,
                        toggle: false,
                        extend: false,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    view.selected, 3,
                    "a delayed click targeted new rows by old index"
                );
                view.select_result(
                    &SelectResult {
                        index: 8,
                        revision: 1,
                        open: false,
                        toggle: false,
                        extend: false,
                    },
                    window,
                    cx,
                );
                assert_eq!(view.selected, 8);
                assert!(view.input.read(cx).focus_handle(cx).is_focused(window));
            })
        });
    }

    #[gpui_kit::test]
    fn keyboard_navigation_leaves_ime_composition_to_the_input(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| view.update(cx, |view, cx| view.focus_input(window, cx)));
        vx.update(|window, cx| window.render_frame(cx));
        let expected = vx.update(|_, cx| 1 + view.read(cx).page_step() as usize);
        vx.simulate_keystrokes("down pagedown");
        assert_eq!(vx.update(|_, cx| view.read(cx).selected), expected);
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.input.update(cx, |input, cx| {
                    input.replace_and_mark_text_in_range(None, "文件", Some(0..2), window, cx)
                });
                assert!(view.input.read(cx).is_composing());
                assert!(!view.search_keys_allowed(window, cx));
            })
        });
        vx.simulate_keystrokes("down");
        assert_eq!(
            vx.update(|_, cx| view.read(cx).selected),
            expected,
            "IME arrow moved file selection"
        );
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.input
                    .update(cx, |input, cx| input.unmark_text(window, cx));
            })
        });
        vx.simulate_keystrokes("up");
        assert_eq!(vx.update(|_, cx| view.read(cx).selected), expected - 1);
    }

    #[gpui_kit::test]
    fn rows_stay_compact_in_both_modes_with_or_without_snippets(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        for (mode, content_hit) in [
            (SearchMode::Filename, false),
            (SearchMode::FullText, true),
            (SearchMode::FullText, false),
        ] {
            let (view, vx) = cx.add_window_view(scroll_pages::one_page);
            vx.update(|_, cx| {
                view.update(cx, |view, _| {
                    view.mode = mode;
                    let first = &mut Rc::make_mut(&mut view.results)[0];
                    first.matched = if content_hit {
                        vec![MatchedField::Content]
                    } else {
                        vec![MatchedField::Name]
                    };
                    first.snippet = content_hit.then(|| "A matching content excerpt".into());
                })
            });
            vx.update(|window, cx| window.render_frame(cx));
            let measured = vx.update(|_, cx| {
                view.read(cx)
                    .list
                    .0
                    .borrow()
                    .last_item_size
                    .unwrap()
                    .contents
                    .height
                    / PAGE as f32
            });
            assert_eq!(
                measured,
                px(ROW),
                "snippet availability changed the virtual list geometry"
            );
        }
    }

    #[gpui_kit::test]
    fn changing_appearance_is_immediate_persistent_and_does_not_restart_search(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use fastfind_app::config::{Appearance, Config};
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        let db = std::env::temp_dir().join(format!("ff-ui-theme-{}", std::process::id()));
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.db = db.clone();
                for value in [Appearance::Dark, Appearance::Light, Appearance::System] {
                    view.change_appearance(value, window, cx);
                    assert_eq!(appearance::preference(cx), value);
                    assert_eq!(Config::load(&db).theme, value);
                    assert_eq!(view.results.len(), PAGE);
                    assert!(view.pending.is_none());
                }
            })
        });
        std::fs::remove_dir_all(db).unwrap();
    }
}

#[cfg(test)]
mod product_compatibility {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};

    #[gpui_kit::test]
    fn content_setup_is_centered_and_opens_the_folder_actions(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("db");
        let root = temp.path().join("documents");
        std::fs::create_dir(&root).unwrap();
        let dir = fastfind_app::paths::volume_dir(&db, &root);
        let native = fastfind_app::paths::native_dir(&dir);
        fastfind_app::paths::write_root(&dir, &root);
        std::fs::write(native.join("snapshot.bin"), []).unwrap();

        let (view, vx) = cx.add_window_view(|window, cx| {
            let mut view = scroll_pages::one_page(window, cx);
            view.db = db.clone();
            view.clear_results();
            view.mode = SearchMode::FullText;
            view.query_notice = Some(t(Key::ContentNotIndexed).into());
            view
        });
        vx.simulate_resize(size(px(560.), px(320.)));
        vx.update(|window, cx| window.render_frame(cx));
        let button = vx.update(|window, _| {
            let button = window.find_by_label(t(Key::SetupFileContents));
            let bounds = button.bounds();
            assert!(button.visible());
            let center_x = bounds.origin.x + bounds.size.width / 2.;
            assert!((center_x - px(280.)).abs() < px(3.));
            button.path().last().cloned().unwrap()
        });
        vx.update(|window, cx| window.click(button, cx));
        vx.update(|window, cx| window.render_frame(cx));
        vx.update(|window, cx| {
            assert!(view.read(cx).settings.is_some());
            let index = window.find_by_label(t(Key::IndexFileContents));
            assert!(index.visible());
            assert!(index.bounds().origin.y + index.bounds().size.height <= px(320.));
        });
    }

    #[gpui_kit::test]
    fn tab_traverses_controls_enter_activates_and_escape_returns_from_settings(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| view.update(cx, |view, cx| view.focus_input(window, cx)));
        vx.update(|window, cx| window.render_frame(cx));
        vx.simulate_keystrokes("tab");
        assert_eq!(
            vx.update(|window, _| window.find_by_label("File names").focused()),
            Some(true)
        );
        vx.simulate_keystrokes("tab tab");
        assert_eq!(
            vx.update(|window, _| window.find_by_label("Settings").focused()),
            Some(true)
        );
        let key = gpui_kit::Keystroke::parse("enter").unwrap();
        vx.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: key.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vx.simulate_event(gpui_kit::KeyUpEvent { keystroke: key });
        assert!(
            vx.update(|_, cx| view.read(cx).settings.is_some()),
            "Enter did not activate Settings"
        );
        vx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vx.update(|window, _| window.find_by_label("Back to search").focused()),
            Some(true)
        );
        vx.simulate_keystrokes("tab tab");
        assert_eq!(
            vx.update(|window, _| window.find_by_label("Light").focused()),
            Some(true)
        );
        vx.simulate_keystrokes("escape");
        assert!(vx.update(|window, cx| view.read(cx).settings.is_none()
            && view
                .read(cx)
                .input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)));
    }

    #[gpui_kit::test]
    fn an_index_job_survives_back_and_escape(cx: &mut gpui_kit::TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        let cancel = Arc::new(AtomicBool::new(false));
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.open_settings(window, cx);
                view.clear_results();
                let settings = view.settings.as_mut().unwrap();
                settings.busy = true;
                settings.cancel = Some(cancel.clone());
            });
            window.render_frame(cx);
            let back = window.find_by_label(t(Key::BackToSearch));
            window.click(back.path().last().cloned().unwrap(), cx);
        });
        vx.update(|window, cx| {
            assert!(!view.read(cx).settings_open());
            assert!(view.read(cx).settings_job_running());
            assert!(view
                .read(cx)
                .input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window));
            view.update(cx, |view, cx| {
                view.on_settings_job(settings::Event::Progress("100 files".into()), cx);
                view.open_settings(window, cx);
                assert_eq!(
                    view.settings.as_ref().unwrap().message.as_deref(),
                    Some("100 files")
                );
            });
            window.render_frame(cx);
        });
        vx.simulate_keystrokes("escape");
        vx.update(|_, cx| {
            assert!(!view.read(cx).settings_open());
            assert!(view.read(cx).settings_job_running());
            assert!(!cancel.load(Ordering::Relaxed));
            view.update(cx, |view, cx| {
                view.on_settings_job(settings::Event::Finished(Ok(Vec::new())), cx);
                assert!(!view.settings_job_running());
                assert!(!view.restore_focus);
            });
        });
    }

    /// A focused control asks to be scrolled into view once per focus change,
    /// not on every prepaint. Asking every frame makes the settings page fight
    /// the wheel: the focused button is off screen after the first notch and
    /// the next frame drags the page back to it.
    #[gpui_kit::test]
    fn scrolling_the_settings_page_is_not_dragged_back_to_the_focused_control(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};

        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        let db = std::env::temp_dir().join(format!("ff-ui-settings-scroll-{}", std::process::id()));
        std::fs::create_dir_all(&db).unwrap();
        vx.simulate_resize(size(px(560.), px(320.)));
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.db = db.clone();
                view.open_settings(window, cx);
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        let page = vx.update(|_, cx| view.read(cx).settings.as_ref().unwrap().scroll.clone());
        assert_eq!(
            vx.update(|window, _| window.find_by_label("Back to search").focused()),
            Some(true),
            "the settings page did not open with focus on the back button"
        );
        let notch = |vx: &mut gpui_kit::VisualTestContext, delta: f32| {
            vx.simulate_event(ScrollEvent {
                position: point(px(200.), px(200.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            });
            vx.update(|window, cx| window.render_frame(cx));
        };
        notch(vx, -200.);
        assert!(
            page.offset().y <= px(-100.),
            "the focused back button dragged the page back: offset {:?}",
            page.offset().y
        );
        // A second notch while the focused button is already off screen keeps
        // the page where the wheel put it.
        notch(vx, -120.);
        assert!(
            page.offset().y <= px(-220.),
            "the second notch was undone: offset {:?}",
            page.offset().y
        );
        std::fs::remove_dir_all(db).unwrap();
    }

    #[gpui_kit::test]
    fn logical_layout_survives_scale_changes_and_long_multilingual_paths(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|_, cx| {
            view.update(cx, |view, _| {
                let rows = Rc::make_mut(&mut view.results);
                rows[0].name = "年度报告-é-😀-日本語-".repeat(20) + ".md";
                rows[0].path = format!("/{}/{}", "很长的目录/".repeat(40), rows[0].name);
            })
        });
        for width in [560., 760., 1200.] {
            vx.simulate_resize(size(px(width), px(520.)));
            for scale in [1., 1.25, 1.5, 2.] {
                vx.simulate_scale_factor_change(scale);
                vx.update(|window, cx| window.render_frame(cx));
                assert!(vx.update(|_, cx| view.read(cx).visible_end.get() > 0));
                vx.update(|window, _| {
                    for label in [
                        "File names",
                        "File contents",
                        "Settings",
                        "Any type",
                        "Copy path",
                    ] {
                        let bounds = window.find_by_label(label).bounds();
                        assert!(
                            bounds.origin.x >= px(0.)
                                && bounds.origin.x + bounds.size.width <= px(width + 1.),
                            "{label} clipped at {width} / {scale}"
                        );
                    }
                });
            }
        }
    }

    #[gpui_kit::test]
    fn copy_path_shortcut_uses_selected_row_and_ignores_stale_results(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.selected = 3;
                view.focus_input(window, cx);
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        vx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-shift-c"
        } else {
            "ctrl-shift-c"
        });
        assert_eq!(
            vx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text())),
            Some("/tmp/file003.txt".into())
        );
        vx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.query_revision += 1;
                cx.write_to_clipboard(ClipboardItem::new_string("unchanged".into()));
            })
        });
        vx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-shift-c"
        } else {
            "ctrl-shift-c"
        });
        assert_eq!(
            vx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text())),
            Some("unchanged".into())
        );
    }
}

#[cfg(test)]
mod ime_confirmation {
    use super::*;
    use gpui_kit::{test::TestWindowExt as _, EntityInputHandler};
    #[gpui_kit::test]
    fn confirming_preedit_does_not_open_a_file_but_committed_enter_does(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.focus_input(window, cx);
                view.input.update(cx, |input, cx| {
                    input.replace_and_mark_text_in_range(None, "文件", Some(0..2), window, cx)
                });
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        for key in ["enter", "escape", "ctrl-tab", "tab"] {
            vx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.input.update(cx, |input, cx| {
                        input.replace_and_mark_text_in_range(None, "文件", Some(0..2), window, cx)
                    });
                })
            });
            vx.simulate_keystrokes(key);
        }
        vx.update(|_, cx| {
            assert!(view.read(cx).opened.is_empty());
            assert_eq!(view.read(cx).mode, SearchMode::Filename);
        });
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.input
                    .update(cx, |input, cx| input.unmark_text(window, cx));
            })
        });
        vx.simulate_keystrokes("enter");
        assert_eq!(
            vx.update(|_, cx| view.read(cx).opened.clone()),
            ["/tmp/file000.txt"]
        );
    }
}

#[cfg(test)]
mod keyboard_panels {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    fn release_key(vx: &mut gpui_kit::VisualTestContext, key: &'static str) {
        let key = gpui_kit::Keystroke::parse(key).unwrap();
        vx.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: key.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vx.simulate_event(gpui_kit::KeyUpEvent { keystroke: key });
    }
    #[gpui_kit::test]
    fn filename_preview_is_opt_in_and_can_be_closed_with_the_button(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.txt");
        std::fs::write(&path, "preview data").unwrap();
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                Rc::make_mut(&mut view.results)[0].path = path.to_string_lossy().into_owned();
                assert!(view.excerpt.is_none());
                view.focus_input(window, cx);
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        vx.simulate_keystrokes("alt-p");
        vx.run_until_parked();
        vx.update(|window, cx| {
            assert_eq!(view.read(cx).excerpt.as_deref(), Some("preview data"));
            window.render_frame(cx);
            let item = window
                .find_by_label("Preview")
                .path()
                .last()
                .cloned()
                .unwrap();
            window.click(item, cx);
        });
        vx.run_until_parked();
        vx.update(|_, cx| {
            assert!(!view.read(cx).file_preview);
            assert!(view.read(cx).excerpt.is_none());
        });
    }

    #[gpui_kit::test]
    fn keyboard_opens_type_menu_and_applies_document_filter(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.update(|window, cx| view.update(cx, |view, cx| view.focus_input(window, cx)));
        vx.update(|window, cx| window.render_frame(cx));
        vx.simulate_keystrokes("tab tab tab tab");
        assert_eq!(
            vx.update(|window, _| window.find_by_label("Any type").focused()),
            Some(true)
        );
        release_key(vx, "space");
        vx.update(|window, cx| window.render_frame(cx));
        assert!(vx.update(|window, _| window.try_find_by_label("Documents").is_some()));
        vx.simulate_keystrokes("down down enter");
        vx.run_until_parked();
        assert_eq!(vx.update(|_, cx| view.read(cx).filters.values[0]), 1);
    }
    /// The language is one menu, and picking from it goes through the same
    /// action path the keyboard uses for the filter menus.
    #[gpui_kit::test]
    fn keyboard_opens_language_menu_and_applies_the_pick(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        let db = std::env::temp_dir().join(format!("ff-ui-language-menu-{}", std::process::id()));
        std::fs::create_dir_all(&db).unwrap();
        vx.simulate_resize(size(px(560.), px(320.)));
        vx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.db = db.clone();
                view.open_settings(window, cx);
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        // Back to search → System → Light → Dark → the language menu.
        vx.simulate_keystrokes("tab tab tab tab");
        vx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vx.update(|window, _| window.find_by_label("System language ▾").focused()),
            Some(true)
        );
        let trigger = vx.update(|window, _| window.find_by_label("System language ▾").bounds());
        assert_eq!(trigger.size.width, px(184.));
        assert!(trigger.origin.x >= px(100.));
        release_key(vx, "space");
        vx.update(|window, cx| window.render_frame(cx));
        assert!(
            vx.update(|window, _| window.try_find_by_label("日本語").is_some()),
            "the language menu did not list the languages"
        );
        let menu = vx.update(|window, _| window.find_by_label("Language").bounds());
        assert_eq!(menu.size.width, trigger.size.width);
        assert!((menu.origin.x - trigger.origin.x).abs() <= px(1.));
        // First row is "System language", second is English.
        vx.simulate_keystrokes("down down enter");
        vx.run_until_parked();
        assert_eq!(
            vx.update(|_, cx| view.read(cx).settings.as_ref().unwrap().language),
            Some(i18n::Language::En)
        );
        assert_eq!(
            fastfind_app::config::Config::load(&db).language.as_deref(),
            Some("en")
        );
        std::fs::remove_dir_all(db).unwrap();
    }
    #[gpui_kit::test]
    fn tab_reveals_save_preferences_in_a_small_scrolling_window(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(scroll_pages::one_page);
        vx.simulate_resize(size(px(560.), px(320.)));
        vx.update(|window, cx| view.update(cx, |view, cx| view.open_settings(window, cx)));
        vx.update(|window, cx| window.render_frame(cx));
        for _ in 0..20 {
            if vx.update(|window, _| {
                window.find_by_label("Save preferences").focused() == Some(true)
            }) {
                break;
            }
            vx.simulate_keystrokes("tab");
            vx.update(|window, cx| window.render_frame(cx));
            vx.update(|window, cx| window.render_frame(cx));
        }
        vx.update(|window, _| {
            let button = window.find_by_label("Save preferences");

            assert_eq!(button.focused(), Some(true));
            assert!(
                button.visible(),
                "Tab left keyboard focus outside the scroll viewport"
            );
            assert!(button.bounds().origin.y + button.bounds().size.height <= px(320.));
        });
    }
}

#[cfg(test)]
mod onboarding_keyboard {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    #[gpui_kit::test]
    fn first_run_is_keyboard_reachable_and_failure_restores_retry_focus(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(first_run_flow::with_panel);
        vx.simulate_resize(size(px(560.), px(320.)));
        vx.update(|window, cx| view.update(cx, |view, cx| view.focus_input(window, cx)));
        vx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vx.update(|window, _| {
                window
                    .find_by_label(first_run::Scope::default_for_platform().label())
                    .focused()
            }),
            Some(true)
        );
        vx.simulate_keystrokes("tab tab");
        vx.update(|window, cx| window.render_frame(cx));
        vx.update(|window, cx| window.render_frame(cx));
        vx.update(|window, _| {
            let checkbox = window.find_by_label(first_run::content_label());
            assert_eq!(checkbox.focused(), Some(true));
            assert!(checkbox.visible());
        });
        let key = gpui_kit::Keystroke::parse("space").unwrap();
        vx.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: key.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        vx.simulate_event(gpui_kit::KeyUpEvent { keystroke: key });
        assert!(vx.update(|_, cx| view.read(cx).first_run.as_ref().unwrap().content));
        vx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.on_first_run(first_run::Event::Failed("disk full".into()), cx)
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        vx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vx.update(|window, _| window.find_by_label("Try again").focused()),
            Some(true)
        );
        vx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.on_first_run(first_run::Event::Finished, cx)
            })
        });
        vx.update(|window, cx| window.render_frame(cx));
        assert!(vx.update(|window, cx| view
            .read(cx)
            .input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)));
    }
}
