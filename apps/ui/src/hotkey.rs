//! A system-wide hotkey, and the thread that turns it into an event.
//!
//! # Why Carbon and not a CGEventTap
//!
//! `RegisterEventHotKey` needs no permission and no entitlement. A tap would
//! let us see keys the system owns, but it requires the Accessibility
//! permission, and a launcher that prompts for that on first launch is a
//! launcher most people abandon at the prompt.
//!
//! # Threading
//!
//! Carbon delivers the hotkey to the *application event target*, so
//! [`Hotkey::install`] must run on the main thread — it is called from
//! `Application::run`, which is the main thread. The events themselves land in
//! a crossbeam channel that any thread can read, so a dedicated thread blocks
//! on it and forwards presses into an async channel. The UI awaits that channel
//! from a foreground task; no polling, and no UI-thread work while hidden.
//!
//! # Wayland
//!
//! There is no `RegisterHotKey`-style call a Wayland client can make for
//! itself; the compositor only hands out shortcuts through the desktop portal
//! (`org.freedesktop.portal.GlobalShortcuts`). That path lives in
//! `hotkey_portal.rs`: it registers a preferred trigger, waits for the user to
//! confirm in the portal's dialog, and forwards activations into the same
//! press channel. The portal dialog is answered after startup returns, so
//! failures that arrive then travel on a second channel, [`Hotkey::problems`].

use std::str::FromStr;
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use async_channel::Receiver;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::i18n::{tf, Key};

#[cfg(target_os = "linux")]
#[path = "hotkey_portal.rs"]
mod portal;

/// ⌘⇧Space on macOS, Ctrl+Shift+Space elsewhere.
///
/// Both are the launcher convention on their platform, and neither is claimed
/// by Spotlight, Alfred or Raycast by default.
pub fn default_spec() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd+shift+space"
    } else {
        "ctrl+shift+space"
    }
}

/// Which mechanism registered the key.
enum Backend {
    /// `global-hotkey`: Carbon on macOS, `RegisterHotKey` on Windows, an X11
    /// grab on Linux. Registering and unregistering happen through the manager.
    Global {
        /// Held only for its lifetime: dropping the manager unregisters the key.
        manager: GlobalHotKeyManager,
        key: HotKey,
        active_id: Arc<AtomicU32>,
    },
    /// The desktop portal on Wayland. The binding belongs to the portal session
    /// the listener thread owns; there is nothing to register or release here.
    #[cfg(target_os = "linux")]
    Portal,
}

pub struct Hotkey {
    backend: Backend,
    spec: String,
    pressed: Receiver<()>,
    /// Late failures: the portal dialog is answered after startup returned, and
    /// its refusal has to reach the status bar the same way a startup error does.
    problems: Receiver<String>,
}

