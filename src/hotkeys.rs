//! Global keyboard shortcuts. They work while a game has the focus, because Windows handles them
//! before the game sees the keys. A background thread registers them and waits for presses.

use windows::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    /// Show or hide the overlay.
    ToggleOverlay,
    /// Make the overlay clickable (to pick a mode with the mouse) or click-through again.
    ToggleOverlayClicks,
    /// Switch to a mode: 0 Quiet, 1 Balanced, 2 Game, 3 Max.
    Mode(i32),
}

/// The shortcuts: Ctrl+Shift plus a key.
const KEYS: [(char, Hotkey); 6] = [
    ('O', Hotkey::ToggleOverlay),
    ('M', Hotkey::ToggleOverlayClicks),
    ('1', Hotkey::Mode(0)),
    ('2', Hotkey::Mode(1)),
    ('3', Hotkey::Mode(2)),
    ('4', Hotkey::Mode(3)),
];

/// Human-readable form, e.g. "Ctrl+Shift+O".
pub fn describe(hotkey: Hotkey) -> String {
    KEYS.iter().find(|(_, h)| *h == hotkey).map(|(key, _)| format!("Ctrl+Shift+{key}")).unwrap_or_default()
}

/// Registers the shortcuts on a background thread and calls `on_press` for each press.
/// Returns the shortcuts that could not be registered (another program already uses them).
pub fn spawn(on_press: impl Fn(Hotkey) + Send + 'static) -> std::sync::mpsc::Receiver<Vec<String>> {
    let (report, result) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().name("hotkeys".into()).spawn(move || {
        let modifiers: HOT_KEY_MODIFIERS = MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT;
        let mut failed = Vec::new();
        for (id, (key, hotkey)) in KEYS.iter().enumerate() {
            // Registered for this thread (no window): WM_HOTKEY arrives in its message queue.
            if unsafe { RegisterHotKey(None, id as i32 + 1, modifiers, *key as u32) }.is_err() {
                failed.push(describe(*hotkey));
            }
        }
        let _ = report.send(failed);
        let mut message = MSG::default();
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
            if message.message == WM_HOTKEY {
                if let Some((_, hotkey)) = KEYS.get((message.wParam.0 as usize).wrapping_sub(1)) {
                    on_press(*hotkey);
                }
            }
        }
    });
    result
}
