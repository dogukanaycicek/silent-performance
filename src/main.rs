#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, SetProcessWorkingSetSize};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, IsUserAnAdmin, SIGDN_FILESYSPATH, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, FindWindowExW,
    FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, HWND_MESSAGE, MSGFLT_ALLOW, PostMessageW, RegisterClassW,
    RegisterWindowMessageW, SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WNDCLASSW,
};
use windows::core::{HSTRING, PCWSTR, w};

use silent_performance::config::{
    BiosMode, Config, FanProfile, Language, Mode, OverlayCorner, OverlayItem, OverlaySettings, PerformanceProfile, Profile,
};
use silent_performance::controller::{self, Command, ControlState, Snapshot};
use silent_performance::fps::{FpsCounter, FrameStats};
use silent_performance::games::{self, Game, GameEvent, GameIndex, GameTracker, ProcessWatcher};
use silent_performance::hotkeys::{self, Hotkey, Shortcut};
use silent_performance::overlay::{self, Overlay, OverlayReading};
use silent_performance::background::Relief;
use silent_performance::i18n::{self, tr, trf};
use silent_performance::{autostart, cpu_clock, device, log, power, system_check, tray as tray_icon, watchdog};

thread_local! {
    /// Runs shortcut presses on the UI thread (the shortcut thread only sends the key over).
    static HOTKEY_HANDLER: RefCell<Option<Rc<dyn Fn(Hotkey)>>> = const { RefCell::new(None) };
}

slint::include_modules!();

const HISTORY_LEN: usize = 120;
/// Width of the quick menu in app.slint, in pixels at 100 % scaling.
const MENU_WIDTH: f32 = 400.0;

#[derive(Default)]
struct History {
    cpu: VecDeque<f32>,
    gpu: VecDeque<f32>,
    /// One sample per second for the quick menu's graphs; `None` leaves a gap in the line.
    fps: VecDeque<Option<f32>>,
    cpu_w: VecDeque<Option<f32>>,
    gpu_w: VecDeque<Option<f32>>,
    fan_cpu: VecDeque<Option<f32>>,
    fan_gpu: VecDeque<Option<f32>>,
}

impl History {
    fn push(queue: &mut VecDeque<f32>, value: Option<f32>) {
        if let Some(v) = value {
            if queue.len() == HISTORY_LEN {
                queue.pop_front();
            }
            queue.push_back(v);
        }
    }

    fn push_sample(queue: &mut VecDeque<Option<f32>>, value: Option<f32>) {
        if queue.len() == HISTORY_LEN {
            queue.pop_front();
        }
        queue.push_back(value);
    }

    /// Path commands for a series with gaps: `low` at the bottom, `high` at the top, newest
    /// sample at the right edge.
    fn gap_path(queue: &VecDeque<Option<f32>>, width: f32, height: f32, low: f32, high: f32) -> String {
        if width <= 0.0 || height <= 0.0 || high <= low {
            return String::new();
        }
        let offset = HISTORY_LEN - queue.len();
        let step = width / (HISTORY_LEN - 1) as f32;
        let mut commands = String::new();
        let mut drawing = false;
        for (i, value) in queue.iter().enumerate() {
            let Some(v) = value else {
                drawing = false;
                continue;
            };
            let x = (offset + i) as f32 * step;
            let y = ((high - v) / (high - low)).clamp(0.0, 1.0) * height;
            let _ = write!(commands, "{}{x:.1} {y:.1} ", if drawing { "L " } else { "M " });
            drawing = true;
        }
        commands
    }

    /// Top of a graph's scale: at least `minimum`, else the highest sample rounded up to `step`.
    fn scale_top(queues: &[&VecDeque<Option<f32>>], minimum: f32, step: f32) -> f32 {
        let highest = queues.iter().flat_map(|q| q.iter().flatten()).fold(0.0f32, |a, b| a.max(*b));
        minimum.max((highest / step).ceil() * step)
    }

    /// SVG-like path commands in chart pixels: 100 °C at the top, 30 °C at the bottom,
    /// newest sample at the right edge.
    fn path(queue: &VecDeque<f32>, width: f32, height: f32) -> String {
        if width <= 0.0 || height <= 0.0 {
            return String::new();
        }
        let offset = HISTORY_LEN - queue.len();
        let step = width / (HISTORY_LEN - 1) as f32;
        let mut commands = String::new();
        for (i, t) in queue.iter().enumerate() {
            let x = (offset + i) as f32 * step;
            let y = ((100.0 - t) / 70.0).clamp(0.0, 1.0) * height;
            let _ = write!(commands, "{}{x:.1} {y:.1} ", if i == 0 { "M " } else { "L " });
        }
        commands
    }
}

fn status_text(state: ControlState) -> (&'static str, bool) {
    match state {
        ControlState::Starting => ("Starting…", false),
        ControlState::Active => ("Fan control on", false),
        ControlState::Emergency => ("Full speed: critical temperature", true),
        ControlState::Paused => ("BIOS automatic fans", false),
        ControlState::NoAccess => ("Monitoring only", true),
        ControlState::Unavailable => ("HP BIOS interface not found", true),
        ControlState::Unsupported => ("Monitoring only: device not supported", true),
    }
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Quiet => "Quiet",
        Mode::Balanced => "Balanced",
        Mode::Game => "Game",
        Mode::Max => "Max",
    }
}

fn display_name(profile: &Profile) -> String {
    if profile.mode == Mode::Max && profile.builtin {
        tr("Max")
    } else {
        format!("{} · {}", tr(mode_name(profile.mode)), tr(&profile.name))
    }
}

fn apply_fan_to_ui(window: &AppWindow, fan: FanProfile) {
    window.set_min_rpm(fan.min_rpm as f32);
    window.set_max_rpm(fan.max_rpm as f32);
    window.set_start_c(fan.start_c as f32);
    window.set_full_c(fan.full_c as f32);
    window.set_boost_rpm(fan.boost_rpm as f32);
}

fn apply_performance_to_ui(window: &AppWindow, performance: PerformanceProfile) {
    window.set_perf_bios_mode(performance.bios_mode.index());
    window.set_perf_cpu_w(performance.cpu_power_w as f32);
    window.set_perf_cpu_c(performance.cpu_temp_c as f32);
    window.set_perf_cpu_turbo(performance.cpu_turbo);
    // The slider's top means no limit (stored as 0).
    let cpu_max = match cpu_clock::clock_range() {
        Some(r) if performance.cpu_max_mhz == 0 || performance.cpu_max_mhz >= r.top_setting_mhz() => r.top_setting_mhz(),
        Some(r) => performance.cpu_max_mhz.max(r.lowest_setting_mhz()),
        None => 0,
    };
    window.set_perf_cpu_max(cpu_max as f32);
    window.set_perf_gpu_boost(performance.gpu_boost);
    window.set_perf_gpu_target(performance.gpu_target_c as f32);
    window.set_perf_gpu_clock(performance.gpu_clock_limit_mhz as f32);
    window.set_perf_gpu_core_offset(performance.gpu_core_offset_mhz as f32);
    window.set_perf_gpu_memory_offset(performance.gpu_memory_offset_mhz as f32);
    window.set_perf_gpu_core_offset_saved(performance.gpu_core_offset_mhz as f32);
    window.set_perf_gpu_memory_offset_saved(performance.gpu_memory_offset_mhz as f32);
}

/// Shows the keyboard shortcuts in the window, the tray menu and the quick menu.
fn show_shortcuts(window: &AppWindow, tray: &AppTray, menu: &QuickMenu, config: &Config) {
    let texts: Vec<SharedString> =
        config.shortcuts.all().iter().map(|s| s.map(Shortcut::describe).unwrap_or_default().into()).collect();
    tray.set_overlay_shortcut(texts[Hotkey::ToggleOverlay.index()].clone());
    let menu_keys = texts[Hotkey::ToggleMenu.index()].clone();
    menu.set_close_hint(match menu_keys.is_empty() {
        true => tr("Esc: back to the game").into(),
        false => trf("Esc or {}: back to the game", &[&menu_keys]).into(),
    });
    window.set_shortcut_texts(ModelRc::new(VecModel::from(texts)));
}

/// The tab where the overlay also shows over the app's own window.
const OVERLAY_TAB: i32 = 4;

/// Shows the active mode, its profiles and the active profile's settings.
fn show_profile(window: &AppWindow, tray: &AppTray, menu: &QuickMenu, config: &Config) {
    let active = config.active_profile();
    window.set_active_mode(active.mode.index());
    tray.set_active_mode(active.mode.index());
    menu.set_active_mode(active.mode.index());
    let items: Vec<ProfileItem> = config
        .profiles_in(active.mode)
        .map(|p| ProfileItem { id: p.id.clone().into(), name: tr(&p.name).into() })
        .collect();
    let items = ModelRc::new(VecModel::from(items));
    window.set_mode_profiles(items.clone());
    menu.set_mode_profiles(items);
    window.set_active_profile_id(active.id.clone().into());
    menu.set_active_profile_id(active.id.clone().into());
    window.set_active_profile_name(display_name(active).into());
    menu.set_active_profile_name(display_name(active).into());
    window.set_active_builtin(active.builtin);
    apply_fan_to_ui(window, active.fan);
    apply_performance_to_ui(window, active.performance);
}

