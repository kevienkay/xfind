//! Summoning and dismissing the window.
//!
//! A search window is not a document window: it is called for, used for four
//! seconds, and dismissed. Closing it would throw away the query and the
//! selection; minimizing it leaves a Dock tile that keeps saying "still here".
//!
//! # Why the window and not the app
//!
//! `-[NSApplication hide:]` is the obvious call, and it does not work here: it
//! queues the request behind the app's event processing, and GPUI keeps the
//! run loop busy, so `isHidden` was still `false` a full second after the call
//! and the window stayed on screen. `orderOut:` on the window itself takes
//! effect immediately, which is what a hotkey needs — the window must be gone
//! before the next frame.
//!
//! # Why the title
//!
//! GPUI exposes no native window handle (neither the 0.2 release nor the
//! `gpui-pre` snapshot the UI now builds against), so the window is found by
//! title in `NSApp.windows`. That means the title is load-bearing: [`TITLE`] is
//! set once at startup and must not be changed. The window draws no titlebar,
//! so the string is never seen.

/// The window's title, used as its identity in AppKit. Set once in `main`.
pub const TITLE: &str = "FastFind";

/// Whether the window is currently off screen.
///
/// Takes the window because Windows has no global "is the app hidden" answer:
/// the state lives on the window (`IsWindowVisible` / `IsIconic`), not in the
/// process. macOS and Linux ignore the argument.
pub fn is_hidden(window: &gpui_kit::Window) -> bool {
    imp::is_hidden(window)
}

/// Take the window off screen. The process, the daemon connection, the query
/// and the selection all survive.
pub fn hide(window: &mut gpui_kit::Window) {
    imp::hide(window)
}

/// Put the window back and give it focus.
pub fn show(window: &mut gpui_kit::Window) {
    imp::show(window)
}

/// Put the window on screen and activate, without a GPUI handle to pass.
///
/// The menu bar item is an AppKit callback, so it has no `&mut Window` to hand
/// over. It does not need one: the window is found by title, and [`show`]
/// ignores its argument anyway. Other platforms reach this through the UI task
/// (tray clicks arrive as events there), so it only exists on macOS.
#[cfg(target_os = "macos")]
pub fn show_front() {
    imp::show_front()
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;

    use super::TITLE;

    fn app() -> objc2::rc::Retained<NSApplication> {
        // Every caller runs inside a GPUI window callback, which is the main
        // thread. A missing marker is a caller bug, not a runtime condition.
        let mtm = MainThreadMarker::new().expect("AppKit calls must be on the main thread");
        NSApplication::sharedApplication(mtm)
    }

    /// Runs `f` for the window whose title is [`TITLE`].
    fn with_window<R>(f: impl FnOnce(&objc2_app_kit::NSWindow) -> R) -> Option<R> {
        let app = app();
        let windows = app.windows();
        for window in windows.iter() {
            if window.title().to_string() == TITLE {
                return Some(f(&window));
            }
        }
        None
    }

    pub fn is_hidden(_window: &gpui_kit::Window) -> bool {
        // A missing window counts as hidden: the hotkey's job is then to bring
        // it back, which is the only useful thing it could do.
        !with_window(|w| w.isVisible()).unwrap_or(false)
    }

    pub fn hide(_window: &mut gpui_kit::Window) {
        with_window(|w| w.orderOut(None));
    }

    pub fn show(_window: &mut gpui_kit::Window) {
        show_front();
    }

    #[allow(deprecated)]
    pub fn show_front() {
        with_window(|w| w.makeKeyAndOrderFront(None));
        // `makeKeyAndOrderFront:` orders the window but does not activate the
        // app; without this the window appears behind whatever had focus.
        app().activateIgnoringOtherApps(true);
    }
}

#[cfg(target_os = "windows")]
#[path = "summon_windows.rs"]
mod imp;

/// Linux fallback.
///
/// GPUI exposes no way to hide a window on this platform, and `activate`
/// does not undo a minimize, so the toggle degrades to minimize-and-activate.
/// The state is kept locally because there is nothing to ask. `docs/ROADMAP.md`
/// tracks the real implementation.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};

    static HIDDEN: AtomicBool = AtomicBool::new(false);

    pub fn is_hidden(_window: &gpui_kit::Window) -> bool {
        HIDDEN.load(Ordering::Relaxed)
    }

    pub fn hide(window: &mut gpui_kit::Window) {
        HIDDEN.store(true, Ordering::Relaxed);
        window.minimize_window();
    }

    pub fn show(window: &mut gpui_kit::Window) {
        HIDDEN.store(false, Ordering::Relaxed);
        window.activate_window();
    }
}
