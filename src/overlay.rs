//! In-game overlay: a small always-on-top window that never takes the focus and lets every click
//! through. Nothing is injected into the game (anti-cheat safe), so it shows over games in windowed
//! and borderless mode but not in exclusive full screen. It shows only while a game is in front.
//!
//! It is drawn with GDI into a 32-bit bitmap with real transparency (`UpdateLayeredWindow`). GDI
//! cannot draw transparent text, so the text is drawn bright on black and its brightness becomes
//! the opacity: labels go into the red channel and values into the green one, so one pass gives
//! both. The window lives on the UI thread.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, FW_NORMAL, FW_SEMIBOLD, GdiFlush, GetDC, GetMonitorInfoW, GetTextExtentPoint32W, GetTextMetricsW,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, TEXTMETRICW, TRANSPARENT, TextOutW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, HWND_TOPMOST, KillTimer,
    RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SetTimer,
    SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Result, w};

use crate::config::{OverlayCorner, OverlaySettings};
use crate::i18n::{tr, trf};

/// What the overlay can show, read once a second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayReading {
    /// The active profile, e.g. "Game · GPU-heavy".
    pub profile: String,
    pub fps: Option<f32>,
    /// Input latency in milliseconds.
    pub latency_ms: Option<f32>,
    pub cpu_temp: Option<f32>,
    pub cpu_load: Option<f32>,
    pub cpu_power: Option<f32>,
    /// False when there is no NVIDIA GPU to read.
    pub gpu_present: bool,
    /// The GPU is powered down (and not read, so it can stay that way).
    pub gpu_asleep: bool,
    pub gpu_temp: Option<f32>,
    pub gpu_load: Option<f32>,
    pub gpu_power: Option<f32>,
    /// The faster of the two fans.
    pub fan_rpm: Option<u32>,
}

/// One piece of overlay text: a dimmer label (may be empty) and its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub label: String,
    pub value: String,
}

/// The overlay text as lines of items: side by side gives one line, stacked one item per line.
pub fn arrange(reading: &OverlayReading, settings: &OverlaySettings) -> Vec<Vec<Item>> {
    // Each part (FPS, CPU, GPU, fans) with its values, short ("65°") and long ("65 °C").
    let dash = || ("–".to_string(), "–".to_string());
    let temp = |t: Option<f32>| t.map_or_else(dash, |t| (format!("{t:.0}°"), format!("{t:.0} °C")));
    let load = |p: Option<f32>| p.map_or_else(dash, |p| (format!("{p:.0}%"), format!("{p:.0} %")));
    let watts = |w: Option<f32>| w.map_or_else(dash, |w| (format!("{w:.0}W"), format!("{w:.0} W")));

    let mut parts: Vec<(String, Vec<(String, String)>)> = Vec::new();
    if settings.show_profile && !reading.profile.is_empty() {
        parts.push((String::new(), vec![(reading.profile.clone(), reading.profile.clone())]));
    }
    if settings.show_fps {
        let fps = reading.fps.map_or_else(|| ("–".to_string(), "– FPS".to_string()), |f| (format!("{f:.0}"), format!("{f:.0} FPS")));
        parts.push(("FPS".into(), vec![fps]));
    }
    if settings.show_latency {
        let latency = reading
            .latency_ms
            .map_or_else(|| ("–".to_string(), "– ms".to_string()), |ms| (format!("{ms:.0}ms"), format!("{ms:.0} ms")));
        parts.push((tr("LAT"), vec![latency]));
    }
    let mut cpu = Vec::new();
    if settings.show_cpu_temp {
        cpu.push(temp(reading.cpu_temp));
    }
    if settings.show_cpu_load {
        cpu.push(load(reading.cpu_load));
    }
    if settings.show_cpu_power {
        cpu.push(watts(reading.cpu_power));
    }
    if !cpu.is_empty() {
        parts.push(("CPU".into(), cpu));
    }
    let gpu_shown = settings.show_gpu_temp || settings.show_gpu_load || settings.show_gpu_power;
    if reading.gpu_present && gpu_shown {
        let mut gpu = Vec::new();
        if reading.gpu_asleep {
            gpu.push((tr("asleep"), tr("GPU asleep")));
        } else {
            if settings.show_gpu_temp {
                gpu.push(temp(reading.gpu_temp));
            }
            if settings.show_gpu_load {
                gpu.push(load(reading.gpu_load));
            }
            if settings.show_gpu_power {
                gpu.push(watts(reading.gpu_power));
            }
        }
        parts.push(("GPU".into(), gpu));
    }
    if settings.show_fans {
        let fans = reading.fan_rpm.map_or_else(|| ("–".to_string(), trf("{} rpm", &[&"–"])), |r| (r.to_string(), trf("{} rpm", &[&r])));
        parts.push((tr("FAN"), vec![fans]));
    }

    let items: Vec<Item> = if settings.grouped {
        parts
            .iter()
            .map(|(label, values)| Item {
                label: label.to_string(),
                value: values.iter().map(|(short, _)| short.as_str()).collect::<Vec<_>>().join(" "),
            })
            .collect()
    } else if settings.stacked {
        // One value per line, each with its part's name.
        parts
            .iter()
            .flat_map(|(label, values)| values.iter().map(move |(short, _)| Item { label: label.to_string(), value: short.clone() }))
            .collect()
    } else {
        // One line of values with their units.
        parts
            .iter()
            .flat_map(|(_, values)| values.iter().map(|(_, long)| Item { label: String::new(), value: long.clone() }))
            .collect()
    };
    if items.is_empty() {
        Vec::new()
    } else if settings.stacked {
        items.into_iter().map(|item| vec![item]).collect()
    } else {
        vec![items]
    }
}