/// Fills the main window with the latest readings (only while it is open).
fn update_ui(window: &AppWindow, snapshot: &Snapshot, history: &History) {
    let cpu = snapshot.cpu;
    window.set_cpu_temp(cpu.temp_c.map(|t| format!("{t:.0} °C")).unwrap_or_else(|| "--".into()).into());
    window.set_cpu_detail(
        trf(
            "{}{} · {} load",
            &[
                &snapshot.cpu_power.map(|p| format!("{:.0} W · ", p.socket_w)).unwrap_or_default(),
                &cpu.clock_mhz.map(|c| format!("{:.2} GHz", c / 1000.0)).unwrap_or_else(|| "-- GHz".into()),
                &cpu.usage_pct.map(|u| trf("{}%", &[&format!("{u:.0}")])).unwrap_or_else(|| "--".into()),
            ],
        )
        .into(),
    );
    window.set_cpu_detail2(
        snapshot
            .cpu_power
            .map(|p| trf("Limits {} W · {} °C", &[&format!("{:.0}", p.stapm_limit_w), &format!("{:.0}", p.tctl_limit_c)]))
            .unwrap_or_default()
            .into(),
    );

    match &snapshot.gpu {
        Some(gpu) if gpu.asleep => {
            window.set_gpu_temp(tr("Asleep").into());
            window.set_gpu_detail(tr("Powered down to save energy").into());
            window.set_gpu_detail2(tr("Not read while asleep, so it can stay asleep").into());
        }
        Some(gpu) => {
            window.set_gpu_temp(format!("{:.0} °C", gpu.temp_c).into());
            window.set_gpu_detail(trf("{} W · {} MHz · {}% load", &[&format!("{:.0}", gpu.power_w), &gpu.clock_mhz, &gpu.usage_pct]).into());
            let limit = match (snapshot.gpu_clock_limit, snapshot.gpu_thermal_limited) {
                (Some(mhz), true) => trf(" · held at {} MHz (temp)", &[&mhz]),
                (Some(mhz), false) => trf(" · limit {} MHz", &[&mhz]),
                (None, _) => String::new(),
            };
            window.set_gpu_detail2(
                format!("VRAM {:.1} / {:.1} GB{limit}", gpu.vram_used_mb as f32 / 1024.0, gpu.vram_total_mb as f32 / 1024.0).into(),
            );
        }
        None => {
            window.set_gpu_temp("--".into());
            window.set_gpu_detail(tr("NVIDIA GPU not available").into());
            window.set_gpu_detail2("".into());
        }
    }

    let rpm = |v: Option<u32>| v.map(|r| r.to_string()).unwrap_or_else(|| "--".into());
    window.set_fan_main(format!("{} / {}", rpm(snapshot.fan_rpm[0]), rpm(snapshot.fan_rpm[1])).into());
    window.set_fan_detail(
        match (snapshot.state, snapshot.fan_target_rpm) {
            (ControlState::NoAccess, _) => tr("rpm · needs administrator"),
            (ControlState::Paused, _) => tr("rpm (CPU / GPU) · BIOS automatic"),
            (_, Some(target)) if snapshot.fan_boost => trf("rpm (CPU / GPU) · short boost to {}", &[&target]),
            (_, Some(target)) => trf("rpm (CPU / GPU) · target {}", &[&target]),
            _ => tr("rpm (CPU / GPU)"),
        }
        .into(),
    );

    let memory = snapshot.memory;
    if memory.total_mb > 0 {
        window.set_memory_main(format!("{:.1} / {:.1} GB", memory.used_mb as f32 / 1024.0, memory.total_mb as f32 / 1024.0).into());
        window.set_memory_detail(trf("{}% RAM used", &[&(memory.used_mb * 100 / memory.total_mb)]).into());
    }

    window.set_gpu_offset_problem(
        snapshot.gpu_offset_error.as_ref().map(|e| trf("The GPU driver did not accept the clock offsets: {}", &[e])).unwrap_or_default().into(),
    );

    let (status, warning) = status_text(snapshot.state);
    window.set_status_text(tr(status).into());
    window.set_status_warning(warning);

    let (width, height) = (window.get_chart_width(), window.get_chart_height());
    window.set_cpu_path(History::path(&history.cpu, width, height).into());
    window.set_gpu_path(History::path(&history.gpu, width, height).into());
    window.set_cpu_values(ModelRc::new(VecModel::from(Vec::from(history.cpu.clone()))));
    window.set_gpu_values(ModelRc::new(VecModel::from(Vec::from(history.gpu.clone()))));
}

/// Adds this second's readings to the graphs (also while no window shows them).
fn record_history(history: &mut History, snapshot: &Snapshot) {
    History::push(&mut history.cpu, snapshot.cpu.temp_c);
    let awake_gpu = snapshot.gpu.as_ref().filter(|g| !g.asleep);
    History::push(&mut history.gpu, awake_gpu.map(|g| g.temp_c));
    History::push_sample(&mut history.cpu_w, snapshot.cpu_power.map(|p| p.socket_w));
    History::push_sample(&mut history.gpu_w, awake_gpu.map(|g| g.power_w));
    History::push_sample(&mut history.fan_cpu, snapshot.fan_rpm[0].map(|r| r as f32));
    History::push_sample(&mut history.fan_gpu, snapshot.fan_rpm[1].map(|r| r as f32));
}

/// The tray icon's hover text.
fn update_tray(tray: &AppTray, profile: &str, snapshot: &Snapshot) {
    let rpm = |v: Option<u32>| v.map(|r| r.to_string()).unwrap_or_else(|| "--".into());
    tray.set_tray_tooltip(
        trf(
            "Silent Performance · {}\nCPU {} · GPU {} · {} rpm",
            &[
                &profile,
                &snapshot.cpu.temp_c.map(|t| format!("{t:.0} °C")).unwrap_or_else(|| "--".into()),
                &match &snapshot.gpu {
                    Some(g) if g.asleep => tr("asleep"),
                    Some(g) => format!("{:.0} °C", g.temp_c),
                    None => "--".to_string(),
                },
                &rpm(snapshot.fan_rpm.iter().flatten().copied().max()),
            ],
        )
        .into(),
    );
}

/// Named mutex that keeps a second copy of the app from fighting over the fans.
struct SingleInstance(HANDLE);

impl SingleInstance {
    fn acquire() -> Option<Self> {
        let handle = unsafe { CreateMutexW(None, true, w!("Local\\SilentPerformanceByDay")) }.ok()?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self(handle))
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn restart_as_admin() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = HSTRING::from(exe.as_os_str());
    let result = unsafe { ShellExecuteW(None, w!("runas"), PCWSTR(exe.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    result.0 as isize > 32
}

/// Asks for a program file (the "Add game…" button). `None` when cancelled.
fn pick_program() -> Option<String> {
    unsafe {
        // The UI thread already has COM; this only makes sure.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let filters = [COMDLG_FILTERSPEC { pszName: w!("Programs"), pszSpec: w!("*.exe") }];
        dialog.SetFileTypes(&filters).ok()?;
        dialog.SetTitle(w!("Add a game")).ok()?;
        let owner = FindWindowW(PCWSTR::null(), w!("Silent Performance")).ok();
        dialog.Show(owner).ok()?;
        let path = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let text = path.to_string().ok();
        CoTaskMemFree(Some(path.0 as *const _));
        text
    }
}

/// Hidden window through which a second copy of the app asks this one to show its window.
const SIGNAL_CLASS: PCWSTR = w!("SilentPerformanceSignal");

thread_local! {
    /// Shows the main window (run when a second copy of the app asks for it).
    static SHOW_HANDLER: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

fn show_request_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("SilentPerformanceShowWindow")) })
}

/// Asks the running copy to quit the normal way (fans back to automatic, settings saved), for
/// example before it is updated.
fn quit_request_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("SilentPerformanceQuit")) })
}

unsafe extern "system" fn signal_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == quit_request_message() {
        log::write("Quit requested");
        let _ = slint::quit_event_loop();
        return LRESULT(0);
    }
    if message == show_request_message() {
        let handler = SHOW_HANDLER.with(|handler| handler.borrow().clone());
        if let Some(handler) = handler {
            handler();
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Creates the message-only window a second copy of the app finds and signals.
fn create_signal_window() {
    unsafe {
        let Ok(instance) = GetModuleHandleW(None) else { return };
        let class = WNDCLASSW { lpfnWndProc: Some(signal_proc), hInstance: instance.into(), lpszClassName: SIGNAL_CLASS, ..Default::default() };
        RegisterClassW(&class);
        let created = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            SIGNAL_CLASS,
            w!("Silent Performance signal"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        );
        match created {
            // Both copies run as administrator, but let the message through either way.
            Ok(hwnd) => {
                let _ = ChangeWindowMessageFilterEx(hwnd, show_request_message(), MSGFLT_ALLOW, None);
                let _ = ChangeWindowMessageFilterEx(hwnd, quit_request_message(), MSGFLT_ALLOW, None);
            }
            Err(e) => log::write(format!("Could not create the window for a second start: {e}")),
        }
    }
}

/// Finds the quick menu's window and brings it to the front so it can be clicked.
fn focus_menu() -> Option<HWND> {
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), w!("Silent Performance menu")).ok()?;
        let _ = SetForegroundWindow(hwnd);
        Some(hwnd)
    }
}

/// Process id of the window in front (the game while playing).
fn foreground_pid() -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
    }
    pid
}

/// The warning about other programs changing the same settings; empty when there is none.
/// Windows does not record which program changed them, so the known ones running now are named.
fn conflict_text(snapshot: &Snapshot, running: &[system_check::Tool]) -> String {
    let mut parts = Vec::new();
    if snapshot.cpu_limit_overrides >= controller::OVERRIDES_TO_WARN {
        parts.push(trf(
            "Another program keeps changing the CPU limits ({} times in the last 5 minutes); this app sets them back each time.",
            &[&snapshot.cpu_limit_overrides],
        ));
    }
    if let Some((core, memory)) = snapshot.gpu_clock_offsets.filter(|&offsets| offsets != snapshot.gpu_offsets_applied) {
        parts.push(trf(
            "Another program has changed the GPU clocks (core {} MHz, memory {} MHz), so the temperature target and the clock limit may not work as set.",
            &[&format!("{core:+}"), &format!("{memory:+}")],
        ));
    }
    if !parts.is_empty() && !running.is_empty() {
        let names: Vec<&str> = running.iter().map(|t| t.name).collect();
        parts.push(trf("Tuning software running now: {}.", &[&names.join(", ")]));
    }
    parts.join(" ")
}