impl Hotkey {
    /// Register `spec` and start the listener.
    ///
    /// Failure is not fatal: the window still works, it just cannot be
    /// summoned, and the status bar says why. Another instance of the app
    /// holding the same key is the common cause, and that is worth reporting
    /// rather than crashing on.
    pub fn install(spec: &str) -> Result<Self, String> {
        let hotkey = HotKey::from_str(spec).map_err(|e| {
            tf(
                Key::HotkeyInvalidSpec,
                &[&format!("{spec:?}"), &e.to_string()],
            )
        })?;
        #[cfg(target_os = "linux")]
        if on_wayland() {
            return portal::install(hotkey, spec);
        }
        let manager =
            GlobalHotKeyManager::new().map_err(|e| tf(Key::HotkeyManager, &[&e.to_string()]))?;
        manager
            .register(hotkey)
            .map_err(|e| tf(Key::HotkeyCannotRegister, &[spec, &e.to_string()]))?;

        let (tx, rx) = async_channel::unbounded();
        let active_id = Arc::new(AtomicU32::new(hotkey.id()));
        let listener_id = Arc::clone(&active_id);
        std::thread::Builder::new()
            .name("hotkey".into())
            .spawn(move || {
                let events = GlobalHotKeyEvent::receiver();
                while let Ok(event) = events.recv() {
                    // Pressed only: Released arrives for the same keystroke and
                    // would toggle straight back.
                    if event.id == listener_id.load(Ordering::Relaxed)
                        && event.state == HotKeyState::Pressed
                    {
                        if tx.try_send(()).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| tf(Key::HotkeyThread, &[&e.to_string()]))?;

        // A closed channel: this backend has no late failures to report.
        let (_, problems): (async_channel::Sender<String>, Receiver<String>) =
            async_channel::unbounded();
        Ok(Self {
            backend: Backend::Global {
                manager,
                key: hotkey,
                active_id,
            },
            spec: hotkey.to_string(),
            pressed: rx,
            problems,
        })
    }

    /// How the key is written in the status bar: ⌘⇧Space, not meta+shift+space.
    ///
    /// Two things are fixed here rather than printed as given. The order is the
    /// platform's — `HotKey`'s `into_string` emits shift, control, alt, meta,
    /// which on a Mac reads backwards (the convention is ⌃⌥⇧⌘). And the key is
    /// named the way the keycap is: the crate calls it `KeyK` and `Digit1`,
    /// which is the X11 spelling of a key, not something to show a person.
    pub fn label(&self) -> String {
        let mac = cfg!(target_os = "macos");
        let (mut control, mut alt, mut shift, mut meta) = (false, false, false, false);
        let mut key = String::new();
        for part in self.spec.split('+') {
            match part {
                "control" => control = true,
                "alt" => alt = true,
                "shift" => shift = true,
                "meta" => meta = true,
                other => key = key_name(other),
            }
        }
        let mut out = String::new();
        for (present, mac_glyph, name) in [
            (control, "⌃", "Ctrl+"),
            (alt, "⌥", "Alt+"),
            (shift, "⇧", "Shift+"),
            (meta, "⌘", "Cmd+"),
        ] {
            if present {
                out.push_str(if mac { mac_glyph } else { name });
            }
        }
        out.push_str(&key);
        out
    }

    pub fn spec(&self) -> &str {
        &self.spec
    }

    pub fn presses(&self) -> Receiver<()> {
        self.pressed.clone()
    }

    /// Failures that happen after [`Hotkey::install`] has returned.
    ///
    /// Only the Wayland portal has any; elsewhere the channel is closed and a
    /// listener ends immediately.
    pub fn problems(&self) -> Receiver<String> {
        self.problems.clone()
    }

    pub fn set_spec(&mut self, spec: &str) -> Result<(), String> {
        let key =
            HotKey::from_str(spec).map_err(|e| tf(Key::ShortcutInvalid, &[&e.to_string()]))?;
        match &mut self.backend {
            Backend::Global {
                manager,
                key: current,
                active_id,
            } => {
                if key == *current {
                    return Ok(());
                }
                manager
                    .register(key)
                    .map_err(|e| tf(Key::ShortcutUnavailable, &[&e.to_string()]))?;
                if let Err(e) = manager.unregister(*current) {
                    let _ = manager.unregister(key);
                    return Err(tf(Key::ShortcutChangeFailed, &[&e.to_string()]));
                }
                active_id.store(key.id(), Ordering::Relaxed);
                *current = key;
                self.spec = key.to_string();
                Ok(())
            }
            // The portal lets an application bind a session once and keeps the
            // chord in the desktop's own settings; there is no per-session
            // rebind to call.
            #[cfg(target_os = "linux")]
            Backend::Portal => Err(crate::i18n::t(Key::PortalShortcutManaged).to_string()),
        }
    }
}

/// Whether this process is talking to a Wayland compositor.
#[cfg(target_os = "linux")]
fn on_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|session| session.eq_ignore_ascii_case("wayland"))
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Translate a `global-hotkey` spec (`ctrl+shift+space`) into the trigger
/// string the XDG shortcuts specification defines (`CTRL+SHIFT+space`).
///
/// Returns `None` when a key has no keysym name in our table: the portal then
/// binds the shortcut with no preferred trigger and the user picks the key in
/// its dialog, which is better than sending a string the portal would reject.
// Only the Wayland portal calls these; the tests run on every platform.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn portal_trigger(spec: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut key = None;
    for part in spec.split('+') {
        match part.to_ascii_lowercase().as_str() {
            "control" | "ctrl" => parts.push("CTRL".to_string()),
            "alt" | "option" => parts.push("ALT".to_string()),
            "shift" => parts.push("SHIFT".to_string()),
            "meta" | "super" | "cmd" | "command" => parts.push("LOGO".to_string()),
            _ => key = Some(keysym_name(part)?),
        }
    }
    parts.push(key?);
    Some(parts.join("+"))
}

/// The xkbcommon keysym name for a `Code` name as `global-hotkey` prints it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn keysym_name(code: &str) -> Option<String> {
    let lower = code.to_ascii_lowercase();
    let named = match lower.as_str() {
        "space" => "space",
        "tab" => "Tab",
        "enter" => "Return",
        "escape" => "Escape",
        "backspace" => "BackSpace",
        "delete" => "Delete",
        "backquote" => "grave",
        "minus" => "minus",
        "equal" => "equal",
        "bracketleft" => "bracketleft",
        "bracketright" => "bracketright",
        "backslash" => "backslash",
        "semicolon" => "semicolon",
        "quote" => "apostrophe",
        "comma" => "comma",
        "period" => "period",
        "slash" => "slash",
        "arrowup" => "Up",
        "arrowdown" => "Down",
        "arrowleft" => "Left",
        "arrowright" => "Right",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.to_string());
    }
    if let Some(letter) = lower.strip_prefix("key") {
        let mut chars = letter.chars();
        if let (Some(first), None) = (chars.next(), chars.next()) {
            if first.is_ascii_alphabetic() {
                return Some(first.to_string());
            }
        }
    }
    if let Some(digit) = lower.strip_prefix("digit") {
        if digit.len() == 1 && digit.chars().all(|c| c.is_ascii_digit()) {
            return Some(digit.to_string());
        }
    }
    if let Some(number) = lower.strip_prefix('f') {
        if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) {
            return Some(format!("F{number}"));
        }
    }
    None
}

