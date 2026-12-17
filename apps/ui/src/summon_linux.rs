//! Linux: minimize and activate, with the hidden state read from the window.
//!
//! GPUI exposes no hide on Linux, so "hidden" is whatever the window manager
//! did with a minimize request. On X11 the window manager's own state is the
//! source of truth: a window minimized from the taskbar is just as hidden as
//! one the hotkey minimized, and reading it means the toggle brings it back
//! instead of minimizing it a second time. Wayland is request-only — there is
//! no query for "is minimized" — so the state stays a local flag there, and a
//! window minimized from outside is handled as well as the compositor allows.

use std::sync::atomic::{AtomicBool, Ordering};

static HIDDEN: AtomicBool = AtomicBool::new(false);

pub fn is_hidden(window: &gpui_kit::Window) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(hidden) = x11::hidden(window) {
        return hidden;
    }
    let _ = window;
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

/// Reading the X11 window manager's view of the window.
///
/// A fresh connection per query is cheap enough for a key press (one local
/// socket round trip) and avoids keeping a second connection in a global.
#[cfg(target_os = "linux")]
mod x11 {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState};
    use x11rb::rust_connection::RustConnection;

    /// `None` when this is not an X11 window (a Wayland session) or the query
    /// failed; the caller falls back to the local flag.
    pub fn hidden(window: &gpui_kit::Window) -> Option<bool> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::Xcb(x) = handle.as_raw() else {
            return None;
        };
        // `connect` hands back the screen number alongside the connection; only
        // the connection is needed here.
        let (connection, _screen) = RustConnection::connect(None).ok()?;
        let window = x.window.get();
        let attributes = connection
            .get_window_attributes(window)
            .ok()?
            .reply()
            .ok()?;
        if attributes.map_state != MapState::VIEWABLE {
            return Some(true);
        }
        // WM_STATE is how ICCCM says a window manager reports iconic state:
        // an iconified window stays mapped in some WMs, so map state alone
        // is not enough. State 3 is IconicState (1 is NormalState).
        let wm_state = connection
            .intern_atom(false, b"WM_STATE")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let property = connection
            .get_property(false, window, wm_state, AtomEnum::ANY, 0, 2)
            .ok()?
            .reply()
            .ok()?;
        let state = property.value32()?.next()?;
        Some(state == 3)
    }
}