/// Lets Windows take back the memory pages the app is not using right now; they return when used.
fn trim_memory() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// The values the overlay can show, from the latest reading.
fn overlay_reading(snapshot: &Snapshot, config: &Config, frames: FrameStats) -> OverlayReading {
    let gpu = snapshot.gpu.as_ref();
    let awake = gpu.filter(|g| !g.asleep);
    OverlayReading {
        profile: display_name(config.active_profile()),
        fps: frames.fps,
        latency_ms: frames.latency_ms,
        cpu_temp: snapshot.cpu.temp_c,
        cpu_load: snapshot.cpu.usage_pct,
        cpu_power: snapshot.cpu_power.map(|p| p.socket_w),
        gpu_present: gpu.is_some(),
        gpu_asleep: gpu.is_some_and(|g| g.asleep),
        gpu_temp: awake.map(|g| g.temp_c),
        gpu_load: awake.map(|g| g.usage_pct as f32),
        gpu_power: awake.map(|g| g.power_w),
        fan_rpm: snapshot.fan_rpm.iter().flatten().copied().max(),
    }
}

/// Colors offered for the overlay text and background (0xRRGGBB).
const OVERLAY_TEXT_COLORS: [u32; 6] = [0xF2F2F2, 0xB4B4B4, 0x9BE37A, 0xF5D76E, 0x7CD3F7, 0xD6C4B4];
const OVERLAY_BACKGROUND_COLORS: [u32; 5] = [0x000000, 0x262626, 0x14213D, 0x1E3A2B, 0x3B2A20];
/// The overlay's checkboxes in two columns (positions in `OverlayItem::ALL`).
const OVERLAY_ITEMS_LEFT: [OverlayItem; 6] =
    [OverlayItem::Fps, OverlayItem::Latency, OverlayItem::CpuTemp, OverlayItem::CpuLoad, OverlayItem::CpuPower, OverlayItem::Profile];
const OVERLAY_ITEMS_RIGHT: [OverlayItem; 4] = [OverlayItem::Fans, OverlayItem::GpuTemp, OverlayItem::GpuLoad, OverlayItem::GpuPower];

