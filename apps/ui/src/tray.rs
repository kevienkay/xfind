//! The menu bar item.
//!
//! A launcher that lives behind a hotkey has no window most of the time. Once
//! the activation policy is `Accessory` — which is what removes the Dock icon,
//! and what every launcher does — there is nothing on screen at all. Without an
//! item in the menu bar that means: no way to tell whether the process is
//! running, no way to quit it without `kill`, and no way in at all when the
//! hotkey is taken by something else.
//!
//! So the item is not decoration. It is the only durable piece of UI this app
//! has, and it has to exist before the Dock icon goes away. This module does
//! both, in that order.
//!
//! # Why the menu and not a left-click action
//!
//! Alfred's icon opens a menu, and a menu is what this needs: two verbs, one of
//! which is "quit". A left-click action would have to guess which verb, and the
//! guess that matters — "show me the window" — is already what the hotkey does.
//!
//! # What is not here
//!
//! Rebuilding the index. It is the thing a user would actually reach for after
//! the results look stale, but the index belongs to the daemon and the UI has no
//! request for it yet. Adding a menu item that cannot do its job would be worse
//! than the empty space.

/// What a tray interaction asks the window to do.
///
/// macOS runs its menu items inside AppKit callbacks on the UI thread and acts
/// on them directly. Windows delivers them on the tray's own message-loop
/// thread, which has no GPUI handle, so they arrive as events on the UI task
/// instead — the same shape the hotkey uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Only the Windows tray constructs these; the macOS tray acts inside its
// AppKit callbacks, and the other platforms have no tray yet.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum TrayEvent {
    Show,
    Quit,
}

/// Put an item in the menu bar / notification area, and take the Dock icon away.
///
/// Returns whether there is now something to click. On platforms without a menu
/// bar item this is `false`, and the caller keeps whatever activation policy it
/// had — an app with neither a Dock icon nor a menu bar item cannot be quit.
pub fn install() -> bool {
    imp::install()
}

/// Re-label the menu after a language change.
///
/// The item is installed before the window exists and lives for the life of
/// the process, so the titles have to be rewritten in place rather than
/// installed again — a second status item would sit next to the first one.
pub fn refresh() {
    imp::refresh()
}

/// The stream of tray clicks, when the tray needs the UI task to act on them.
///
/// `None` on macOS, where the callbacks already run on the main thread.
pub fn events() -> Option<async_channel::Receiver<TrayEvent>> {
    imp::events()
}

