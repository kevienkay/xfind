/// Windows: a notification-area icon on its own message-loop thread.
///
/// Win32 has no menu-bar equivalent: the icon lives in the notification area
/// and talks to us through a callback message posted to a window we own. That
/// window has to be pumped on a thread of its own — the UI thread is inside
/// GPUI's event loop and cannot wait on `GetMessageW` — so the tray runs on a
/// dedicated thread and hands clicks to the UI task over an async channel.
///
/// The window is a hidden top-level window rather than a message-only one on
/// purpose: `TaskbarCreated` is a broadcast, and message-only windows never
/// receive broadcasts, so an Explorer restart would leave a dead icon behind.
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread;

use async_channel::{Receiver, Sender};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetMessageW, LoadCursorW, LoadIconW, PostMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenuEx, TranslateMessage, IDC_ARROW,
    MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};

use super::TrayEvent;
use crate::i18n::{t, Key};

/// Callback message id the shell posts for the icon. `WM_APP` onwards is
/// reserved for the application; the value is private to this window class.
const CALLBACK: u32 = WM_APP + 1;
const ICON_ID: u32 = 1;
const APP_ICON_RESOURCE: usize = 1;
const CMD_SHOW: usize = 1;
const CMD_QUIT: usize = 2;

struct Shared {
    events: Sender<TrayEvent>,
    labels: Mutex<Labels>,
}

struct Labels {
    show: String,
    quit: String,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static EVENTS: OnceLock<Receiver<TrayEvent>> = OnceLock::new();
/// The hidden window that receives the icon's callback messages, kept so
/// `shutdown` can remove the icon from a thread that does not own it.
static ICON_HWND: AtomicIsize = AtomicIsize::new(0);
/// The `TaskbarCreated` message id, registered before the window exists so
/// the first broadcast cannot be missed. Zero means "not registered".
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn install() -> bool {
    let (tx, rx) = async_channel::unbounded();
    if EVENTS.set(rx).is_err() {
        // Already installed once: a second icon next to the first is not
        // an improvement, so report failure rather than double-install.
        return false;
    }
    let (ready_tx, ready_rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("tray".into())
        .spawn(move || run(tx, ready_tx));
    if spawned.is_err() {
        return false;
    }
    ready_rx.recv().unwrap_or(false)
}

pub fn refresh() {
    let Some(shared) = SHARED.get() else {
        return;
    };
    if let Ok(mut labels) = shared.labels.lock() {
        labels.show = t(Key::TrayShow).to_string();
        labels.quit = t(Key::TrayQuit).to_string();
    }
}

pub fn events() -> Option<Receiver<TrayEvent>> {
    EVENTS.get().cloned()
}

pub fn shutdown() {
    let hwnd = ICON_HWND.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return;
    }
    let mut icon: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    icon.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    icon.hWnd = hwnd;
    icon.uID = ICON_ID;
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &icon);
    }
}

fn run(events: Sender<TrayEvent>, ready: mpsc::Sender<bool>) {
    if SHARED
        .set(Shared {
            events,
            labels: Mutex::new(Labels {
                show: t(Key::TrayShow).to_string(),
                quit: t(Key::TrayQuit).to_string(),
            }),
        })
        .is_err()
    {
        let _ = ready.send(false);
        return;
    }
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("WingFindTrayWindow");
        let window_name = wide(crate::summon::TITLE);
        let taskbar_created = wide("TaskbarCreated");
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(taskbar_created.as_ptr()),
            Ordering::Relaxed,
        );
        let class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            window_name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            let _ = ready.send(false);
            return;
        }
        ICON_HWND.store(hwnd as isize, Ordering::Release);
        if !add_icon(hwnd) {
            let _ = ready.send(false);
            return;
        }
        let _ = ready.send(true);
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Add (or, after an Explorer restart, re-add) the notification icon.
unsafe fn add_icon(hwnd: HWND) -> bool {
    let mut icon: NOTIFYICONDATAW = std::mem::zeroed();
    icon.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    icon.hWnd = hwnd;
    icon.uID = ICON_ID;
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    icon.uCallbackMessage = CALLBACK;
    // Use the same shared icon resource as the GPUI window.
    icon.hIcon = LoadIconW(
        GetModuleHandleW(std::ptr::null()),
        APP_ICON_RESOURCE as *const u16,
    );
    if icon.hIcon.is_null() {
        return false;
    }
    for (slot, unit) in icon
        .szTip
        .iter_mut()
        .zip(crate::summon::TITLE.encode_utf16())
    {
        *slot = unit;
    }
    Shell_NotifyIconW(NIM_ADD, &icon) != 0
}

fn send(event: TrayEvent) {
    if let Some(shared) = SHARED.get() {
        let _ = shared.events.try_send(event);
    }
}

fn menu_labels() -> (String, String) {
    match SHARED.get().and_then(|s| s.labels.lock().ok()) {
        Some(labels) => (labels.show.clone(), labels.quit.clone()),
        None => (t(Key::TrayShow).to_string(), t(Key::TrayQuit).to_string()),
    }
}

/// Open the context menu at the pointer and act on the pick.
///
/// The menu is rebuilt on every open so a language change needs no window
/// message to take effect. `SetForegroundWindow` before the menu and a
/// posted `WM_NULL` after it are the documented pairing: without them the
/// menu stays on screen when the user clicks somewhere else.
unsafe fn show_menu(hwnd: HWND) {
    let (show, quit) = menu_labels();
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let show = wide(&show);
    let quit = wide(&quit);
    AppendMenuW(menu, MF_STRING, CMD_SHOW, show.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, CMD_QUIT, quit.as_ptr());
    let mut point = POINT { x: 0, y: 0 };
    GetCursorPos(&mut point);
    SetForegroundWindow(hwnd);
    let command = TrackPopupMenuEx(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_BOTTOMALIGN,
        point.x,
        point.y,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    match command as usize {
        CMD_SHOW => send(TrayEvent::Show),
        CMD_QUIT => send(TrayEvent::Quit),
        _ => {}
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == CALLBACK {
        match lparam as u32 {
            WM_LBUTTONUP => send(TrayEvent::Show),
            WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
            _ => {}
        }
        return 0;
    }
    let taskbar_created = TASKBAR_CREATED.load(Ordering::Relaxed);
    if taskbar_created != 0 && message == taskbar_created {
        add_icon(hwnd);
        return 0;
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}
