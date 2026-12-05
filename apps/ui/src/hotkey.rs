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

use async_channel::Receiver;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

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
    _manager: GlobalHotKeyManager,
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
        let hotkey = HotKey::from_str(spec).map_err(|e| format!("hotkey {spec:?}: {e}"))?;
        let manager = GlobalHotKeyManager::new().map_err(|e| format!("hotkey manager: {e}"))?;
        manager
            .register(hotkey)
            .map_err(|e| format!("cannot register {spec}: {e}"))?;

        let (tx, rx) = async_channel::unbounded();
        let id = hotkey.id();
        std::thread::Builder::new()
            .name("hotkey".into())
            .spawn(move || {
                let events = GlobalHotKeyEvent::receiver();
                while let Ok(event) = events.recv() {
                    // Pressed only: Released arrives for the same keystroke and
                    // would toggle straight back.
                    if event.id == id && event.state == HotKeyState::Pressed {
                        if tx.try_send(()).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("hotkey thread: {e}"))?;

        Ok(Self {
            _manager: manager,
            spec: hotkey.to_string(),
            pressed: rx,
        })
    }

    /// How the key is written in the status bar: ⌘⇧Space, not meta+shift+space.
    pub fn label(&self) -> String {
        let mut out = String::new();
        for part in self.spec.split('+') {
            match part {
                "meta" if cfg!(target_os = "macos") => out.push('⌘'),
                "meta" => out.push_str("Cmd+"),
                "shift" if cfg!(target_os = "macos") => out.push('⇧'),
                "shift" => out.push_str("Shift+"),
                "alt" if cfg!(target_os = "macos") => out.push('⌥'),
                "alt" => out.push_str("Alt+"),
                "control" if cfg!(target_os = "macos") => out.push('⌃'),
                "control" => out.push_str("Ctrl+"),
                "space" => out.push_str("Space"),
                other => {
                    let mut chars = other.chars();
                    if let Some(first) = chars.next() {
                        out.extend(first.to_uppercase());
                        out.push_str(chars.as_str());
                    }
                }
            }
        }
        out
    }

    /// Wait for the next press. Resolves only when the app is quitting.
    pub async fn next_press(&self) {
        let _ = self.pressed.recv().await;
    }
}
