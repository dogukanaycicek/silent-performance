#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow};
use windows::core::{HSTRING, PCWSTR, w};

use silent_performance::config::{BiosMode, Config, FanProfile, PerformanceProfile, ProfileId};
use silent_performance::controller::{self, Command, ControlState, Snapshot};
use silent_performance::{autostart, icon, log, watchdog};

slint::include_modules!();

const HISTORY_LEN: usize = 120;

#[derive(Default)]
struct History {
    cpu: VecDeque<f32>,
    gpu: VecDeque<f32>,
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
    }
}

fn apply_profile_to_ui(window: &AppWindow, profile: FanProfile) {
    window.set_min_rpm(profile.min_rpm as f32);
    window.set_max_rpm(profile.max_rpm as f32);
    window.set_start_c(profile.start_c as f32);
    window.set_full_c(profile.full_c as f32);
}

fn apply_performance_to_ui(window: &AppWindow, performance: PerformanceProfile) {
    window.set_perf_bios_mode(performance.bios_mode.index());
    window.set_perf_cpu_w(performance.cpu_power_w as f32);
    window.set_perf_cpu_c(performance.cpu_temp_c as f32);
    window.set_perf_gpu_boost(performance.gpu_boost);
    window.set_perf_gpu_target(performance.gpu_target_c as f32);
    window.set_perf_gpu_clock(performance.gpu_clock_limit_mhz as f32);
}

