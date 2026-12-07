//! Global keyboard shortcuts. They work while a game has the focus, because Windows handles them
//! before the game sees the keys. A background thread registers them and waits for presses; the
//! user can change them in Settings, and the thread registers the new ones right away.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, HOT_KEY_MODIFIERS, MAPVK_VK_TO_VSC, MOD_NOREPEAT, MapVirtualKeyW, RegisterHotKey, UnregisterHotKey,
    VkKeyScanW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    /// Show or hide the overlay.
    ToggleOverlay,
    /// Open or close the quick menu (modes, profiles, readings and graphs).
    ToggleMenu,
    /// Switch to a mode: 0 Quiet, 1 Balanced, 2 Game, 3 Max.
    Mode(i32),
}

impl Hotkey {
    /// Every action, in the order of the settings list.
    pub const ALL: [Hotkey; 6] =
        [Hotkey::ToggleOverlay, Hotkey::ToggleMenu, Hotkey::Mode(0), Hotkey::Mode(1), Hotkey::Mode(2), Hotkey::Mode(3)];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&h| h == self).unwrap_or(0)
    }
}

/// Modifier keys, as RegisterHotKey numbers them.
const ALT: u32 = 0x1;
const CTRL: u32 = 0x2;
const SHIFT: u32 = 0x4;
const WIN: u32 = 0x8;
const MODIFIERS: [(u32, &str); 4] = [(CTRL, "Ctrl"), (ALT, "Alt"), (SHIFT, "Shift"), (WIN, "Win")];

const VK_F1: u32 = 0x70;
const VK_F24: u32 = 0x87;
/// Keys with a name of their own in the settings file (Windows virtual-key codes).
const NAMED_KEYS: [(&str, u32); 15] = [
    ("Tab", 0x09),
    ("Pause", 0x13),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("PrintScreen", 0x2C),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("ScrollLock", 0x91),
];
/// Keys that only modify others (Shift, Ctrl, Alt, the Windows keys and their left/right forms).
const MODIFIER_KEYS: [u32; 11] = [0x10, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5];

/// A key combination: modifier keys and one other key (a Windows virtual-key code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub modifiers: u32,
    pub key: u32,
}

impl Shortcut {
    /// Reads the settings form, e.g. "Ctrl+Shift+O", "Alt+F10" or "Ctrl+0xBA".
    pub fn parse(text: &str) -> Option<Self> {
        let mut modifiers = 0;
        let mut key = None;
        for part in text.split('+').map(str::trim) {
            match MODIFIERS.iter().find(|(_, name)| name.eq_ignore_ascii_case(part)) {
                Some((flag, _)) => modifiers |= flag,
                None if key.is_none() => key = Some(key_code(part)?),
                None => return None,
            }
        }
        let shortcut = Self { modifiers, key: key? };
        shortcut.allowed().then_some(shortcut)
    }

    /// The settings form: English names, the same on every keyboard layout.
    pub fn to_setting(self) -> String {
        let key = match self.key {
            0x30..=0x39 | 0x41..=0x5A => char::from(self.key as u8).to_string(),
            VK_F1..=VK_F24 => format!("F{}", self.key - VK_F1 + 1),
            _ => match NAMED_KEYS.iter().find(|(_, code)| *code == self.key) {
                Some((name, _)) => name.to_string(),
                None => format!("0x{:02X}", self.key),
            },
        };
        self.with_modifiers(key)
    }

    /// For the user: the modifiers and the key as this keyboard layout names it.
    pub fn describe(self) -> String {
        let key = match self.key {
            0x30..=0x39 | 0x41..=0x5A => char::from(self.key as u8).to_string(),
            VK_F1..=VK_F24 => format!("F{}", self.key - VK_F1 + 1),
            _ => key_name(self.key).unwrap_or_else(|| format!("0x{:02X}", self.key)),
        };
        self.with_modifiers(key)
    }

    fn with_modifiers(self, key: String) -> String {
        let mut parts: Vec<String> =
            MODIFIERS.iter().filter(|(flag, _)| self.modifiers & flag != 0).map(|(_, name)| name.to_string()).collect();
        parts.push(key);
        parts.join("+")
    }