/// Remove the tray icon before the process exits.
///
/// Windows leaves a ghost icon behind until the pointer passes over it unless
/// `NIM_DELETE` is called; macOS removes the item when the process exits.
pub fn shutdown() {
    imp::shutdown()
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;

    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSImage, NSMenu, NSMenuItem,
        NSSquareStatusItemLength, NSStatusBar, NSStatusItem,
    };
    use objc2_foundation::{NSData, NSSize, NSString};

    use crate::i18n::{t, Key};
    use crate::summon;

    thread_local! {
        /// The item and the object its menu items target.
        ///
        /// Both have to outlive `install`, and neither is kept alive by anything
        /// else: `NSStatusItem` is removed from the menu bar the moment it is
        /// released, and `NSMenuItem` does **not** retain its target — AppKit
        /// documents `setTarget:` as unretained, so a local would leave two menu
        /// items pointing at freed memory. A thread-local is the right home
        /// because AppKit objects are main-thread-only by construction.
        static ALIVE: RefCell<Option<Alive>> = const { RefCell::new(None) };
    }

    /// Held for its lifetime, never read. Both fields are here so that two
    /// Objective-C objects stay alive; reading them is not the point.
    #[allow(dead_code)]
    struct Alive {
        item: Retained<NSStatusItem>,
        target: Retained<Target>,
        show: Retained<NSMenuItem>,
        quit: Retained<NSMenuItem>,
    }

    #[derive(Default)]
    struct Ivars;

    define_class!(
        // SAFETY: `NSObject` places no requirements on subclasses, and `Target`
        // implements no `Drop`, so nothing here can outlive what it points at.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "WingFindMenuBar"]
        #[ivars = Ivars]
        struct Target;

        impl Target {
            /// Show the window. No GPUI handle is available in an AppKit
            /// callback and none is needed — the window is found by title.
            #[unsafe(method(showWindow:))]
            fn show_window(&self, _sender: Option<&NSMenuItem>) {
                summon::show_front();
            }

            /// Quit.
            ///
            /// `cx.quit()` is the tidy route and is unreachable from here: it
            /// needs `&mut App`, and this is an Objective-C method. `terminate:`
            /// is what the Quit item in every other app calls, and it loses
            /// nothing — the index belongs to the daemon, and the single
            /// instance lock is a file lock the kernel releases.
            #[unsafe(method(quitApp:))]
            fn quit(&self, _sender: Option<&NSMenuItem>) {
                NSApplication::sharedApplication(self.mtm()).terminate(None);
            }
        }
    );

    pub fn install() -> bool {
        // Every caller runs inside the GPUI run loop, which is the main thread.
        // A missing marker means the caller is a bug, not a runtime condition —
        // but returning `false` is still better than panicking in a UI path.
        let Some(mtm) = MainThreadMarker::new() else {
            return false;
        };

        let app = NSApplication::sharedApplication(mtm);
        let target: Retained<Target> = unsafe {
            let this = Target::alloc(mtm).set_ivars(Ivars);
            msg_send![super(this), init]
        };

        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSSquareStatusItemLength);
        let Some(button) = item.button(mtm) else {
            bar.removeStatusItem(&item);
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            return false;
        };
        let title = NSString::from_str(summon::TITLE);
        // Use the same artwork as the application and search window so the
        // menu bar entry is recognizable at its smaller size.
        let data = NSData::with_bytes(crate::APP_ICON);
        if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data) {
            icon.setSize(NSSize::new(18.0, 18.0));
            icon.setTemplate(false);
            icon.setAccessibilityDescription(Some(&title));
            button.setImage(Some(&icon));
        } else {
            button.setTitle(&NSString::from_str("WF"));
        }
        button.setToolTip(Some(&title));
        let _: () = unsafe { msg_send![&*button, setAccessibilityLabel: &*title] };
        item.setAutosaveName(Some(&NSString::from_str("dev.fastfind.menu-bar")));
        item.setVisible(true);

        let menu = NSMenu::new(mtm);
        let show = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(t(Key::TrayShow)),
                Some(sel!(showWindow:)),
                &NSString::from_str(""),
            )
        };
        // No key equivalent on purpose: a menu shortcut is registered with the
        // system, and the hotkey already is. Two registrations of the same chord
        // is a conflict, and the global one is the one that has to win.
        menu.addItem(&show);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let quit = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(t(Key::TrayQuit)),
                Some(sel!(quitApp:)),
                &NSString::from_str(""),
            )
        };
        menu.addItem(&quit);

        // `setTarget:` takes `&AnyObject`, and objc2 has no blanket coercion
        // from `&Target`; `msg_send!` is the supported way across.
        for item in [&show, &quit] {
            let _: () = unsafe { msg_send![item, setTarget: &*target] };
        }
        item.setMenu(Some(&menu));

        // Only now, with something to click: `Accessory` removes the Dock icon,
        // and an app with no Dock icon and no menu bar item has no way out
        // except `kill`.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        ALIVE.with(|slot| {
            *slot.borrow_mut() = Some(Alive {
                item,
                target,
                show,
                quit,
            })
        });
        true
    }

    pub fn refresh() {
        ALIVE.with(|slot| {
            if let Some(alive) = slot.borrow().as_ref() {
                alive.show.setTitle(&NSString::from_str(t(Key::TrayShow)));
                alive.quit.setTitle(&NSString::from_str(t(Key::TrayQuit)));
            }
        });
    }

    /// AppKit callbacks already run on the main thread; nothing is queued.
    pub fn events() -> Option<async_channel::Receiver<super::TrayEvent>> {
        None
    }

    pub fn shutdown() {}
}

#[cfg(target_os = "windows")]
#[path = "tray_windows.rs"]
mod imp;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    use super::TrayEvent;

    /// No tray on Linux yet, so no activation policy change either.
    pub fn install() -> bool {
        false
    }

    pub fn refresh() {}

    pub fn events() -> Option<async_channel::Receiver<TrayEvent>> {
        None
    }

    pub fn shutdown() {}
}