fn update_ui(window: &AppWindow, tray: &AppTray, snapshot: &Snapshot, history: &mut History) {
    let cpu = snapshot.cpu;
    window.set_cpu_temp(cpu.temp_c.map(|t| format!("{t:.0} °C")).unwrap_or_else(|| "--".into()).into());
    window.set_cpu_detail(
        format!(
            "{}{} · {} load",
            snapshot.cpu_power.map(|p| format!("{:.0} W · ", p.socket_w)).unwrap_or_default(),
            cpu.clock_mhz.map(|c| format!("{:.2} GHz", c / 1000.0)).unwrap_or_else(|| "-- GHz".into()),
            cpu.usage_pct.map(|u| format!("{u:.0}%")).unwrap_or_else(|| "--".into()),
        )
        .into(),
    );
    window.set_cpu_detail2(
        snapshot
            .cpu_power
            .map(|p| format!("Limits {:.0} W · {:.0} °C", p.stapm_limit_w, p.tctl_limit_c))
            .unwrap_or_default()
            .into(),
    );

    match &snapshot.gpu {
        Some(gpu) => {
            window.set_gpu_temp(format!("{:.0} °C", gpu.temp_c).into());
            window.set_gpu_detail(format!("{:.0} W · {} MHz · {}% load", gpu.power_w, gpu.clock_mhz, gpu.usage_pct).into());
            let limit = match (snapshot.gpu_clock_limit, snapshot.gpu_thermal_limited) {
                (Some(mhz), true) => format!(" · held at {mhz} MHz (temp)"),
                (Some(mhz), false) => format!(" · limit {mhz} MHz"),
                (None, _) => String::new(),
            };
            window.set_gpu_detail2(
                format!("VRAM {:.1} / {:.1} GB{limit}", gpu.vram_used_mb as f32 / 1024.0, gpu.vram_total_mb as f32 / 1024.0).into(),
            );
        }
        None => {
            window.set_gpu_temp("--".into());
            window.set_gpu_detail("NVIDIA GPU not available".into());
            window.set_gpu_detail2("".into());
        }
    }

    let rpm = |v: Option<u32>| v.map(|r| r.to_string()).unwrap_or_else(|| "--".into());
    window.set_fan_main(format!("{} / {}", rpm(snapshot.fan_rpm[0]), rpm(snapshot.fan_rpm[1])).into());
    window.set_fan_detail(
        match (snapshot.state, snapshot.fan_target_rpm) {
            (ControlState::NoAccess, _) => "rpm · needs administrator".to_string(),
            (ControlState::Paused, _) => "rpm (CPU / GPU) · BIOS automatic".to_string(),
            (_, Some(target)) => format!("rpm (CPU / GPU) · target {target}"),
            _ => "rpm (CPU / GPU)".to_string(),
        }
        .into(),
    );

    let memory = snapshot.memory;
    if memory.total_mb > 0 {
        window.set_memory_main(format!("{:.1} / {:.1} GB", memory.used_mb as f32 / 1024.0, memory.total_mb as f32 / 1024.0).into());
        window.set_memory_detail(format!("{}% RAM used", memory.used_mb * 100 / memory.total_mb).into());
    }

    let (status, warning) = status_text(snapshot.state);
    window.set_status_text(status.into());
    window.set_status_warning(warning);

    History::push(&mut history.cpu, cpu.temp_c);
    History::push(&mut history.gpu, snapshot.gpu.as_ref().map(|g| g.temp_c));
    let (width, height) = (window.get_chart_width(), window.get_chart_height());
    window.set_cpu_path(History::path(&history.cpu, width, height).into());
    window.set_gpu_path(History::path(&history.gpu, width, height).into());
    window.set_cpu_values(ModelRc::new(VecModel::from(Vec::from(history.cpu.clone()))));
    window.set_gpu_values(ModelRc::new(VecModel::from(Vec::from(history.gpu.clone()))));

    tray.set_tray_tooltip(
        format!(
            "Silent Performance\nCPU {} · GPU {} · {} rpm",
            cpu.temp_c.map(|t| format!("{t:.0} °C")).unwrap_or_else(|| "--".into()),
            snapshot.gpu.as_ref().map(|g| format!("{:.0} °C", g.temp_c)).unwrap_or_else(|| "--".into()),
            rpm(snapshot.fan_rpm[0]),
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

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(watchdog::ARG) {
        if let Some(pid) = args.get(2).and_then(|p| p.parse().ok()) {
            watchdog::run(pid);
        }
        return Ok(());
    }

    // The software renderer keeps memory low; this UI does not need a GPU renderer.
    slint::BackendSelector::new().renderer_name("software".into()).select()?;

    let Some(instance) = SingleInstance::acquire() else {
        // Already running: bring its window to the front instead of starting a second copy.
        unsafe {
            if let Ok(hwnd) = FindWindowW(PCWSTR::null(), w!("Silent Performance")) {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        }
        return Ok(());
    };
    let start_hidden = args.iter().any(|a| a == autostart::TRAY_ARG);
    let instance = Rc::new(RefCell::new(Some(instance)));

    let is_admin = unsafe { IsUserAnAdmin().as_bool() };
    let config = Rc::new(RefCell::new(Config::load()));
    log::write(format!("Started (administrator: {is_admin})"));

    // The watchdog restores automatic fans even if this process crashes or is killed.
    let start_watchdog = move || -> Option<std::process::Child> {
        if !is_admin {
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
    let tray = AppTray::new()?;
    window.set_app_icon(icon::app_icon(64));
    tray.set_tray_icon(icon::app_icon(32));
    window.set_needs_admin(!is_admin);
    {
        let config = config.borrow();
        window.set_active_profile(config.active.index() as i32);
        tray.set_active_profile(config.active.index() as i32);
        window.set_fan_control(config.fan_control);
        window.set_start_with_windows(config.start_with_windows);
        apply_profile_to_ui(&window, config.active_profile());
        apply_performance_to_ui(&window, config.active_performance());
    }

    let dirty = Rc::new(Cell::new(false));
    let send_config = {
        let commands: Sender<Command> = commands.clone();
        let config = config.clone();
        let dirty = dirty.clone();
        move || {
            dirty.set(true);
            let _ = commands.send(Command::Apply(config.borrow().clone()));
        }
    };

    let select_profile = {
        let config = config.clone();
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let send_config = send_config.clone();
        move |index: i32| {
            let id = ProfileId::from_index(index);
            config.borrow_mut().active = id;
            if let Some(window) = window_weak.upgrade() {
                window.set_active_profile(id.index() as i32);
                apply_profile_to_ui(&window, config.borrow().profile(id));
                apply_performance_to_ui(&window, config.borrow().performance(id));
            }
            if let Some(tray) = tray_weak.upgrade() {
                tray.set_active_profile(id.index() as i32);
            }
            send_config();
        }
    };

    window.on_profile_selected({
        let select_profile = select_profile.clone();
        move |index| select_profile(index)
    });
    tray.on_select_profile(select_profile);

    window.on_profile_edited({
        let config = config.clone();
        let window_weak = window.as_weak();
        let send_config = send_config.clone();
        move |min_rpm, max_rpm, start_c, full_c| {
            let edited = FanProfile {
                min_rpm: min_rpm.round() as u32,
                max_rpm: max_rpm.round() as u32,
                start_c: start_c.round() as u32,
                full_c: full_c.round() as u32,
            };
            let active = config.borrow().active;
            config.borrow_mut().set_profile(active, edited);
            let sanitized = config.borrow().profile(active);
            if let Some(window) = window_weak.upgrade() {
                // Pull the sliders back inside the hard limits (e.g. ceiling below minimum).
                if sanitized.min_rpm != edited.min_rpm || sanitized.max_rpm != edited.max_rpm
                    || sanitized.start_c != edited.start_c || sanitized.full_c != edited.full_c
                {
                    apply_profile_to_ui(&window, sanitized);
                }
            }
            send_config();
        }
    });

    window.on_performance_edited({
        let config = config.clone();
        let window_weak = window.as_weak();
        let send_config = send_config.clone();
        move |mode, cpu_w, cpu_c, gpu_boost, gpu_target, gpu_clock| {
            let edited = PerformanceProfile {
                bios_mode: BiosMode::from_index(mode),
                cpu_power_w: cpu_w.round() as u32,
                cpu_temp_c: cpu_c.round() as u32,
                gpu_boost,
                gpu_target_c: gpu_target.round() as u32,
                gpu_clock_limit_mhz: gpu_clock.round() as u32,
            };
            let active = config.borrow().active;
            config.borrow_mut().set_performance(active, edited);
            let sanitized = config.borrow().performance(active);
            if sanitized != edited {
                if let Some(window) = window_weak.upgrade() {
                    // Keep the GPU clock slider where the user left it unless it was outside the limits.
                    if sanitized.gpu_clock_limit_mhz.abs_diff(edited.gpu_clock_limit_mhz) > 25
                        || sanitized.cpu_power_w != edited.cpu_power_w
                        || sanitized.cpu_temp_c != edited.cpu_temp_c
                        || sanitized.gpu_target_c != edited.gpu_target_c
                    {
                        apply_performance_to_ui(&window, sanitized);
                    }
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
            }
        }
    });
    tray.on_quit(|| {
        let _ = slint::quit_event_loop();
    });

    // Closing the window keeps the app running in the tray.
    window.window().on_close_requested(|| CloseRequestResponse::HideWindow);

    let history = Rc::new(RefCell::new(History::default()));
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), {
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let config = config.clone();
        move || {
            let snapshot = shared.lock().map(|s| s.clone()).unwrap_or_default();
            if let (Some(window), Some(tray)) = (window_weak.upgrade(), tray_weak.upgrade()) {
                update_ui(&window, &tray, &snapshot, &mut history.borrow_mut());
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
    }
    slint::run_event_loop_until_quit()?;

    let _ = commands.send(Command::Shutdown);
    let _ = worker.join();
    if let Err(e) = config.borrow().save() {
        log::write(format!("Could not save settings: {e}"));
    }
    log::write("Stopped");
    Ok(())
}