    /// Ctrl, Alt or Win with a key, or an F key alone. A plain key, even with Shift, would fire
    /// while typing.
    pub fn allowed(self) -> bool {
        let f_key = (VK_F1..=VK_F24).contains(&self.key);
        self.key != 0 && self.key < 0x100 && !MODIFIER_KEYS.contains(&self.key) && (f_key || self.modifiers & (CTRL | ALT | WIN) != 0)
    }

    /// The key the window reported (its text, as Slint gives it) with the modifiers held.
    pub fn from_key_text(text: &str, ctrl: bool, alt: bool, shift: bool, win: bool) -> Option<Self> {
        let modifiers = [(ctrl, CTRL), (alt, ALT), (shift, SHIFT), (win, WIN)]
            .iter()
            .filter(|(held, _)| *held)
            .fold(0, |all, (_, flag)| all | flag);
        let c = text.chars().next()?;
        let key = match c {
            '\u{F704}'..='\u{F71B}' => VK_F1 + (c as u32 - 0xF704),
            '\u{F700}' => 0x26,
            '\u{F701}' => 0x28,
            '\u{F702}' => 0x25,
            '\u{F703}' => 0x27,
            '\u{F727}' => 0x2D,
            '\u{F729}' => 0x24,
            '\u{F72B}' => 0x23,
            '\u{F72C}' => 0x21,
            '\u{F72D}' => 0x22,
            '\u{F72F}' => 0x91,
            '\u{F730}' => 0x13,
            '\u{F731}' => 0x2C,
            '\u{7F}' => 0x2E,
            ' ' => 0x20,
            '\t' => 0x09,
            'a'..='z' | 'A'..='Z' => c.to_ascii_uppercase() as u32,
            '0'..='9' => c as u32,
            // Other characters: the key that types it on this keyboard layout (with Shift held,
            // "!" is the 1 key on most layouts).
            c if !c.is_control() && (c as u32) < 0xF700 => {
                let mut units = [0u16; 2];
                let scan = unsafe { VkKeyScanW(*c.encode_utf16(&mut units).first()?) };
                if scan == -1 {
                    return None;
                }
                (scan as u16 & 0xFF) as u32
            }
            _ => return None,
        };
        Some(Self { modifiers, key })
    }
}

fn key_code(name: &str) -> Option<u32> {
    if let Some(hex) = name.strip_prefix("0x").or_else(|| name.strip_prefix("0X")) {
        return u32::from_str_radix(hex, 16).ok();
    }
    if let Some((_, code)) = NAMED_KEYS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        return Some(*code);
    }
    if let Some(number) = name.strip_prefix(['F', 'f']).and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&number)
    {
        return Some(VK_F1 + number - 1);
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase() as u32),
        _ => None,
    }
}

/// The key's name on this keyboard layout, e.g. "Ins" or "Ö".
fn key_name(key: u32) -> Option<String> {
    // Navigation keys share scan codes with the number pad; the extended bit picks them.
    let extended = matches!(key, 0x21..=0x28 | 0x2D | 0x2E);
    let scan = unsafe { MapVirtualKeyW(key, MAPVK_VK_TO_VSC) };
    if scan == 0 {
        return None;
    }
    let lparam = ((scan << 16) | if extended { 1 << 24 } else { 0 }) as i32;
    let mut buffer = [0u16; 64];
    let len = unsafe { GetKeyNameTextW(lparam, &mut buffer) };
    (len > 0).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

/// Tells the shortcut thread to register `Wanted` again.
const WM_UPDATE: u32 = WM_APP + 1;

#[derive(Clone, Copy, Default)]
struct Wanted {
    shortcuts: [Option<Shortcut>; 6],
    /// While a new shortcut is being entered nothing is registered, so the keys reach the window.
    paused: bool,
}

/// The running shortcuts.
pub struct Hotkeys {
    thread: u32,
    wanted: Arc<Mutex<Wanted>>,
}

impl Hotkeys {
    /// Registers `shortcuts` (in `Hotkey::ALL` order) instead of the current ones.
    pub fn set(&self, shortcuts: [Option<Shortcut>; 6]) {
        self.change(|wanted| wanted.shortcuts = shortcuts);
    }

    /// Takes every shortcut away while a new one is entered, and back afterwards.
    pub fn pause(&self, paused: bool) {
        self.change(|wanted| wanted.paused = paused);
    }

    fn change(&self, edit: impl FnOnce(&mut Wanted)) {
        if let Ok(mut wanted) = self.wanted.lock() {
            edit(&mut wanted);
        }
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_UPDATE, Default::default(), Default::default());
        }
    }
}