/// Top-left corner for a window of `size` in `corner` of `area`, `margin` away from the edges.
pub fn position(corner: OverlayCorner, area: RECT, size: (i32, i32), margin: i32) -> (i32, i32) {
    let x = match corner.column() {
        0 => area.left + margin,
        1 => area.left + (area.right - area.left - size.0) / 2,
        _ => area.right - margin - size.0,
    };
    let y = if corner.is_top() { area.top + margin } else { area.bottom - margin - size.1 };
    (x, y)
}

/// The monitor of the window in front (the game while playing) and its DPI.
pub fn foreground_monitor() -> (RECT, u32) {
    unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let area = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcMonitor
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1080 }
        };
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_err() {
            dpi_x = 96;
        }
        (area, dpi_x.max(96))
    }
}

/// Opacity of labels relative to values, and of the text shadow.
const LABEL_ALPHA: f32 = 0.6;
const SHADOW_ALPHA: f32 = 0.45;

/// What was last put on screen, so an unchanged second costs nothing.
#[derive(Clone, PartialEq)]
struct Drawn {
    lines: Vec<Vec<Item>>,
    settings: OverlaySettings,
    area: RECT,
    dpi: u32,
}

pub struct Overlay {
    hwnd: HWND,
    /// The user wants it shown (it is hidden while there is nothing to show).
    wanted: Cell<bool>,
    /// A game is in front: the overlay only shows over games.
    in_game: Cell<bool>,
    lines: RefCell<Vec<Vec<Item>>>,
    settings: RefCell<OverlaySettings>,
    drawn: RefCell<Option<Drawn>>,
    bounds: Cell<Option<RECT>>,
    /// Tells us when another window comes to the front (see `foreground_changed`).
    hook: HWINEVENTHOOK,
}

