//! In-game overlay: a small always-on-top window drawn with GDI. Nothing is injected into the game
//! (anti-cheat safe), so it shows over games in windowed and borderless mode but not in exclusive
//! full screen. Normally clicks pass through it and it never takes the focus; in click mode it
//! takes the focus and shows the four mode buttons.
//!
//! The window lives on the UI thread, whose event loop also delivers its messages.

use std::cell::RefCell;
use std::rc::Rc;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint,
    FW_NORMAL, FW_SEMIBOLD, FillRect, GetMonitorInfoW, HDC, HFONT, InvalidateRect, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromWindow, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW, HWND_TOPMOST, IDC_ARROW,
    IsWindowVisible, LWA_ALPHA, LoadCursorW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, WINDOW_EX_STYLE,
    WM_ERASEBKGND, WM_LBUTTONDOWN, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Result, w};

const MODE_NAMES: [&str; 4] = ["Quiet", "Balanced", "Game", "Max"];

/// What the overlay shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayContent {
    /// The active profile, e.g. "Game · GPU-heavy".
    pub title: String,
    pub lines: Vec<String>,
    /// 0 Quiet, 1 Balanced, 2 Game, 3 Max: highlighted in click mode.
    pub active_mode: i32,
    /// Shown under the buttons in click mode, e.g. "Ctrl+Shift+M: back to the game".
    pub click_hint: String,
}

struct State {
    content: OverlayContent,
    clickable: bool,
    on_mode: Rc<dyn Fn(i32)>,
    /// The window (the game) to give the focus back to when click mode ends.
    previous_foreground: Option<HWND>,
    /// Mode buttons as last drawn, in window pixels.
    buttons: Vec<RECT>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Sizes in pixels at 96 DPI.
const PADDING: i32 = 10;
const WIDTH: i32 = 250;
const TITLE_HEIGHT: i32 = 22;
const LINE_HEIGHT: i32 = 19;
const BUTTON_HEIGHT: i32 = 28;
const BUTTON_GAP: i32 = 5;
const MARGIN: i32 = 16;
/// Whole-window opacity (0–255).
const OPACITY: u8 = 225;

const BACKGROUND: COLORREF = rgb(24, 24, 24);
const TEXT: COLORREF = rgb(236, 236, 236);
const DIM_TEXT: COLORREF = rgb(170, 170, 170);
/// The app's accent (selected mode button).
const ACCENT: COLORREF = rgb(214, 196, 180);
const BUTTON: COLORREF = rgb(58, 58, 58);
const BUTTON_ACTIVE_TEXT: COLORREF = rgb(24, 24, 24);

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

pub struct Overlay {
    hwnd: HWND,
}

impl Overlay {
    /// Creates the (hidden) overlay window. `on_mode` is called when a mode button is clicked.
    pub fn create(on_mode: impl Fn(i32) + 'static) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("SilentPerformanceOverlay");
            let window_class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            RegisterClassW(&window_class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("Silent Performance overlay"),
                WS_POPUP,
                MARGIN,
                MARGIN,
                WIDTH,
                100,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            SetLayeredWindowAttributes(hwnd, COLORREF(0), OPACITY, LWA_ALPHA)?;
            STATE.with(|state| {
                *state.borrow_mut() = Some(State {
                    content: OverlayContent::default(),
                    clickable: false,
                    on_mode: Rc::new(on_mode),
                    previous_foreground: None,
                    buttons: Vec::new(),
                });
            });
            Ok(Self { hwnd })
        }
    }

    pub fn is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    pub fn set_visible(&self, visible: bool) {
        if !visible && self.is_clickable() {
            self.set_clickable(false);
        }
        unsafe {
            if visible {
                self.place();
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub fn is_clickable(&self) -> bool {
        STATE.with(|state| state.borrow().as_ref().is_some_and(|s| s.clickable))
    }

    /// Click mode: the overlay takes the focus (the game shows the mouse pointer) and its mode
    /// buttons can be clicked. Leaving it gives the focus back to the game.
    pub fn set_clickable(&self, clickable: bool) {
        if clickable && !self.is_visible() {
            self.set_visible(true);
        }
        set_clickable(self.hwnd, clickable);
        self.place();
    }

    /// New values to show (called about once a second while visible).
    pub fn update(&self, content: OverlayContent) {
        let changed = STATE.with(|state| {
            let mut state = state.borrow_mut();
            let Some(state) = state.as_mut() else { return false };
            let changed = state.content != content;
            state.content = content;
            changed
        });
        if self.is_visible() {
            self.place();
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(self.hwnd), None, false);
                }
            }
        }
    }

