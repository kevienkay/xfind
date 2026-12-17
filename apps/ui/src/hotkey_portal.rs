//! Wayland global shortcuts through the desktop portal.
//!
//! A Wayland client cannot grab a system-wide key for itself: the compositor
//! owns the keyboard. The only supported route is
//! `org.freedesktop.portal.GlobalShortcuts`: the app opens a session, asks for
//! a shortcut with a preferred trigger, the portal shows a confirmation dialog
//! (that is where the user picks or changes the chord), and from then on the
//! portal emits `Activated` on the session whenever the shortcut is pressed.
//!
//! The dialog is answered by a person, so binding cannot happen during
//! startup. Only opening the session is waited on (it is a local D-Bus call);
//! the bind and the signal loop run on this module's own thread, and a refusal
//! — the user cancelled, the portal denied it — is reported through
//! [`Hotkey::problems`] once the window is already up.

use std::time::Duration;

use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
use ashpd::desktop::CreateSessionOptions;
use async_channel::Sender;
use futures_lite::StreamExt;
use global_hotkey::hotkey::HotKey;

use super::{portal_trigger, Backend, Hotkey};
use crate::i18n::{t, tf, Key};

/// The portal-side id for the one shortcut this app binds.
const SHORTCUT_ID: &str = "toggle";

/// How long startup waits for the portal to open a session.
const SESSION_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn install(hotkey: HotKey, spec: &str) -> Result<Hotkey, String> {
    let (press_tx, press_rx) = async_channel::unbounded();
    let (problem_tx, problem_rx) = async_channel::unbounded();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let trigger = portal_trigger(spec);
    let description = t(Key::TrayShow).to_string();
    std::thread::Builder::new()
        .name("hotkey-portal".into())
        .spawn(move || {
            async_io::block_on(run(press_tx, problem_tx, ready_tx, description, trigger));
        })
        .map_err(|e| tf(Key::HotkeyThread, &[&e.to_string()]))?;
    match ready_rx.recv_timeout(SESSION_TIMEOUT) {
        Ok(Ok(())) => Ok(Hotkey {
            backend: Backend::Portal,
            spec: hotkey.to_string(),
            pressed: press_rx,
            problems: problem_rx,
        }),
        Ok(Err(message)) => Err(message),
        // The portal did not answer at all; the window still opens, and the
        // status bar says why the key is dead.
        Err(_) => Err(t(Key::WaylandUnsupported).to_string()),
    }
}

async fn run(
    press_tx: Sender<()>,
    problem_tx: Sender<String>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
    description: String,
    trigger: Option<String>,
) {
    let shortcuts = match GlobalShortcuts::new().await {
        Ok(shortcuts) => shortcuts,
        Err(_) => {
            let _ = ready_tx.send(Err(t(Key::WaylandUnsupported).to_string()));
            return;
        }
    };
    let session = match shortcuts
        .create_session(CreateSessionOptions::default())
        .await
    {
        Ok(session) => session,
        Err(_) => {
            let _ = ready_tx.send(Err(t(Key::WaylandUnsupported).to_string()));
            return;
        }
    };
    if ready_tx.send(Ok(())).is_err() {
        // Startup gave up waiting, so nothing will read the presses.
        return;
    }
    // Subscribed before binding so an activation right after the user confirms
    // is not lost.
    let activated = match shortcuts.receive_activated().await {
        Ok(stream) => stream,
        Err(error) => {
            let _ = problem_tx.try_send(tf(Key::PortalShortcutFailed, &[&error.to_string()]));
            return;
        }
    };
    let request = match shortcuts
        .bind_shortcuts(
            &session,
            &[NewShortcut::new(SHORTCUT_ID, description).preferred_trigger(trigger.as_deref())],
            None,
            BindShortcutsOptions::default(),
        )
        .await
    {
        Ok(request) => request,
        Err(error) => {
            let _ = problem_tx.try_send(tf(Key::PortalShortcutFailed, &[&error.to_string()]));
            return;
        }
    };
    // `bind_shortcuts` returned once the portal answered, so the response is
    // already here: either the bound set or the user's refusal.
    match request.response() {
        Ok(bound) if !bound.shortcuts().is_empty() => {}
        Ok(_) => {
            let _ = problem_tx.try_send(tf(Key::PortalShortcutFailed, &["no shortcut was bound"]));
            return;
        }
        Err(error) => {
            let _ = problem_tx.try_send(tf(Key::PortalShortcutFailed, &[&error.to_string()]));
            return;
        }
    }
    let mut activated = std::pin::pin!(activated);
    while let Some(signal) = activated.next().await {
        if signal.shortcut_id() == SHORTCUT_ID && press_tx.try_send(()).is_err() {
            break;
        }
    }
}
