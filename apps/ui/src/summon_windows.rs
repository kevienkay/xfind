/// Windows: hide and restore the real window through its HWND.
///
/// GPUI's Windows backend exposes minimize but no hide, so a launcher that
/// wants "gone, not on the taskbar" has to call `ShowWindow` itself. The HWND
/// comes from the window handle GPUI already implements — no title lookup and
/// no global state, and the answer to "is it hidden" is the window's own
/// visibility, so minimizing from the taskbar and hiding from the hotkey look
/// the same to the toggle (both bring it back rather than hiding it twice).
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsIconic, IsWindowVisible, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
};

fn hwnd(window: &gpui_kit::Window) -> Option<HWND> {
    // `Window` has an inherent `window_handle()` returning GPUI's own
    // handle type, so the trait method has to be named explicitly.
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
        _ => None,
    }
}

pub fn is_hidden(window: &gpui_kit::Window) -> bool {
    match hwnd(window) {
        Some(hwnd) => unsafe { IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 },
        None => true,
    }
}

pub fn hide(window: &mut gpui_kit::Window) {
    if let Some(hwnd) = hwnd(window) {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub fn show(window: &mut gpui_kit::Window) {
    if let Some(hwnd) = hwnd(window) {
        unsafe {
            ShowWindow(
                hwnd,
                if IsIconic(hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
        }
    }
    // GPUI's activate restores, raises and works around the foreground
    // lock; doing it here too keeps Windows on the same path as macOS.
    window.activate_window();
}