fn slint_color(rgb: u32) -> slint::Color {
    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// Shows the overlay settings on the Overlay tab.
fn show_overlay_settings(window: &AppWindow, config: &Config) {
    let s = &config.overlay_settings;
    window.set_overlay_on(config.overlay);
    window.set_overlay_corner(s.corner.index());
    window.set_overlay_stacked(s.stacked);
    window.set_overlay_grouped(s.grouped);
    window.set_overlay_size(s.text_size as f32);
    window.set_overlay_bold(s.bold);
    window.set_overlay_edge(s.edge_distance as f32);
    let colors = |list: &[u32]| ModelRc::new(VecModel::from(list.iter().map(|c| slint_color(*c)).collect::<Vec<_>>()));
    let index_of = |list: &[u32], color: u32| list.iter().position(|c| *c == color).map_or(-1, |i| i as i32);
    window.set_text_colors(colors(&OVERLAY_TEXT_COLORS));
    window.set_text_color_index(index_of(&OVERLAY_TEXT_COLORS, s.text_color));
    window.set_background_colors(colors(&OVERLAY_BACKGROUND_COLORS));
    window.set_background_color_index(index_of(&OVERLAY_BACKGROUND_COLORS, s.background_color));
    window.set_background_opacity(s.background_opacity as f32);
    let toggles = |items: &[OverlayItem]| {
        let list: Vec<OverlayToggle> = items
            .iter()
            .map(|item| OverlayToggle {
                index: OverlayItem::ALL.iter().position(|i| i == item).unwrap_or(0) as i32,
                label: tr(item.label()).into(),
                shown: s.shows(*item),
            })
            .collect();
        ModelRc::new(VecModel::from(list))
    };
    window.set_overlay_items_left(toggles(&OVERLAY_ITEMS_LEFT));
    window.set_overlay_items_right(toggles(&OVERLAY_ITEMS_RIGHT));
}

/// Green when cool, amber when warm, red when hot.
fn temp_color(temp: f32, warm: f32, hot: f32) -> slint::Color {
    if temp >= hot {
        slint_color(0xF87171)
    } else if temp >= warm {
        slint_color(0xFBBF24)
    } else {
        slint_color(0x4ADE80)
    }
}

/// Fills the quick menu with the latest readings and graphs.
fn update_menu(menu: &QuickMenu, snapshot: &Snapshot, history: &History, frames: FrameStats, game: Option<&str>) {
    let fps = frames.fps;
    let cpu = snapshot.cpu;
    let watts = |w: Option<f32>| w.map(|w| format!(" · {w:.0} W")).unwrap_or_default();
    menu.set_cpu_value(cpu.temp_c.map_or_else(|| "--".to_string(), |t| format!("{t:.0}°")).into());
    menu.set_cpu_color(cpu.temp_c.map_or(slint_color(0xBBBBBB), |t| temp_color(t, 80.0, 92.0)));
    menu.set_cpu_detail(
        trf("{} load{}", &[&cpu.usage_pct.map_or_else(|| "--".to_string(), |u| trf("{}%", &[&format!("{u:.0}")])), &watts(snapshot.cpu_power.map(|p| p.socket_w))])
            .into(),
    );
    menu.set_cpu_load(cpu.usage_pct.map_or(-1.0, |u| u / 100.0));
    match &snapshot.gpu {
        Some(gpu) if gpu.asleep => {
            menu.set_gpu_value(tr("Asleep").into());
            menu.set_gpu_color(slint_color(0xBBBBBB));
            menu.set_gpu_detail(tr("Powered down").into());
            menu.set_gpu_load(-1.0);
        }
        Some(gpu) => {
            menu.set_gpu_value(format!("{:.0}°", gpu.temp_c).into());
            menu.set_gpu_color(temp_color(gpu.temp_c, 75.0, 84.0));
            menu.set_gpu_detail(trf("{}% load · {} W", &[&gpu.usage_pct, &format!("{:.0}", gpu.power_w)]).into());
            menu.set_gpu_load(gpu.usage_pct as f32 / 100.0);
        }
        None => {
            menu.set_gpu_value("--".into());
            menu.set_gpu_color(slint_color(0xBBBBBB));
            menu.set_gpu_detail(tr("Not available").into());
            menu.set_gpu_load(-1.0);
        }
    }
    menu.set_fps_value(fps.map_or_else(|| "--".to_string(), |f| format!("{f:.0}")).into());
    menu.set_fps_detail(
        match (fps, frames.latency_ms) {
            (Some(_), Some(ms)) => trf("frames per second · {} ms latency", &[&format!("{ms:.0}")]),
            (Some(_), None) => tr("frames per second"),
            (None, _) => tr("no frames counted"),
        }
        .into(),
    );
    let rpm = |v: Option<u32>| v.map_or_else(|| "--".to_string(), |r| r.to_string());
    menu.set_fan_value(rpm(snapshot.fan_rpm.iter().flatten().copied().max()).into());
    menu.set_fan_detail(trf("rpm · CPU {} · GPU {}", &[&rpm(snapshot.fan_rpm[0]), &rpm(snapshot.fan_rpm[1])]).into());
    menu.set_subtitle(
        match game {
            Some(name) => trf("Playing {} · choices are remembered for it", &[&name]),
            None => tr("No game running"),
        }
        .into(),
    );

    let (w, h) = (menu.get_graph_width(), menu.get_graph_height());
    let last = |q: &VecDeque<Option<f32>>| q.back().copied().flatten();
    let last_temp = |q: &VecDeque<f32>| q.back().map_or_else(|| "--".to_string(), |t| format!("{t:.0}°"));
    menu.set_temp_legend_cpu(format!("CPU {}", last_temp(&history.cpu)).into());
    menu.set_temp_legend_gpu(format!("GPU {}", last_temp(&history.gpu)).into());
    menu.set_temp_path_cpu(History::path(&history.cpu, w, h).into());
    menu.set_temp_path_gpu(History::path(&history.gpu, w, h).into());

    let fps_top = History::scale_top(&[&history.fps], 60.0, 30.0);
    menu.set_fps_title(format!("FPS (0–{fps_top:.0})").into());
    menu.set_fps_legend(last(&history.fps).map_or_else(String::new, |f| format!("{f:.0}")).into());
    menu.set_fps_path(History::gap_path(&history.fps, w, h, 0.0, fps_top).into());

    let power_top = History::scale_top(&[&history.cpu_w, &history.gpu_w], 60.0, 20.0);
    let watts_legend = |name: &str, q: &VecDeque<Option<f32>>| last(q).map_or_else(String::new, |v| format!("{name} {v:.0}"));
    menu.set_power_title(trf("Watts (0–{})", &[&format!("{power_top:.0}")]).into());
    menu.set_power_legend_cpu(watts_legend("CPU", &history.cpu_w).into());
    menu.set_power_legend_gpu(watts_legend("GPU", &history.gpu_w).into());
    menu.set_power_path_cpu(History::gap_path(&history.cpu_w, w, h, 0.0, power_top).into());
    menu.set_power_path_gpu(History::gap_path(&history.gpu_w, w, h, 0.0, power_top).into());

    let rpm_legend = |name: &str, q: &VecDeque<Option<f32>>| last(q).map_or_else(String::new, |v| format!("{name} {v:.0}"));
    menu.set_fan_legend_cpu(rpm_legend("CPU", &history.fan_cpu).into());
    menu.set_fan_legend_gpu(rpm_legend("GPU", &history.fan_gpu).into());
    menu.set_fan_path_cpu(History::gap_path(&history.fan_cpu, w, h, 0.0, 6000.0).into());
    menu.set_fan_path_gpu(History::gap_path(&history.fan_gpu, w, h, 0.0, 6000.0).into());
}

/// The game being played and the profile to go back to when it closes.
struct GameSession {
    path: String,
    name: String,
    previous: String,
}

/// Library games plus the ones added by hand.
fn build_index(library: &[Game], config: &Config) -> GameIndex {
    let manual = config
        .games
        .iter()
        .filter(|g| g.manual)
        .map(|g| Game { path: g.path.clone(), name: g.name.clone(), manual: true });
    GameIndex::new(library.iter().cloned().chain(manual))
}

/// Profile choices for a game: Game mode's last profile first, then every profile.
fn game_profile_choices(config: &Config) -> Vec<SharedString> {
    std::iter::once(SharedString::from(tr("Game mode (last used)")))
        .chain(config.profiles.iter().map(|p| display_name(p).into()))
        .collect()
}

/// Rows of the Games tab: games first, programs marked as not a game at the end.
fn games_model(config: &Config, index: &GameIndex, playing: Option<&str>) -> Vec<GameItem> {
    let mut items: Vec<GameItem> = index
        .games()
        .map(|g| {
            let profile_index = config
                .game_setting(&g.path)
                .and_then(|s| s.profile.as_deref())
                .and_then(|id| config.profiles.iter().position(|p| p.id == id))
                .map_or(0, |i| i as i32 + 1);
            GameItem {
                path: g.path.clone().into(),
                name: g.name.clone().into(),
                profile_index,
                not_a_game: config.is_not_a_game(&g.path),
                manual: g.manual,
                running: playing == Some(games::normalize(&g.path).as_str()),
            }
        })
        .collect();
    items.sort_by_key(|g| (g.not_a_game, g.name.to_lowercase()));
    items
}

fn main() -> Result<(), slint::PlatformError> {
    // There is no console, so a crash would otherwise leave no trace.
    std::panic::set_hook(Box::new(|info| log::write(format!("Crashed: {info}"))));
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(watchdog::ARG) {
        if let Some(pid) = args.get(2).and_then(|p| p.parse().ok()) {
            watchdog::run(pid);
        }
        return Ok(());
    }
    // Asks the running copy to quit the normal way and waits until it (and its watchdog) ended,
    // so the fans are back on automatic and the program file can be replaced right after.
    let quit_running_copy = || {
        unsafe {
            if let Ok(signal) = FindWindowExW(Some(HWND_MESSAGE), None, SIGNAL_CLASS, PCWSTR::null()) {
                let _ = PostMessageW(Some(signal), quit_request_message(), WPARAM(0), LPARAM(0));
            }
        }
        autostart::wait_for_other_copies(Duration::from_secs(20))
    };
    match args.get(1).map(String::as_str) {
        // Started by the quit task, and by the installer before an update.
        Some(autostart::QUIT_ARG) => {
            quit_running_copy();
            return Ok(());
        }
        // Run by the installer: the no-UAC launch task, the Start menu shortcut and the startup task.
        Some(autostart::REGISTER_ARG) => {
            if let Err(e) = autostart::install_launcher() {
                log::write(format!("Could not install the launcher: {e}"));
            }
            if let Err(e) = autostart::set_start_with_windows(Config::load().start_with_windows) {
                log::write(format!("Could not update start with Windows: {e}"));
            }
            return Ok(());
        }
        // Run by the uninstaller: quit, then remove the tasks and the shortcut. Settings and the
        // log stay unless the uninstaller is told to delete them.
        Some(autostart::UNINSTALL_ARG) => {
            if !quit_running_copy() {
                log::write("Uninstall: the app did not quit within 20 s");
            }
            if let Err(e) = cpu_clock::restore() {
                log::write(format!("Uninstall: could not put back the CPU turbo and clock settings: {e}"));
            }
            match autostart::uninstall() {
                Ok(()) => log::write("Uninstalled: tasks and Start menu shortcut removed"),
                Err(e) => log::write(format!("Uninstall: {e}")),
            }
            return Ok(());
        }
        _ => {}
    }

    // The software renderer keeps memory low; this UI does not need a GPU renderer.
    slint::BackendSelector::new().renderer_name("software".into()).select()?;

    let Some(instance) = SingleInstance::acquire() else {
        // Already running: ask it to show its window instead of starting a second copy. Showing
        // that window from here would leave it blank, since its own copy would not know it is open.
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            match FindWindowExW(Some(HWND_MESSAGE), None, SIGNAL_CLASS, PCWSTR::null()) {
                Ok(signal) => {
                    let _ = PostMessageW(Some(signal), show_request_message(), WPARAM(0), LPARAM(0));
                }
                Err(_) => {
                    if let Ok(hwnd) = FindWindowW(PCWSTR::null(), w!("Silent Performance")) {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
            }
        }
        return Ok(());
    };
    let start_hidden = args.iter().any(|a| a == autostart::TRAY_ARG);
    let instance = Rc::new(RefCell::new(Some(instance)));

    let is_admin = unsafe { IsUserAnAdmin().as_bool() };
    let config = Rc::new(RefCell::new(Config::load()));
    log::write(format!("Started (administrator: {is_admin})"));
    // Fans, BIOS, CPU and GPU settings are changed only on the boards they were verified on.
    let supported = device::control_supported();

    // Start with the profile last chosen for the current power source.
    let on_battery = Rc::new(Cell::new(power::power_source().map(|p| p.on_battery)));
    if let Some(battery) = on_battery.get() {
        let id = config.borrow().profile_for_power(battery);
        config.borrow_mut().select(&id, battery);
    }

    // The watchdog restores automatic fans even if this process crashes or is killed.
    let start_watchdog = move || -> Option<std::process::Child> {
        if !is_admin || !supported {
            return None;
        }
        watchdog::spawn().map_err(|e| log::write(format!("Could not start the watchdog: {e}"))).ok()
    };
    let watchdog_child = Rc::new(RefCell::new(start_watchdog()));

    // Keep the no-UAC launch task, the Start menu shortcut and the startup task up to date.
    if is_admin {
        let start_with_windows = config.borrow().start_with_windows;
        std::thread::spawn(move || {
            if let Err(e) = autostart::install_launcher() {
                log::write(format!("Could not install the launcher: {e}"));
            }
            if let Err(e) = autostart::set_start_with_windows(start_with_windows) {
                log::write(format!("Could not update start with Windows: {e}"));
            }
        });
    }

    let shared = Arc::new(Mutex::new(Snapshot::default()));
    let (commands, worker) = controller::spawn(config.borrow().clone(), is_admin, shared.clone());

    let window = AppWindow::new()?;
    let menu = QuickMenu::new()?;
    // Slint creates the tray icon the first time it runs its pending updates (creating a window
    // does that) and never tries again, so the tray's image is built into app.slint.
    let tray = AppTray::new()?;
    // Interface language: Slint's bundled translations for app.slint, i18n for texts built here.
    let _ = slint::select_bundled_translation(i18n::set(config.borrow().language));
    window.set_language_index(config.borrow().language.index());
    window.set_mpo_off(system_check::mpo_disabled());
    window.set_background_relief(config.borrow().background_relief);
    // On a computer that is not supported, administrator rights would change nothing.
    window.set_needs_admin(!is_admin && supported);
    window.set_control_supported(supported);
    let device_name = device::this().display_name();
    window.set_device_name(if device_name.is_empty() { tr("unknown model") } else { device_name }.into());
    menu.set_control_supported(supported);
    tray.set_control_supported(supported);
    window.set_fan_control(config.borrow().fan_control);
    window.set_start_with_windows(config.borrow().start_with_windows);
    if let Some(range) = cpu_clock::clock_range() {
        window.set_cpu_base_mhz(range.base_mhz as f32);
        window.set_cpu_max_mhz(range.max_mhz as f32);
        window.set_cpu_lowest_mhz(range.lowest_setting_mhz() as f32);
        window.set_cpu_top_mhz(range.top_setting_mhz() as f32);
    }
    show_profile(&window, &tray, &menu, &config.borrow());
    show_overlay_settings(&window, &config.borrow());

    // Settings changed: save soon (the 1 s timer) and hand the new settings to the controller.
    let dirty = Rc::new(Cell::new(false));
    let send_config: Rc<dyn Fn()> = {
        let commands: Sender<Command> = commands.clone();
        let config = config.clone();
        let dirty = dirty.clone();
        Rc::new(move || {
            dirty.set(true);
            let _ = commands.send(Command::Apply(config.borrow().clone()));
        })
    };

    let refresh: Rc<dyn Fn()> = {
        let config = config.clone();
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let menu_weak = menu.as_weak();
        Rc::new(move || {
            if let (Some(window), Some(tray), Some(menu)) = (window_weak.upgrade(), tray_weak.upgrade(), menu_weak.upgrade()) {
                show_profile(&window, &tray, &menu, &config.borrow());
            }
        })
    };

    // Games: found in the library folders at start (and on Refresh), plus the ones added by hand.
    let library = Rc::new(RefCell::new(games::scan_libraries()));
    log::write(format!("Found {} programs in game library folders", library.borrow().len()));
    let game_index = Rc::new(RefCell::new(build_index(&library.borrow(), &config.borrow())));
    let session: Rc<RefCell<Option<GameSession>>> = Rc::new(RefCell::new(None));
    let tracker = Rc::new(RefCell::new(GameTracker::default()));

    let refresh_games: Rc<dyn Fn()> = {
        let config = config.clone();
        let game_index = game_index.clone();
        let session = session.clone();
        let window_weak = window.as_weak();
        Rc::new(move || {
            let Some(window) = window_weak.upgrade() else { return };
            let config = config.borrow();
            let session = session.borrow();
            let playing = session.as_ref().map(|s| games::normalize(&s.path));
            window.set_game_profile_choices(ModelRc::new(VecModel::from(game_profile_choices(&config))));
            window.set_games(ModelRc::new(VecModel::from(games_model(&config, &game_index.borrow(), playing.as_deref()))));
            window.set_game_status(
                match session.as_ref() {
                    Some(s) => trf("Playing {} · {}", &[&s.name, &display_name(config.active_profile())]),
                    None => tr("No game running"),
                }
                .into(),
            );
        })
    };
    refresh_games();

    // Switch to a profile the user chose. Normally it is remembered for the current power source
    // and its mode; while a game runs it is remembered for that game instead.
    let select: Rc<dyn Fn(String)> = {
        let config = config.clone();
        let on_battery = on_battery.clone();
        let session = session.clone();
        let refresh = refresh.clone();
        let refresh_games = refresh_games.clone();
        let send_config = send_config.clone();
        Rc::new(move |id: String| {
            // Profiles change nothing on a computer that is not supported, so they are not offered.
            if !supported {
                return;
            }
            match session.borrow().as_ref() {
                Some(game) => {
                    let mut config = config.borrow_mut();
                    config.activate(&id, true);
                    config.set_game_profile(&game.path, &game.name, Some(id.clone()));
                    log::write(format!("{} will use {id} from now on", game.name));
                }
                None => config.borrow_mut().select(&id, on_battery.get().unwrap_or(false)),
            }
            refresh();
            refresh_games();
            send_config();
        })
    };

    // A game started: switch to its profile. It closed: go back to the profile from before.
    let game_event: Rc<dyn Fn(GameEvent)> = {
        let config = config.clone();
        let on_battery = on_battery.clone();
        let game_index = game_index.clone();
        let session = session.clone();
        let refresh = refresh.clone();
        let refresh_games = refresh_games.clone();
        let send_config = send_config.clone();
        Rc::new(move |event| {
            match event {
                GameEvent::Started(key) => {
                    let game = game_index.borrow().games().find(|g| games::normalize(&g.path) == key).cloned();
                    let Some(game) = game else { return };
                    let previous = config.borrow().active.clone();
                    let Some(target) = config.borrow().profile_for_game(&game.path) else { return };
                    // Profiles change nothing on a computer that is not supported.
                    if supported {
                        config.borrow_mut().activate(&target, false);
                        log::write(format!("Game started: {}, switching to {target}", game.name));
                    }
                    *session.borrow_mut() = Some(GameSession { path: game.path, name: game.name, previous });
                }
                GameEvent::Ended(_) => {
                    let Some(game) = session.borrow_mut().take() else { return };
                    let battery = on_battery.get().unwrap_or(false);
                    let back = {
                        let config = config.borrow();
                        if config.profile(&game.previous).is_some() { game.previous } else { config.profile_for_power(battery) }
                    };
                    config.borrow_mut().select(&back, battery);
                    log::write(format!("Game closed: {}, back to {back}", game.name));
                }
            }
            refresh();
            refresh_games();
            send_config();
        })
    };

    let game_name = {
        let game_index = game_index.clone();
        move |path: &str| -> String {
            let key = games::normalize(path);
            game_index
                .borrow()
                .games()
                .find(|g| games::normalize(&g.path) == key)
                .map_or_else(|| path.to_string(), |g| g.name.clone())
        }
    };

    window.on_game_profile_chosen({
        let config = config.clone();
        let session = session.clone();
        let refresh = refresh.clone();
        let refresh_games = refresh_games.clone();
        let send_config = send_config.clone();
        let game_name = game_name.clone();
        move |path, index| {
            let path = path.to_string();
            let profile = usize::try_from(index - 1).ok().and_then(|i| config.borrow().profiles.get(i).map(|p| p.id.clone()));
            config.borrow_mut().set_game_profile(&path, &game_name(&path), profile);
            // The game is running: switch to its new profile right away.
            let running = session.borrow().as_ref().is_some_and(|s| games::normalize(&s.path) == games::normalize(&path));
            if running {
                let target = config.borrow().profile_for_game(&path);
                if let Some(target) = target {
                    config.borrow_mut().activate(&target, false);
                    refresh();
                }
            }
            refresh_games();
            send_config();
        }
    });

    window.on_game_not_a_game({
        let config = config.clone();
        let tracker = tracker.clone();
        let game_event = game_event.clone();
        let refresh_games = refresh_games.clone();
        let dirty = dirty.clone();
        let game_name = game_name.clone();
        move |path, not_a_game| {
            let path = path.to_string();
            config.borrow_mut().set_not_a_game(&path, &game_name(&path), not_a_game);
            log::write(format!("{} marked as {}", game_name(&path), if not_a_game { "not a game" } else { "a game" }));
            dirty.set(true);
            // It is running as the current game: go back to the profile from before now.
            let following = tracker.borrow().active() == Some(games::normalize(&path).as_str());
            if not_a_game && following {
                let event = tracker.borrow_mut().end_now();
                if let Some(event) = event {
                    game_event(event);
                }
            }
            refresh_games();
        }
    });

    window.on_add_game({
        let config = config.clone();
        let library = library.clone();
        let game_index = game_index.clone();
        let refresh_games = refresh_games.clone();
        let dirty = dirty.clone();
        move || {
            let Some(program) = pick_program() else { return };
            let name = std::path::Path::new(&program)
                .file_stem()
                .map_or_else(|| program.clone(), |s| s.to_string_lossy().into_owned());
            config.borrow_mut().add_manual_game(&program, &name);
            *game_index.borrow_mut() = build_index(&library.borrow(), &config.borrow());
            log::write(format!("Game added by hand: {program}"));
            dirty.set(true);
            refresh_games();
        }
    });

    window.on_remove_game({
        let config = config.clone();
        let library = library.clone();
        let game_index = game_index.clone();
        let tracker = tracker.clone();
        let game_event = game_event.clone();
        let refresh_games = refresh_games.clone();
        let dirty = dirty.clone();
        move |path| {
            let path = path.to_string();
            config.borrow_mut().remove_manual_game(&path);
            *game_index.borrow_mut() = build_index(&library.borrow(), &config.borrow());
            dirty.set(true);
            let following = tracker.borrow().active() == Some(games::normalize(&path).as_str());
            if following {
                let event = tracker.borrow_mut().end_now();
                if let Some(event) = event {
                    game_event(event);
                }
            }
            refresh_games();
        }
    });

    window.on_refresh_games({
        let config = config.clone();
        let library = library.clone();
        let game_index = game_index.clone();
        let refresh_games = refresh_games.clone();
        move || {
            *library.borrow_mut() = games::scan_libraries();
            *game_index.borrow_mut() = build_index(&library.borrow(), &config.borrow());
            refresh_games();
        }
    });

    let select_mode: Rc<dyn Fn(i32)> = {
        let config = config.clone();
        let select = select.clone();
        Rc::new(move |index: i32| {
            let id = config.borrow().profile_for_mode(Mode::from_index(index));
            if let Some(id) = id {
                select(id);
            }
        })
    };

    window.on_mode_selected({
        let select_mode = select_mode.clone();
        move |index| select_mode(index)
    });
    tray.on_select_mode({
        let select_mode = select_mode.clone();
        move |index| select_mode(index)
    });
    window.on_profile_chosen({
        let select = select.clone();
        move |id| select(id.to_string())
    });

    window.on_save_as_new({
        let config = config.clone();
        let select = select.clone();
        move |name| {
            let active = config.borrow().active.clone();
            let new_id = config.borrow_mut().add_custom(&active, name.trim());
            if let Some(id) = new_id {
                log::write(format!("Profile \"{}\" created from {active}", name.trim()));
                select(id);
            }
        }
    });

    window.on_delete_profile({
        let config = config.clone();
        let select = select.clone();
        move || {
            let active = config.borrow().active.clone();
            let next = config.borrow_mut().delete_custom(&active);
            if let Some(next) = next {
                log::write(format!("Profile {active} deleted"));
                select(next);
            }
        }
    });

    window.on_reset_profile({
        let config = config.clone();
        let refresh = refresh.clone();
        let send_config = send_config.clone();
        move || {
            let active = config.borrow().active.clone();
            config.borrow_mut().reset_builtin(&active);
            refresh();
            send_config();
        }
    });

    window.on_profile_edited({
        let config = config.clone();
        let window_weak = window.as_weak();
        let send_config = send_config.clone();
        move |min_rpm, max_rpm, start_c, full_c, boost_rpm| {
            let edited = FanProfile {
                min_rpm: min_rpm.round() as u32,
                max_rpm: max_rpm.round() as u32,
                start_c: start_c.round() as u32,
                full_c: full_c.round() as u32,
                boost_rpm: boost_rpm.round() as u32,
            };
            let active = config.borrow().active.clone();
            config.borrow_mut().update_fan(&active, edited);
            let sanitized = config.borrow().active_profile().fan;
            if let Some(window) = window_weak.upgrade() {
                // Pull the sliders back inside the hard limits (e.g. ceiling below minimum).
                if sanitized.min_rpm != edited.min_rpm || sanitized.max_rpm != edited.max_rpm
                    || sanitized.start_c != edited.start_c || sanitized.full_c != edited.full_c
                    || sanitized.boost_rpm != edited.boost_rpm
                {
                    apply_fan_to_ui(&window, sanitized);
                }
            }
            send_config();
        }
    });

    window.on_performance_edited({
        let config = config.clone();
        let window_weak = window.as_weak();
        let send_config = send_config.clone();
        move |mode, cpu_w, cpu_c, cpu_turbo, cpu_max, gpu_boost, gpu_target, gpu_clock, core_offset, memory_offset| {
            // The slider's top (or no known range) means no limit, stored as 0.
            let cpu_max_mhz = (cpu_max / 100.0).round() as u32 * 100;
            let cpu_max_mhz = match cpu_clock::clock_range() {
                Some(r) if cpu_max_mhz < r.top_setting_mhz() => cpu_max_mhz,
                _ => 0,
            };
            let edited = PerformanceProfile {
                bios_mode: BiosMode::from_index(mode),
                cpu_power_w: cpu_w.round() as u32,
                cpu_temp_c: cpu_c.round() as u32,
                cpu_turbo,
                cpu_max_mhz,
                gpu_boost,
                gpu_target_c: gpu_target.round() as u32,
                gpu_clock_limit_mhz: gpu_clock.round() as u32,
                gpu_core_offset_mhz: core_offset.round() as i32,
                gpu_memory_offset_mhz: memory_offset.round() as i32,
            };
            let active = config.borrow().active.clone();
            config.borrow_mut().update_performance(&active, edited);
            let sanitized = config.borrow().active_profile().performance;
            if let Some(window) = window_weak.upgrade() {
                window.set_perf_gpu_core_offset_saved(sanitized.gpu_core_offset_mhz as f32);
                window.set_perf_gpu_memory_offset_saved(sanitized.gpu_memory_offset_mhz as f32);
                // Keep the GPU clock slider where the user left it unless it was outside the limits.
                if sanitized.gpu_clock_limit_mhz.abs_diff(edited.gpu_clock_limit_mhz) > 25
                    || sanitized.cpu_power_w != edited.cpu_power_w
                    || sanitized.cpu_temp_c != edited.cpu_temp_c
                    || sanitized.gpu_target_c != edited.gpu_target_c
                {
                    apply_performance_to_ui(&window, sanitized);
                }
            }
            send_config();
        }
    });

    window.on_start_with_windows_toggled({
        let config = config.clone();
        let dirty = dirty.clone();
        move |enabled| {
            config.borrow_mut().start_with_windows = enabled;
            dirty.set(true);
            std::thread::spawn(move || {
                if let Err(e) = autostart::set_start_with_windows(enabled) {
                    log::write(format!("Could not update start with Windows: {e}"));
                }
            });
        }
    });

    window.on_fan_control_toggled({
        let config = config.clone();
        let send_config = send_config.clone();
        move |enabled| {
            config.borrow_mut().fan_control = enabled;
            send_config();
        }
    });

    window.on_restart_as_admin({
        let instance = instance.clone();
        move || {
            // Release the single-instance lock first so the elevated copy can start.
            let released = instance.borrow_mut().take();
            drop(released);
            if restart_as_admin() {
                let _ = slint::quit_event_loop();
            } else {
                *instance.borrow_mut() = SingleInstance::acquire();
            }
        }
    });

    tray.on_show_window({
        let window_weak = window.as_weak();
        move || {
            if let Some(window) = window_weak.upgrade() {
                let _ = window.show();
                tray_icon::minimize_to_tray(w!("Silent Performance"));
            }
        }
    });
    tray.on_quit(|| {
        let _ = slint::quit_event_loop();
    });

    // Starting the app again (Start menu or the exe) shows this window.
    SHOW_HANDLER.with(|handler| {
        let window_weak = window.as_weak();
        *handler.borrow_mut() = Some(Rc::new(move || {
            if let Some(window) = window_weak.upgrade() {
                let _ = window.show();
                tray_icon::minimize_to_tray(w!("Silent Performance"));
                unsafe {
                    if let Ok(hwnd) = FindWindowW(PCWSTR::null(), w!("Silent Performance")) {
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
            }
        }));
    });
    create_signal_window();

    // Minimizing the window hides it to the tray (it leaves the taskbar).
    tray_icon::on_minimize({
        let window_weak = window.as_weak();
        move || {
            if let Some(window) = window_weak.upgrade() {
                let _ = window.hide();
            }
        }
    });

    // Closing the window hides it to the tray like minimizing does; the app keeps running, and
    // Quit in the tray menu ends it.
    window.window().on_close_requested(|| CloseRequestResponse::HideWindow);

    // In-game overlay (Ctrl+Shift+O by default): click-through, redrawn once a second while shown.
    let overlay: Option<Rc<Overlay>> =
        Overlay::create().map_err(|e| log::write(format!("Could not create the overlay: {e}"))).ok().map(Rc::new);
    // The latest frame rate, so the overlay can be redrawn right after a setting changes.
    let last_fps: Rc<Cell<FrameStats>> = Rc::new(Cell::new(FrameStats::default()));
    let redraw_overlay: Rc<dyn Fn()> = {
        let overlay = overlay.clone();
        let config = config.clone();
        let shared = shared.clone();
        let last_fps = last_fps.clone();
        Rc::new(move || {
            // Nothing to draw while it is off.
            if let Some(overlay) = overlay.as_ref().filter(|o| o.is_visible()) {
                let snapshot = shared.lock().map(|s| s.clone()).unwrap_or_default();
                let config = config.borrow();
                let reading = overlay_reading(&snapshot, &config, last_fps.get());
                overlay.update(overlay::arrange(&reading, &config.overlay_settings), &config.overlay_settings);
            }
        })
    };

    let set_overlay: Rc<dyn Fn(bool)> = {
        let config = config.clone();
        let overlay = overlay.clone();
        let redraw_overlay = redraw_overlay.clone();
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let dirty = dirty.clone();
        Rc::new(move |on| {
            config.borrow_mut().overlay = on;
            dirty.set(true);
            if let Some(overlay) = &overlay {
                overlay.set_visible(on);
                redraw_overlay();
            }
            if let Some(tray) = tray_weak.upgrade() {
                tray.set_overlay_on(on);
            }
            if let Some(window) = window_weak.upgrade() {
                window.set_overlay_on(on);
            }
        })
    };
    tray.set_overlay_on(config.borrow().overlay);
    if let (true, Some(overlay)) = (config.borrow().overlay, &overlay) {
        overlay.set_visible(true);
        redraw_overlay();
    }
    tray.on_toggle_overlay({
        let config = config.clone();
        let set_overlay = set_overlay.clone();
        move || {
            let on = !config.borrow().overlay;
            set_overlay(on);
        }
    });
    window.on_overlay_toggled({
        let set_overlay = set_overlay.clone();
        move |on| set_overlay(on)
    });

    // Overlay tab: every change is saved and shown on the overlay right away. `resync` puts the
    // settings back on the tab (not while a slider is being dragged).
    let change_overlay: Rc<dyn Fn(&dyn Fn(&mut OverlaySettings), bool)> = {
        let config = config.clone();
        let window_weak = window.as_weak();
        let redraw_overlay = redraw_overlay.clone();
        let dirty = dirty.clone();
        Rc::new(move |change, resync| {
            {
                let mut config = config.borrow_mut();
                change(&mut config.overlay_settings);
                config.overlay_settings = config.overlay_settings.clone().sanitized();
            }
            dirty.set(true);
            if let (true, Some(window)) = (resync, window_weak.upgrade()) {
                show_overlay_settings(&window, &config.borrow());
            }
            redraw_overlay();
        })
    };
    window.on_overlay_corner_chosen({
        let change = change_overlay.clone();
        move |index| change(&|s| s.corner = OverlayCorner::from_index(index), true)
    });
    window.on_overlay_layout_chosen({
        let change = change_overlay.clone();
        move |stacked, grouped| {
            change(
                &|s| {
                    s.stacked = stacked;
                    s.grouped = grouped;
                },
                true,
            )
        }
    });
    window.on_overlay_size_changed({
        let change = change_overlay.clone();
        move |size| change(&|s| s.text_size = size.round() as u32, false)
    });
    window.on_overlay_bold_toggled({
        let change = change_overlay.clone();
        move |bold| change(&|s| s.bold = bold, true)
    });
    window.on_overlay_edge_changed({
        let change = change_overlay.clone();
        move |edge| change(&|s| s.edge_distance = edge.round() as u32, false)
    });
    window.on_overlay_text_color_chosen({
        let change = change_overlay.clone();
        move |index| {
            if let Some(color) = usize::try_from(index).ok().and_then(|i| OVERLAY_TEXT_COLORS.get(i)) {
                change(&|s| s.text_color = *color, true);
            }
        }
    });
    window.on_overlay_background_color_chosen({
        let change = change_overlay.clone();
        move |index| {
            if let Some(color) = usize::try_from(index).ok().and_then(|i| OVERLAY_BACKGROUND_COLORS.get(i)) {
                change(&|s| s.background_color = *color, true);
            }
        }
    });
    window.on_overlay_opacity_changed({
        let change = change_overlay.clone();
        move |opacity| change(&|s| s.background_opacity = opacity.round() as u32, false)
    });
    window.on_overlay_item_toggled({
        let change = change_overlay.clone();
        move |index, shown| {
            if let Some(item) = usize::try_from(index).ok().and_then(|i| OverlayItem::ALL.get(i)) {
                change(&|s| s.set_shown(*item, shown), true);
            }
        }
    });

    // Quick menu (Ctrl+Shift+M by default): opens over the game at the overlay's corner and takes the focus so
    // it can be clicked. Esc, the same keys or clicking back into the game close it; the first two
    // give the focus back to the game.
    let history = Rc::new(RefCell::new(History::default()));
    let menu_open = Rc::new(Cell::new(false));
    let menu_hwnd: Rc<Cell<Option<HWND>>> = Rc::new(Cell::new(None));
    let menu_had_focus = Rc::new(Cell::new(false));
    let menu_previous_focus: Rc<Cell<Option<HWND>>> = Rc::new(Cell::new(None));
    show_shortcuts(&window, &tray, &menu, &config.borrow());
    let close_menu: Rc<dyn Fn(bool)> = {
        let menu_weak = menu.as_weak();
        let menu_open = menu_open.clone();
        let menu_hwnd = menu_hwnd.clone();
        let previous = menu_previous_focus.clone();
        Rc::new(move |give_focus_back| {
            if !menu_open.replace(false) {
                return;
            }
            if let Some(menu) = menu_weak.upgrade() {
                let _ = menu.hide();
            }
            menu_hwnd.set(None);
            if let (true, Some(previous)) = (give_focus_back, previous.take()) {
                unsafe {
                    let _ = SetForegroundWindow(previous);
                }
            }
        })
    };
    let open_menu: Rc<dyn Fn()> = {
        let menu_weak = menu.as_weak();
        let config = config.clone();
        let overlay = overlay.clone();
        let shared = shared.clone();
        let history = history.clone();
        let last_fps = last_fps.clone();
        let session = session.clone();
        let menu_open = menu_open.clone();
        let menu_had_focus = menu_had_focus.clone();
        let previous = menu_previous_focus.clone();
        let menu_hwnd = menu_hwnd.clone();
        Rc::new(move || {
            let Some(menu) = menu_weak.upgrade() else { return };
            let front = unsafe { GetForegroundWindow() };
            previous.set((!front.is_invalid()).then_some(front));
            let (area, dpi) = overlay::foreground_monitor();
            let scale = dpi as f32 / 96.0;
            let size = ((MENU_WIDTH * scale).round() as i32, (menu.get_menu_height() * scale).round() as i32);
            let (corner, edge) = {
                let settings = &config.borrow().overlay_settings;
                (settings.corner, (settings.edge_distance as f32 * scale).round() as i32)
            };
            let (x, mut y) = overlay::position(corner, area, size, edge);
            // Keep the overlay in sight: open just below it (above it at the bottom of the screen).
            if let Some(bounds) = overlay.as_ref().and_then(|o| o.bounds()) {
                let gap = (6.0 * scale).round() as i32;
                y = if corner.is_top() { bounds.bottom + gap } else { bounds.top - gap - size.1 };
            }
            let snapshot = shared.lock().map(|s| s.clone()).unwrap_or_default();
            let game = session.borrow().as_ref().map(|s| s.name.clone());
            update_menu(&menu, &snapshot, &history.borrow(), last_fps.get(), game.as_deref());
            menu.window().set_position(slint::PhysicalPosition::new(x, y));
            if menu.show().is_err() {
                return;
            }
            menu_open.set(true);
            menu_had_focus.set(false);
            menu_hwnd.set(focus_menu());
        })
    };
    menu.on_mode_selected({
        let select_mode = select_mode.clone();
        move |index| select_mode(index)
    });
    menu.on_profile_chosen({
        let select = select.clone();
        move |id| select(id.to_string())
    });
    menu.on_dismiss({
        let close_menu = close_menu.clone();
        move || close_menu(true)
    });
    menu.window().on_close_requested({
        let menu_open = menu_open.clone();
        move || {
            menu_open.set(false);
            CloseRequestResponse::HideWindow
        }
    });

    // Shortcuts, also while a game has the focus.
    let on_hotkey: Rc<dyn Fn(Hotkey)> = {
        let config = config.clone();
        let set_overlay = set_overlay.clone();
        let select_mode = select_mode.clone();
        let menu_open = menu_open.clone();
        let open_menu = open_menu.clone();
        let close_menu = close_menu.clone();
        Rc::new(move |key| match key {
            Hotkey::ToggleOverlay => {
                let on = !config.borrow().overlay;
                set_overlay(on);
            }
            Hotkey::ToggleMenu => {
                if menu_open.get() {
                    close_menu(true);
                } else {
                    open_menu();
                }
            }
            Hotkey::Mode(index) => select_mode(index),
        })
    };
    HOTKEY_HANDLER.with(|handler| *handler.borrow_mut() = Some(on_hotkey));
    let (hotkeys, hotkey_failures) = hotkeys::spawn(config.borrow().shortcuts.all(), |key| {
        let _ = slint::invoke_from_event_loop(move || {
            let handler = HOTKEY_HANDLER.with(|handler| handler.borrow().clone());
            if let Some(handler) = handler {
                handler(key);
            }
        });
    });
    let hotkeys = Rc::new(hotkeys);
    // Shortcuts another program already uses, as of the last registration (checked every second).
    let shortcut_problem: RefCell<Vec<Hotkey>> = RefCell::new(Vec::new());

    // Changing a shortcut: while the new keys are entered no shortcut is registered, so they reach
    // the window instead of switching something.
    let end_shortcut_entry: Rc<dyn Fn()> = {
        let hotkeys = hotkeys.clone();
        let config = config.clone();
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let menu_weak = menu.as_weak();
        Rc::new(move || {
            hotkeys.set(config.borrow().shortcuts.all());
            hotkeys.pause(false);
            if let (Some(window), Some(tray), Some(menu)) = (window_weak.upgrade(), tray_weak.upgrade(), menu_weak.upgrade()) {
                window.set_capturing_shortcut(-1);
                window.set_shortcut_capture_hint(SharedString::new());
                show_shortcuts(&window, &tray, &menu, &config.borrow());
            }
        })
    };
    window.on_change_shortcut({
        let hotkeys = hotkeys.clone();
        let window_weak = window.as_weak();
        move |index| {
            hotkeys.pause(true);
            if let Some(window) = window_weak.upgrade() {
                window.set_capturing_shortcut(index);
                window.set_shortcut_capture_hint(SharedString::new());
            }
        }
    });
    window.on_shortcut_key({
        let config = config.clone();
        let dirty = dirty.clone();
        let window_weak = window.as_weak();
        let end = end_shortcut_entry.clone();
        move |index, text, ctrl, alt, shift, win| {
            let Some(&hotkey) = Hotkey::ALL.get(index as usize) else { return end() };
            let shortcut = match text.as_str() {
                // Esc: keep the shortcut as it was.
                "\u{1b}" => return end(),
                // Backspace: no shortcut.
                "\u{8}" if !(ctrl || alt || shift || win) => None,
                _ => {
                    // A modifier alone: wait for the key.
                    let Some(shortcut) = Shortcut::from_key_text(&text, ctrl, alt, shift, win) else { return };
                    if !shortcut.allowed() {
                        if let Some(window) = window_weak.upgrade() {
                            window.set_shortcut_capture_hint(
                                trf("{} would work while typing too: use Ctrl, Alt or Win with a key, or an F key alone.", &[&shortcut.describe()])
                                    .into(),
                            );
                        }
                        return;
                    }
                    Some(shortcut)
                }
            };
            config.borrow_mut().shortcuts.set(hotkey.index(), shortcut);
            dirty.set(true);
            log::write(format!(
                "Shortcut for {hotkey:?}: {}",
                shortcut.map(Shortcut::to_setting).unwrap_or_else(|| "none".into())
            ));
            end();
        }
    });
    window.on_cancel_shortcut({
        let end = end_shortcut_entry.clone();
        move || end()
    });

    // The overlay shows only while a game from the Games tab is in front, and over this app's
    // window while its Overlay tab is open, so changes show right away. Checked when another window
    // comes to the front and once a second (for tab changes and new games).
    let check_overlay_front: Rc<dyn Fn()> = {
        let overlay = overlay.clone();
        let game_index = game_index.clone();
        let config = config.clone();
        let window_weak = window.as_weak();
        let redraw_overlay = redraw_overlay.clone();
        Rc::new(move || {
            let Some(overlay) = overlay.as_ref() else { return };
            // Also called from Windows' foreground event: if the settings are in use right now, the
            // next check (within a second) catches up.
            if config.try_borrow_mut().is_err() || game_index.try_borrow_mut().is_err() {
                return;
            }
            let front = unsafe { GetForegroundWindow() };
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(front, Some(&mut pid));
            }
            let in_game = if pid == std::process::id() {
                let main_window = unsafe { FindWindowW(PCWSTR::null(), w!("Silent Performance")) }.ok();
                if main_window != Some(front) {
                    // The quick menu over a game: the overlay stays as it is.
                    return;
                }
                window_weak.upgrade().is_some_and(|w| w.get_current_tab() == OVERLAY_TAB)
            } else {
                games::process_path(pid).is_some_and(|path| {
                    let index = game_index.borrow();
                    index.game_of(&path).is_some_and(|game| !config.borrow().is_not_a_game(&game.path))
                })
            };
            if overlay.set_in_game(in_game) {
                redraw_overlay();
            }
        })
    };
    overlay::on_foreground_change({
        let check = check_overlay_front.clone();
        move || check()
    });

    // Known tuning software running now (seen every 5 seconds with the game check), named in
    // the warning about other programs changing the same settings.
    let running_tools: Rc<RefCell<Vec<system_check::Tool>>> = Rc::new(RefCell::new(Vec::new()));
    // Whether that warning had something to say at the last check.
    let conflict_seen = Cell::new(false);

    // Efficiency mode for background apps while a game runs.
    let relief = Rc::new(RefCell::new(Relief::default()));
    window.on_background_relief_toggled({
        let config = config.clone();
        let dirty = dirty.clone();
        let relief = relief.clone();
        move |on| {
            config.borrow_mut().background_relief = on;
            dirty.set(true);
            if !on && relief.borrow().active() {
                relief.borrow_mut().restore();
                log::write("Background apps back to normal");
            }
        }
    });

    // Interface language.
    window.on_language_chosen({
        let config = config.clone();
        let dirty = dirty.clone();
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let menu_weak = menu.as_weak();
        let refresh = refresh.clone();
        let refresh_games = refresh_games.clone();
        move |index| {
            let language = Language::from_index(index);
            config.borrow_mut().language = language;
            dirty.set(true);
            let _ = slint::select_bundled_translation(i18n::set(language));
            refresh();
            refresh_games();
            if let Some(window) = window_weak.upgrade() {
                show_overlay_settings(&window, &config.borrow());
            }
            if let (Some(window), Some(tray), Some(menu)) = (window_weak.upgrade(), tray_weak.upgrade(), menu_weak.upgrade()) {
                // The quick menu's close hint is translated text.
                show_shortcuts(&window, &tray, &menu, &config.borrow());
            }
        }
    });

    let watcher = RefCell::new(ProcessWatcher::default());
    let ticks = Cell::new(0u32);
    // When background apps were last put in efficiency mode during the current game.
    let relief_checked = Cell::new(None::<u32>);
    // Whether the window, the menu or the overlay was on screen at the last tick.
    let was_shown = Cell::new(true);
    // Frame counter: runs only while the overlay shows FPS or the quick menu is open. `fps_pid`: the
    // last program in front other than this app (the quick menu takes the focus).
    let fps_counter: RefCell<Option<FpsCounter>> = RefCell::new(None);
    // What the controller was last told about fan speeds being on screen.
    let fans_shown_sent: Cell<Option<bool>> = Cell::new(None);
    let fps_unavailable = Cell::new(!is_admin);
    let fps_pid = Cell::new(0u32);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), {
        let window_weak = window.as_weak();
        let commands = commands.clone();
        let tray_weak = tray.as_weak();
        let menu_weak = menu.as_weak();
        let config = config.clone();
        let select = select.clone();
        let session = session.clone();
        let overlay = overlay.clone();
        let history = history.clone();
        let relief = relief.clone();
        let running_tools = running_tools.clone();
        move || {
            let snapshot = shared.lock().map(|s| s.clone()).unwrap_or_default();
            check_overlay_front();
            // On screen: turned on and a game in front.
            let overlay_on = overlay.as_ref().is_some_and(|o| o.is_shown());
            let window_open = window_weak.upgrade().is_some_and(|w| w.window().is_visible());
            // Shortcuts another program already uses, after each registration.
            if let Some(failed) = hotkey_failures.try_iter().last()
                && *shortcut_problem.borrow() != failed
            {
                let all = config.borrow().shortcuts.all();
                let names: Vec<String> =
                    failed.iter().filter_map(|h| all[h.index()]).map(Shortcut::describe).collect();
                if !names.is_empty() {
                    log::write(format!("Shortcuts already used by another program: {}", names.join(", ")));
                }
                if let Some(window) = window_weak.upgrade() {
                    window.set_shortcut_problem(match names.is_empty() {
                        true => SharedString::new(),
                        false => trf("Already used by another program, so they do nothing: {}", &[&names.join(", ")]).into(),
                    });
                }
                *shortcut_problem.borrow_mut() = failed;
            }
            // Slint creates the native window only once the event loop runs, so the minimize-to-tray
            // hook set right after showing the window can miss it (when the app starts with its window
            // open, for one). Setting it again on the same window changes nothing.
            if window_open {
                tray_icon::minimize_to_tray(w!("Silent Performance"));
            }
            let (show_fps, show_latency) = {
                let settings = &config.borrow().overlay_settings;
                (settings.show_fps, settings.show_latency)
            };
            let counting = (overlay_on && (show_fps || show_latency)) || menu_open.get();
            let latency_wanted = show_latency && (overlay_on || menu_open.get());

            // Fan speeds take two BIOS calls: read them every second only while they are on screen.
            let fans_shown = window_open || menu_open.get() || (overlay_on && config.borrow().overlay_settings.show_fans);
            if fans_shown_sent.get() != Some(fans_shown) {
                let _ = commands.send(Command::ShowFanSpeeds(fans_shown));
                fans_shown_sent.set(Some(fans_shown));
            }

            let mut frames = FrameStats::default();
            if counting {
                // Latency needs more events: start again when it is turned on or off.
                if fps_counter.borrow().as_ref().is_some_and(|c| c.measures_latency() != latency_wanted) {
                    *fps_counter.borrow_mut() = None;
                }
                if fps_counter.borrow().is_none() && !fps_unavailable.get() {
                    match FpsCounter::start(latency_wanted) {
                        Ok(counter) => *fps_counter.borrow_mut() = Some(counter),
                        Err(e) => {
                            log::write(format!("FPS not available: {e}"));
                            fps_unavailable.set(true);
                        }
                    }
                }
                let pid = foreground_pid();
                if pid != 0 && pid != std::process::id() {
                    fps_pid.set(pid);
                }
                if let Some(counter) = fps_counter.borrow_mut().as_mut() {
                    frames = counter.read(fps_pid.get());
                }
            } else if fps_counter.borrow().is_some() {
                // Nothing needs it: stop counting frames.
                *fps_counter.borrow_mut() = None;
            }
            last_fps.set(frames);
            History::push_sample(&mut history.borrow_mut().fps, frames.fps);
            redraw_overlay();

            if menu_open.get() {
                // The window may only exist once the event loop got to it.
                if menu_hwnd.get().is_none() {
                    menu_hwnd.set(focus_menu());
                }
                // Clicking back into the game closes the menu.
                let front = unsafe { GetForegroundWindow() };
                if Some(front) == menu_hwnd.get() {
                    menu_had_focus.set(true);
                } else if menu_had_focus.get() {
                    close_menu(false);
                }
            }
            // With nothing on screen the app needs little memory: give back the pages it is not
            // using (they come back when needed), right away and then every 10 minutes.
            let shown = window_open || menu_open.get() || overlay_on;
            if !shown && (was_shown.replace(false) || ticks.get().is_multiple_of(600)) {
                trim_memory();
            }
            if shown {
                was_shown.set(true);
            }
            record_history(&mut history.borrow_mut(), &snapshot);
            if let (true, Some(menu)) = (menu_open.get(), menu_weak.upgrade()) {
                let game = session.borrow().as_ref().map(|s| s.name.clone());
                update_menu(&menu, &snapshot, &history.borrow(), frames, game.as_deref());
            }
            if let (Some(window), Some(tray)) = (window_weak.upgrade(), tray_weak.upgrade()) {
                // The window is filled only while it is open; the tray text every 5 seconds.
                if window_open {
                    update_ui(&window, &snapshot, &history.borrow());
                }
                if ticks.get().is_multiple_of(5) {
                    update_tray(&tray, &window.get_active_profile_name(), &snapshot);
                }

                // Charger plugged in or pulled out: switch to the profile remembered for it
                // (during a game: when the game closes).
                if let Some(source) = power::power_source() {
                    let power_text = match (source.on_battery, source.battery_percent) {
                        (true, Some(percent)) => trf("On battery · {}%", &[&percent]),
                        (true, None) => tr("On battery"),
                        (false, _) => tr("Plugged in"),
                    };
                    window.set_power_text(match session.borrow().as_ref() {
                        Some(game) => format!("{power_text} · {}", game.name).into(),
                        None => power_text.into(),
                    });
                    if on_battery.get() != Some(source.on_battery) {
                        let first_reading = on_battery.get().is_none();
                        on_battery.set(Some(source.on_battery));
                        if !first_reading {
                            let id = config.borrow().profile_for_power(source.on_battery);
                            let change = if source.on_battery { "Charger unplugged" } else { "Charger plugged in" };
                            let in_game = session.borrow().is_some();
                            if in_game {
                                log::write(format!("{change}: {id} after the game"));
                                if let Some(game) = session.borrow_mut().as_mut() {
                                    game.previous = id;
                                }
                            } else {
                                log::write(format!("{change}: switching to {id}"));
                                select(id);
                            }
                        }
                    }
                }
            }

            ticks.set(ticks.get().wrapping_add(1));
            // Add the tray icon again if Windows lost it (3 seconds after start, then once a minute).
            if ticks.get() == 3 || ticks.get().is_multiple_of(60) {
                match tray_icon::ensure_icon() {
                    tray_icon::IconState::Shown => {}
                    tray_icon::IconState::AddedAgain => log::write("Tray icon was missing; added it again"),
                    tray_icon::IconState::NotCreated => {
                        if ticks.get() == 3 {
                            log::write("Tray icon was not created");
                        }
                    }
                }
            }

            // Look for a running game every 5 seconds.
            if ticks.get().is_multiple_of(5) {
                let programs = watcher.borrow_mut().running();
                let running: Vec<String> = {
                    let index = game_index.borrow();
                    let config = config.borrow();
                    let mut keys: Vec<String> = programs
                        .iter()
                        .filter_map(|program| index.game_of(program))
                        .filter(|game| !config.is_not_a_game(&game.path))
                        .map(|game| games::normalize(&game.path))
                        .collect();
                    keys.sort();
                    keys.dedup();
                    keys
                };
                let event = tracker.borrow_mut().tick(&running);
                if let Some(event) = event {
                    game_event(event);
                }

                // Known tuning software that started or stopped.
                let tools = system_check::running_tools(watcher.borrow().processes().map(|(_, name, _)| name));
                if *running_tools.borrow() != tools {
                    let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
                    log::write(match names.is_empty() {
                        true => "No known tuning software running".to_string(),
                        false => format!("Tuning software running: {}", names.join(", ")),
                    });
                    *running_tools.borrow_mut() = tools;
                }
                // Another program changing the same settings, whichever it is.
                if let Some(window) = window_weak.upgrade() {
                    let text = conflict_text(&snapshot, &running_tools.borrow());
                    // A warning that comes back after it was gone shows again even if it was hidden.
                    if !text.is_empty() && !conflict_seen.replace(true) {
                        window.set_conflicts_hidden(false);
                    }
                    if text.is_empty() {
                        conflict_seen.set(false);
                    }
                    window.set_conflicts(text.into());
                }

                // Background apps in efficiency mode while a game runs: at its start, then every
                // 30 seconds for apps opened since.
                let playing = session.borrow().as_ref().map(|s| games::normalize(&s.path));
                match playing {
                    Some(game) if config.borrow().background_relief => {
                        let due = relief_checked.get().is_none_or(|at| ticks.get().wrapping_sub(at) >= 30);
                        if due {
                            relief_checked.set(Some(ticks.get()));
                            let watcher = watcher.borrow();
                            let count =
                                relief.borrow_mut().apply(watcher.processes(), |path| games::normalize(path).starts_with(&game));
                            if count > 0 {
                                log::write(format!("Efficiency mode for {count} background processes"));
                            }
                        }
                    }
                    _ => {
                        relief_checked.set(None);
                        if relief.borrow().active() {
                            relief.borrow_mut().restore();
                            log::write("Background apps back to normal");
                        }
                    }
                }
            }
            if dirty.replace(false) {
                if let Err(e) = config.borrow().save() {
                    log::write(format!("Could not save settings: {e}"));
                }
            }
            // Restart the watchdog if something ended it.
            let mut child = watchdog_child.borrow_mut();
            if let Some(running) = child.as_mut() {
                if !matches!(running.try_wait(), Ok(None)) {
                    log::write("Watchdog ended unexpectedly; restarting it");
                    *child = start_watchdog();
                }
            }
        }
    });

    tray.show()?;
    if !start_hidden {
        window.show()?;
        tray_icon::minimize_to_tray(w!("Silent Performance"));
    }
    slint::run_event_loop_until_quit()?;

    if relief.borrow().active() {
        relief.borrow_mut().restore();
        log::write("Background apps back to normal");
    }
    let _ = commands.send(Command::Shutdown);
    let _ = worker.join();
    if let Err(e) = config.borrow().save() {
        log::write(format!("Could not save settings: {e}"));
    }
    log::write("Stopped");
    Ok(())
}
