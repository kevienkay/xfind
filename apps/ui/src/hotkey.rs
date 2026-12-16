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

use std::str::FromStr;
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use async_channel::Receiver;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::i18n::{tf, Key};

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

pub struct Hotkey {
    /// Held only for its lifetime: dropping the manager unregisters the key.
    manager: GlobalHotKeyManager,
    key: HotKey,
    active_id: Arc<AtomicU32>,
    spec: String,
    pressed: Receiver<()>,
}

impl Hotkey {
    /// Register `spec` and start the listener.
    ///
    /// Failure is not fatal: the window still works, it just cannot be
    /// summoned, and the status bar says why. Another instance of the app
    /// holding the same key is the common cause, and that is worth reporting
    /// rather than crashing on.
    pub fn install(spec: &str) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        if std::env::var("XDG_SESSION_TYPE")
            .is_ok_and(|session| session.eq_ignore_ascii_case("wayland"))
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
        {
            return Err(tf(Key::WaylandUnsupported, &[]));
        }
        let hotkey = HotKey::from_str(spec).map_err(|e| {
            tf(
                Key::HotkeyInvalidSpec,
                &[&format!("{spec:?}"), &e.to_string()],
            )
        })?;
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

        Ok(Self {
            manager,
            key: hotkey,
            active_id,
            spec: hotkey.to_string(),
            pressed: rx,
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

    pub fn set_spec(&mut self, spec: &str) -> Result<(), String> {
        let key =
            HotKey::from_str(spec).map_err(|e| tf(Key::ShortcutInvalid, &[&e.to_string()]))?;
        if key == self.key {
            return Ok(());
        }
        self.manager
            .register(key)
            .map_err(|e| tf(Key::ShortcutUnavailable, &[&e.to_string()]))?;
        if let Err(e) = self.manager.unregister(self.key) {
            let _ = self.manager.unregister(key);
            return Err(tf(Key::ShortcutChangeFailed, &[&e.to_string()]));
        }
        self.active_id.store(key.id(), Ordering::Relaxed);
        self.key = key;
        self.spec = key.to_string();
        Ok(())
    }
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
    use super::key_name;

    #[test]
    fn keys_are_named_the_way_the_keycap_is() {
        assert_eq!(key_name("KeyK"), "K");
        assert_eq!(key_name("Digit1"), "1");
        assert_eq!(key_name("space"), "Space");
        assert_eq!(key_name("F5"), "F5");
        assert_eq!(key_name("ArrowUp"), "ArrowUp");
    }
}
