//! Tray helpers: keeps the tray icon registered and sends the minimized window to the tray.
//!
//! Windows can drop the request that adds a tray icon, for example while the shell is busy when
//! the app starts. Slint adds its icon only once, and again only when Explorer restarts. The icon
//! is the way back to the window, so the app checks now and then that it is still there and asks
//! Slint to add it again if not.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Shell::{DefSubclassProc, NIM_MODIFY, NOTIFYICONDATAW, SetWindowSubclass, Shell_NotifyIconW};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, RegisterWindowMessageW, SC_MINIMIZE, SendMessageW, WM_SYSCOMMAND,
};
use windows::core::{PCWSTR, w};

/// Window class and icon id of Slint's hidden tray window (i-slint-core `system_tray/windows.rs`).
const SLINT_TRAY_CLASS: PCWSTR = w!("SlintSystemTrayWindow");
const SLINT_TRAY_UID: u32 = 1;
/// Id of the minimize-to-tray subclass on the main window.
const MINIMIZE_SUBCLASS_ID: usize = 1;

thread_local! {
    /// Hides the main window; runs on the UI thread when the window is minimized.
    static ON_MINIMIZE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// A top-level window of this process, found by its class and/or title.
fn own_window(class: PCWSTR, title: PCWSTR) -> Option<HWND> {
    let this_process = unsafe { GetCurrentProcessId() };
    let mut after = None;
    loop {
        let hwnd = unsafe { FindWindowExW(None, after, class, title) }.ok()?;
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) };
        if process == this_process {
            return Some(hwnd);
        }
        after = Some(hwnd);
    }
}

/// Whether the shell knows the icon. A modify that changes nothing fails only for an unknown icon.
fn registered(hwnd: HWND) -> bool {
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: SLINT_TRAY_UID,
        ..Default::default()
    };
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    Shown,
    /// The shell had lost the icon and it was added again.
    AddedAgain,
    /// Slint never created its tray window, so there is no icon to add.
    NotCreated,
}

/// Adds the tray icon again if the shell lost it.
pub fn ensure_icon() -> IconState {
    let Some(hwnd) = own_window(SLINT_TRAY_CLASS, PCWSTR::null()) else {
        return IconState::NotCreated;
    };
    if registered(hwnd) {
        return IconState::Shown;
    }
    // Slint adds its icon again when it receives the shell's "TaskbarCreated" broadcast.
    unsafe {
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        SendMessageW(hwnd, taskbar_created, Some(WPARAM(0)), Some(LPARAM(0)));
    }
    IconState::AddedAgain
}

unsafe extern "system" fn minimize_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_SYSCOMMAND && (wparam.0 & 0xFFF0) == SC_MINIMIZE as usize {
        // Hide through Slint once this message is handled, so Slint knows the window is hidden.
        let _ = slint::invoke_from_event_loop(|| {
            ON_MINIMIZE.with(|hide| {
                if let Some(hide) = hide.borrow().as_ref() {
                    hide();
                }
            });
        });
        return LRESULT(0);
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// Sets what minimizing the main window does (hide it to the tray).
pub fn on_minimize(hide: impl Fn() + 'static) {
    ON_MINIMIZE.with(|slot| *slot.borrow_mut() = Some(Box::new(hide)));
}

/// Makes the minimize button of the window with this title run [`on_minimize`] instead.
/// Call it after the window is shown; calling it again for the same window changes nothing.
pub fn minimize_to_tray(title: PCWSTR) {
    if let Some(hwnd) = own_window(PCWSTR::null(), title) {
        unsafe {
            let _ = SetWindowSubclass(hwnd, Some(minimize_proc), MINIMIZE_SUBCLASS_ID, 0);
        }
    }
}