impl Overlay {
    /// Creates the (hidden) overlay window.
    pub fn create() -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("SilentPerformanceOverlay");
            let window_class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&window_class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("Silent Performance overlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            // Out of context: Windows calls back on this thread through its message loop.
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            Ok(Self {
                hwnd,
                hook,
                wanted: Cell::new(false),
                in_game: Cell::new(false),
                lines: RefCell::new(Vec::new()),
                settings: RefCell::new(OverlaySettings::default()),
                drawn: RefCell::new(None),
                bounds: Cell::new(None),
            })
        }
    }

    pub fn is_visible(&self) -> bool {
        self.wanted.get()
    }

    pub fn set_visible(&self, visible: bool) {
        self.wanted.set(visible);
        self.refresh();
    }

    /// Turned on and a game is in front, so it is on screen.
    pub fn is_shown(&self) -> bool {
        self.wanted.get() && self.in_game.get()
    }

    /// Whether a game is in front. Returns true if that changed.
    pub fn set_in_game(&self, in_game: bool) -> bool {
        if self.in_game.replace(in_game) == in_game {
            return false;
        }
        self.refresh();
        true
    }

    /// Where it is on screen while shown.
    pub fn bounds(&self) -> Option<RECT> {
        self.bounds.get()
    }

    /// New text or look (called about once a second).
    pub fn update(&self, lines: Vec<Vec<Item>>, settings: &OverlaySettings) {
        *self.lines.borrow_mut() = lines;
        *self.settings.borrow_mut() = settings.clone();
        self.refresh();
    }

    fn refresh(&self) {
        let lines = self.lines.borrow().clone();
        if !self.is_shown() || lines.is_empty() {
            self.hide();
            return;
        }
        let (area, dpi) = foreground_monitor();
        let next = Drawn { lines, settings: self.settings.borrow().clone(), area, dpi };
        if self.bounds.get().is_some() && self.drawn.borrow().as_ref() == Some(&next) {
            return;
        }
        match unsafe { draw(self.hwnd, &next) } {
            Some(bounds) => {
                if self.bounds.get().is_none() {
                    unsafe {
                        let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    }
                    keep_on_top(self.hwnd);
                    SHOWN.with(|shown| shown.set(Some(self.hwnd)));
                }
                self.bounds.set(Some(bounds));
                *self.drawn.borrow_mut() = Some(next);
            }
            None => self.hide(),
        }
    }

    fn hide(&self) {
        if self.bounds.take().is_some() {
            SHOWN.with(|shown| shown.set(None));
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        *self.drawn.borrow_mut() = None;
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.hook);
        }
    }
}

thread_local! {
    /// The overlay window while it is on screen.
    static SHOWN: Cell<Option<HWND>> = const { Cell::new(None) };
    /// Called when another window comes to the front (see `on_foreground_change`).
    static ON_FOREGROUND: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Runs `callback` on this thread whenever another window comes to the front, so the overlay can
/// follow the game right away instead of at the next once-a-second update.
pub fn on_foreground_change(callback: impl Fn() + 'static) {
    ON_FOREGROUND.with(|slot| *slot.borrow_mut() = Some(Box::new(callback)));
}

/// Timer that puts the overlay on top once more shortly after another window came to the front.
const ON_TOP_AGAIN: usize = 1;

/// Puts the overlay above every other window without taking the focus.
fn keep_on_top(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
    }
}