/// The key's name as it is printed on the keycap.
fn key_name(code: &str) -> String {
    let trimmed = code
        .strip_prefix("Key")
        .or_else(|| code.strip_prefix("Digit"))
        .unwrap_or(code);
    if trimmed.eq_ignore_ascii_case("space") {
        return "Space".to_string();
    }
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{key_name, portal_trigger};

    #[test]
    fn keys_are_named_the_way_the_keycap_is() {
        assert_eq!(key_name("KeyK"), "K");
        assert_eq!(key_name("Digit1"), "1");
        assert_eq!(key_name("space"), "Space");
        assert_eq!(key_name("F5"), "F5");
        assert_eq!(key_name("ArrowUp"), "ArrowUp");
    }

    #[test]
    fn specs_turn_into_xdg_shortcut_triggers() {
        assert_eq!(
            portal_trigger("ctrl+shift+space").as_deref(),
            Some("CTRL+SHIFT+space")
        );
        assert_eq!(
            portal_trigger("ctrl+alt+KeyK").as_deref(),
            Some("CTRL+ALT+k")
        );
        assert_eq!(portal_trigger("meta+Digit1").as_deref(), Some("LOGO+1"));
        assert_eq!(portal_trigger("alt+F5").as_deref(), Some("ALT+F5"));
        assert_eq!(portal_trigger("ctrl+ArrowUp").as_deref(), Some("CTRL+Up"));
        assert_eq!(portal_trigger("ctrl+slash").as_deref(), Some("CTRL+slash"));
        // A key we cannot name is left for the portal dialog to ask for.
        assert_eq!(portal_trigger("ctrl+Numpad5"), None);
    }
}