    /// Size for the content, top-left corner of the monitor the game is on, above other windows.
    fn place(&self) {
        unsafe {
            let scale = GetDpiForWindow(self.hwnd).max(96) as f32 / 96.0;
            let height = STATE.with(|state| state.borrow().as_ref().map_or(100, |s| content_height(s, scale)));
            // The game is the foreground window, unless the overlay itself took the focus.
            let reference = if self.is_clickable() { self.hwnd } else { GetForegroundWindow() };
            let monitor = MonitorFromWindow(reference, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let origin = if GetMonitorInfoW(monitor, &mut info).as_bool() {
                (info.rcMonitor.left, info.rcMonitor.top)
            } else {
                (0, 0)
            };
            let margin = px(MARGIN, scale);
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                origin.0 + margin,
                origin.1 + margin,
                px(WIDTH, scale),
                height,
                SWP_NOACTIVATE,
            );
        }
    }
}

fn px(value: i32, scale: f32) -> i32 {
    (value as f32 * scale).round() as i32
}

fn content_height(state: &State, scale: f32) -> i32 {
    let mut height = PADDING * 2 + TITLE_HEIGHT + LINE_HEIGHT * state.content.lines.len() as i32;
    if state.clickable {
        height += BUTTON_GAP * 2 + BUTTON_HEIGHT + LINE_HEIGHT;
    }
    px(height, scale)
}

fn set_clickable(hwnd: HWND, clickable: bool) {
    let was = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut()?;
        let was = state.clickable;
        state.clickable = clickable;
        Some(was)
    });
    if was != Some(!clickable) {
        return;
    }
    unsafe {
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let passive = WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
        let style = if clickable { style & !passive } else { style | passive };
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style.0 as isize);
        if clickable {
            let previous = GetForegroundWindow();
            STATE.with(|state| {
                if let Some(state) = state.borrow_mut().as_mut() {
                    state.previous_foreground = (previous != hwnd).then_some(previous);
                }
            });
            let _ = SetForegroundWindow(hwnd);
        } else {
            let previous = STATE.with(|state| state.borrow_mut().as_mut().and_then(|s| s.previous_foreground.take()));
            if let Some(previous) = previous {
                let _ = SetForegroundWindow(previous);
            }
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe { paint(hwnd) };
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let clicked = STATE.with(|state| {
                let state = state.borrow();
                let state = state.as_ref()?;
                let index = state.buttons.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)?;
                Some((index as i32, state.on_mode.clone()))
            });
            if let Some((mode, on_mode)) = clicked {
                on_mode(mode);
                // Picked: back to the game.
                set_clickable(hwnd, false);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe fn paint(hwnd: HWND) {
    unsafe {
        let mut paint_struct = PAINTSTRUCT::default();
        let screen = BeginPaint(hwnd, &mut paint_struct);
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let width = px(WIDTH, scale);
        let height = STATE.with(|state| state.borrow().as_ref().map_or(100, |s| content_height(s, scale)));

        // Draw into memory first so the overlay never flickers.
        let memory = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let old_bitmap = SelectObject(memory, bitmap.into());
        draw(memory, width, height, scale);
        let _ = BitBlt(screen, 0, 0, width, height, Some(memory), 0, 0, SRCCOPY);
        SelectObject(memory, old_bitmap);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        let _ = EndPaint(hwnd, &paint_struct);
    }
}

fn font(size: i32, weight: u32, scale: f32) -> HFONT {
    unsafe {
        CreateFontW(-px(size, scale), 0, 0, 0, weight as i32, 0, 0, 0, Default::default(), Default::default(),
            Default::default(), Default::default(), 0, w!("Segoe UI"))
    }
}

fn text(dc: HDC, value: &str, mut rect: RECT, format: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT, color: COLORREF) {
    let mut wide: Vec<u16> = value.encode_utf16().collect();
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(dc, &mut wide, &mut rect, format | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
    }
}

fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn draw(dc: HDC, width: i32, height: i32, scale: f32) {
    let Some((content, clickable)) = STATE.with(|state| state.borrow().as_ref().map(|s| (s.content.clone(), s.clickable)))
    else {
        return;
    };
    fill(dc, &RECT { left: 0, top: 0, right: width, bottom: height }, BACKGROUND);
    unsafe {
        SetBkMode(dc, TRANSPARENT);
    }
    let left = px(PADDING, scale);
    let right = width - px(PADDING, scale);
    let mut top = px(PADDING, scale);

    let title_font = font(15, FW_SEMIBOLD.0, scale);
    let body_font = font(13, FW_NORMAL.0, scale);
    let old_font = unsafe { SelectObject(dc, title_font.into()) };
    let row = |top: i32, h: i32| RECT { left, top, right, bottom: top + px(h, scale) };
    text(dc, &content.title, row(top, TITLE_HEIGHT), DT_LEFT | DT_VCENTER, ACCENT);
    top += px(TITLE_HEIGHT, scale);

    unsafe { SelectObject(dc, body_font.into()) };
    for line in &content.lines {
        text(dc, line, row(top, LINE_HEIGHT), DT_LEFT | DT_VCENTER, TEXT);
        top += px(LINE_HEIGHT, scale);
    }

    let mut buttons = Vec::new();
    if clickable {
        top += px(BUTTON_GAP, scale);
        let gap = px(BUTTON_GAP, scale);
        let button_width = (right - left - gap * 3) / 4;
        for (i, name) in MODE_NAMES.iter().enumerate() {
            let x = left + i as i32 * (button_width + gap);
            let rect = RECT { left: x, top, right: x + button_width, bottom: top + px(BUTTON_HEIGHT, scale) };
            let active = i as i32 == content.active_mode;
            fill(dc, &rect, if active { ACCENT } else { BUTTON });
            text(dc, name, rect, DT_CENTER | DT_VCENTER, if active { BUTTON_ACTIVE_TEXT } else { TEXT });
            buttons.push(rect);
        }
        top += px(BUTTON_HEIGHT + BUTTON_GAP, scale);
        text(dc, &content.click_hint, row(top, LINE_HEIGHT), DT_LEFT | DT_VCENTER, DIM_TEXT);
    }
    STATE.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.buttons = buttons;
        }
    });

    unsafe {
        SelectObject(dc, old_font);
        let _ = DeleteObject(title_font.into());
        let _ = DeleteObject(body_font.into());
    }
}