/// Another window (usually the game) came to the front and may now cover the overlay: put the
/// overlay back on top right away and again half a second later, once the game has settled.
/// Nothing runs while the window in front stays the same.
unsafe extern "system" fn foreground_changed(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    ON_FOREGROUND.with(|slot| {
        if let Some(callback) = slot.borrow().as_ref() {
            callback();
        }
    });
    if let Some(hwnd) = SHOWN.with(Cell::get) {
        keep_on_top(hwnd);
        unsafe {
            SetTimer(Some(hwnd), ON_TOP_AGAIN, 500, None);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_TIMER && wparam.0 == ON_TOP_AGAIN {
        unsafe {
            let _ = KillTimer(Some(hwnd), ON_TOP_AGAIN);
        }
        if SHOWN.with(Cell::get).is_some() {
            keep_on_top(hwnd);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Lays the text out, draws it and puts it on screen. Returns where it went.
unsafe fn draw(hwnd: HWND, drawn: &Drawn) -> Option<RECT> {
    let settings = &drawn.settings;
    let scale = drawn.dpi as f32 / 96.0;
    let px = |v: f32| (v * scale).round() as i32;
    let text_px = px(settings.text_size as f32);
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let font = CreateFontW(
            -text_px,
            0,
            0,
            0,
            (if settings.bold { FW_SEMIBOLD.0 } else { FW_NORMAL.0 }) as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, font.into());
        let measure = |text: &str| -> i32 {
            if text.is_empty() {
                return 0;
            }
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &wide(text), &mut size);
            size.cx
        };
        let mut metrics = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut metrics);
        let line_height = metrics.tmHeight.max(1);

        // Positions of every label and value.
        let pad_x = (text_px as f32 * 0.55).round() as i32;
        let pad_y = ((text_px as f32 * 0.2).round() as i32).max(2);
        let label_gap = (text_px as f32 * 0.3).round() as i32;
        let item_gap = text_px;
        let mut runs: Vec<(i32, i32, &str, bool)> = Vec::new();
        let mut width = 0;
        if settings.stacked {
            let label_column = drawn.lines.iter().flatten().map(|i| measure(&i.label)).max().unwrap_or(0);
            let value_x = pad_x + if label_column > 0 { label_column + label_gap } else { 0 };
            for (row, item) in drawn.lines.iter().flatten().enumerate() {
                let y = pad_y + row as i32 * line_height;
                runs.push((pad_x, y, &item.label, true));
                runs.push((value_x, y, &item.value, false));
                width = width.max(value_x + measure(&item.value) + pad_x);
            }
        } else {
            for (row, line) in drawn.lines.iter().enumerate() {
                let y = pad_y + row as i32 * line_height;
                let mut x = pad_x;
                for (i, item) in line.iter().enumerate() {
                    if i > 0 {
                        x += item_gap;
                    }
                    if !item.label.is_empty() {
                        runs.push((x, y, &item.label, true));
                        x += measure(&item.label) + label_gap;
                    }
                    runs.push((x, y, &item.value, false));
                    x += measure(&item.value);
                }
                width = width.max(x + pad_x);
            }
        }
        let rows = if settings.stacked { drawn.lines.iter().flatten().count() } else { drawn.lines.len() };
        let height = pad_y * 2 + rows as i32 * line_height;

        let mut result = None;
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        if width > 0 && height > 0 {
            if let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                let old_bitmap = SelectObject(dc, bitmap.into());
                let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (width * height * 4) as usize);
                pixels.fill(0);
                SetBkMode(dc, TRANSPARENT);
                for (x, y, text, label) in &runs {
                    if text.is_empty() {
                        continue;
                    }
                    SetTextColor(dc, if *label { COLORREF(0x0000FF) } else { COLORREF(0x00FF00) });
                    let _ = TextOutW(dc, *x, *y, &wide(text));
                }
                let _ = GdiFlush();
                // Bitmap bytes are blue, green, red, unused: labels in red, values in green.
                let coverage: Vec<(u8, u8)> = pixels.chunks_exact(4).map(|p| (p[2], p[1])).collect();
                let radii = corner_radii(settings.corner, settings.edge_distance, (text_px as f32 * 0.35).max(3.0));
                compose(pixels, &coverage, width as usize, height as usize, settings, radii);

                let (x, y) = position(settings.corner, drawn.area, (width, height), px(settings.edge_distance as f32));
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let shown = UpdateLayeredWindow(
                    hwnd,
                    Some(screen),
                    Some(&POINT { x, y }),
                    Some(&SIZE { cx: width, cy: height }),
                    Some(dc),
                    Some(&POINT { x: 0, y: 0 }),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                if shown.is_ok() {
                    result = Some(RECT { left: x, top: y, right: x + width, bottom: y + height });
                }
                SelectObject(dc, old_bitmap);
                let _ = DeleteObject(bitmap.into());
            }
        }
        SelectObject(dc, old_font);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        result
    }
}

/// Corner rounding (top left, top right, bottom right, bottom left): corners against a screen edge stay
/// square so the overlay sits flush there.
fn corner_radii(corner: OverlayCorner, edge_distance: u32, radius: f32) -> [f32; 4] {
    let flush = edge_distance == 0;
    let top = flush && corner.is_top();
    let bottom = flush && !corner.is_top();
    let left = flush && corner.column() == 0;
    let right = flush && corner.column() == 2;
    let round = |square: bool| if square { 0.0 } else { radius };
    [round(top || left), round(top || right), round(bottom || right), round(bottom || left)]
}

/// Turns label/value coverage into the final picture: background with rounded corners, a soft
/// shadow under the text, then labels and values. Writes premultiplied blue, green, red, alpha.
fn compose(pixels: &mut [u8], coverage: &[(u8, u8)], width: usize, height: usize, settings: &OverlaySettings, radii: [f32; 4]) {
    let rgb = |c: u32| [((c >> 16) & 0xFF) as f32 / 255.0, ((c >> 8) & 0xFF) as f32 / 255.0, (c & 0xFF) as f32 / 255.0];
    let text = rgb(settings.text_color);
    let background = rgb(settings.background_color);
    let background_alpha = settings.background_opacity as f32 / 100.0;
    let (w, h) = (width as f32, height as f32);
    for y in 0..height {
        for x in 0..width {
            // Premultiplied red, green, blue and alpha, built up layer by layer.
            let mut out = [0.0f32; 4];
            let mut over = |color: [f32; 3], alpha: f32| {
                let keep = 1.0 - alpha;
                for c in 0..3 {
                    out[c] = color[c] * alpha + out[c] * keep;
                }
                out[3] = alpha + out[3] * keep;
            };
            if background_alpha > 0.0 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let (left, top) = (px < w / 2.0, py < h / 2.0);
                let radius = match (top, left) {
                    (true, true) => radii[0],
                    (true, false) => radii[1],
                    (false, false) => radii[2],
                    (false, true) => radii[3],
                };
                let dx = if left { radius - px } else { px - (w - radius) };
                let dy = if top { radius - py } else { py - (h - radius) };
                let inside = if radius > 0.0 && dx > 0.0 && dy > 0.0 { (radius - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0) } else { 1.0 };
                over(background, background_alpha * inside);
            }
            if x > 0 && y > 0 {
                let (label, value) = coverage[(y - 1) * width + x - 1];
                let shadow = label.max(value) as f32 / 255.0;
                if shadow > 0.0 {
                    over([0.0; 3], SHADOW_ALPHA * shadow);
                }
            }
            let (label, value) = coverage[y * width + x];
            if label > 0 {
                over(text, LABEL_ALPHA * label as f32 / 255.0);
            }
            if value > 0 {
                over(text, value as f32 / 255.0);
            }
            let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            let i = (y * width + x) * 4;
            pixels[i] = byte(out[2]);
            pixels[i + 1] = byte(out[1]);
            pixels[i + 2] = byte(out[0]);
            pixels[i + 3] = byte(out[3]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OverlayItem;

    fn reading() -> OverlayReading {
        OverlayReading {
            profile: "Game · GPU-heavy".into(),
            fps: Some(119.6),
            latency_ms: None,
            cpu_temp: Some(65.2),
            cpu_load: Some(40.0),
            cpu_power: Some(28.4),
            gpu_present: true,
            gpu_asleep: false,
            gpu_temp: Some(72.0),
            gpu_load: Some(95.0),
            gpu_power: Some(88.0),
            fan_rpm: Some(3500),
        }
    }

    fn text(lines: &[Vec<Item>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.iter()
                    .map(|i| if i.label.is_empty() { i.value.clone() } else { format!("{} {}", i.label, i.value) })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .collect()
    }

    #[test]
    fn default_is_one_grouped_line() {
        let lines = arrange(&reading(), &OverlaySettings::default());
        assert_eq!(text(&lines), ["FPS 120 | CPU 65° 40% | GPU 72° 95% 88W | FAN 3500"]);
    }

    #[test]
    fn the_four_layouts() {
        let mut s = OverlaySettings { show_gpu_power: false, show_cpu_load: false, ..Default::default() };
        s.stacked = true;
        assert_eq!(text(&arrange(&reading(), &s)), ["FPS 120", "CPU 65°", "GPU 72° 95%", "FAN 3500"]);
        s.grouped = false;
        assert_eq!(text(&arrange(&reading(), &s)), ["FPS 120", "CPU 65°", "GPU 72°", "GPU 95%", "FAN 3500"]);
        s.stacked = false;
        assert_eq!(text(&arrange(&reading(), &s)), ["120 FPS | 65 °C | 72 °C | 95 % | 3500 rpm"]);
    }

    #[test]
    fn missing_values_and_a_sleeping_gpu() {
        let mut r = reading();
        r.fps = None;
        r.gpu_asleep = true;
        r.fan_rpm = None;
        let s = OverlaySettings { show_profile: true, ..Default::default() };
        assert_eq!(text(&arrange(&r, &s)), ["Game · GPU-heavy | FPS – | CPU 65° 40% | GPU asleep | FAN –"]);
        r.gpu_present = false;
        assert_eq!(text(&arrange(&r, &s)), ["Game · GPU-heavy | FPS – | CPU 65° 40% | FAN –"]);
        let mut nothing = OverlaySettings::default();
        for item in OverlayItem::ALL {
            nothing.set_shown(item, false);
        }
        assert!(arrange(&r, &nothing).is_empty());
    }

    #[test]
    fn corners_of_the_screen() {
        let area = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let size = (200, 30);
        assert_eq!(position(OverlayCorner::TopLeft, area, size, 8), (1928, 8));
        assert_eq!(position(OverlayCorner::TopCenter, area, size, 8), (2780, 8));
        assert_eq!(position(OverlayCorner::TopRight, area, size, 8), (3632, 8));
        assert_eq!(position(OverlayCorner::BottomRight, area, size, 8), (3632, 1042));
    }

    #[test]
    fn corners_against_the_screen_edge_stay_square() {
        assert_eq!(corner_radii(OverlayCorner::TopLeft, 0, 4.0), [0.0, 0.0, 4.0, 0.0]);
        assert_eq!(corner_radii(OverlayCorner::TopCenter, 0, 4.0), [0.0, 0.0, 4.0, 4.0]);
        assert_eq!(corner_radii(OverlayCorner::BottomRight, 0, 4.0), [4.0, 0.0, 0.0, 0.0]);
        assert_eq!(corner_radii(OverlayCorner::TopLeft, 8, 4.0), [4.0; 4]);
    }

    #[test]
    fn picture_has_round_corners_and_solid_text() {
        let settings = OverlaySettings { text_color: 0xFFFFFF, background_color: 0x000000, background_opacity: 50, ..Default::default() };
        let (w, h) = (20usize, 10usize);
        let mut coverage = vec![(0u8, 0u8); w * h];
        coverage[5 * w + 10] = (0, 255);
        let mut pixels = vec![0u8; w * h * 4];
        compose(&mut pixels, &coverage, w, h, &settings, [4.0; 4]);
        let pixel = |x: usize, y: usize| &pixels[(y * w + x) * 4..(y * w + x) * 4 + 4];
        assert_eq!(pixel(0, 0)[3], 0, "outside the rounded corner");
        assert_eq!(pixel(10, 2), [0, 0, 0, 128], "half transparent black background");
        assert_eq!(pixel(10, 5), [255, 255, 255, 255], "fully covered white text");
        assert!(pixel(11, 6)[3] > 128, "shadow below and right of the text");
    }
}