/// Registers the shortcuts on a background thread and calls `on_press` for each press. The
/// receiver gets, after each registration, the actions whose shortcut another program already uses.
pub fn spawn(shortcuts: [Option<Shortcut>; 6], on_press: impl Fn(Hotkey) + Send + 'static) -> (Hotkeys, Receiver<Vec<Hotkey>>) {
    let wanted = Arc::new(Mutex::new(Wanted { shortcuts, paused: false }));
    let (report, failures) = mpsc::channel();
    let (ready, thread) = mpsc::channel();
    let shared = wanted.clone();
    let _ = std::thread::Builder::new().name("hotkeys".into()).spawn(move || {
        let mut message = MSG::default();
        // Creates the thread's message queue, so WM_UPDATE can be posted to it from now on.
        unsafe {
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        }
        let _ = ready.send(unsafe { GetCurrentThreadId() });
        let mut registered = [false; 6];
        register(&shared, &mut registered, &report);
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
            match message.message {
                WM_HOTKEY => {
                    if let Some(hotkey) = Hotkey::ALL.get((message.wParam.0).wrapping_sub(1)) {
                        on_press(*hotkey);
                    }
                }
                WM_UPDATE => register(&shared, &mut registered, &report),
                _ => {}
            }
        }
    });
    let thread = thread.recv().unwrap_or(0);
    (Hotkeys { thread, wanted }, failures)
}

/// Takes the registered shortcuts away and registers the wanted ones (none while paused).
fn register(wanted: &Mutex<Wanted>, registered: &mut [bool; 6], report: &Sender<Vec<Hotkey>>) {
    let wanted = wanted.lock().map(|w| *w).unwrap_or_default();
    for (index, done) in registered.iter_mut().enumerate() {
        if std::mem::take(done) {
            unsafe {
                let _ = UnregisterHotKey(None, index as i32 + 1);
            }
        }
    }
    if wanted.paused {
        return;
    }
    let mut failed = Vec::new();
    for (index, shortcut) in wanted.shortcuts.iter().enumerate() {
        let Some(shortcut) = shortcut else { continue };
        let modifiers = HOT_KEY_MODIFIERS(shortcut.modifiers) | MOD_NOREPEAT;
        // Registered for this thread (no window): WM_HOTKEY arrives in its message queue.
        match unsafe { RegisterHotKey(None, index as i32 + 1, modifiers, shortcut.key) } {
            Ok(()) => registered[index] = true,
            Err(_) => failed.push(Hotkey::ALL[index]),
        }
    }
    let _ = report.send(failed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_form_reads_back() {
        for text in ["Ctrl+Shift+O", "Alt+F10", "F9", "Ctrl+Alt+PageUp", "Shift+Win+5", "Ctrl+0xBA"] {
            assert_eq!(Shortcut::parse(text).map(|s| s.to_setting()).as_deref(), Some(text));
        }
        assert_eq!(Shortcut::parse("shift+ctrl+o"), Shortcut::parse("Ctrl+Shift+O"));
    }

    #[test]
    fn keys_that_fire_while_typing_are_refused() {
        assert_eq!(Shortcut::parse("O"), None);
        assert_eq!(Shortcut::parse("Shift+O"), None);
        assert_eq!(Shortcut::parse("Ctrl+Shift"), None);
        assert_eq!(Shortcut::parse("Ctrl+O+P"), None);
        assert_eq!(Shortcut::parse(""), None);
        assert!(Shortcut::parse("F12").is_some());
    }

    #[test]
    fn window_keys_become_shortcuts() {
        assert_eq!(Shortcut::from_key_text("o", true, false, true, false), Shortcut::parse("Ctrl+Shift+O"));
        assert_eq!(Shortcut::from_key_text("\u{F70D}", false, true, false, false), Shortcut::parse("Alt+F10"));
        assert_eq!(Shortcut::from_key_text("\u{10}", true, false, true, false).filter(|s| s.allowed()), None);
    }
}
