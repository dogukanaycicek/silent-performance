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

use silent_performance::config::{BiosMode, Config, FanProfile, Mode, PerformanceProfile, Profile};
use silent_performance::controller::{self, Command, ControlState, Snapshot};
use silent_performance::{autostart, icon, log, power, watchdog};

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
        "Max".into()
    } else {
        format!("{} · {}", mode_name(profile.mode), profile.name)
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
    window.set_perf_gpu_boost(performance.gpu_boost);
    window.set_perf_gpu_target(performance.gpu_target_c as f32);
    window.set_perf_gpu_clock(performance.gpu_clock_limit_mhz as f32);
}

/// Shows the active mode, its profiles and the active profile's settings.
fn show_profile(window: &AppWindow, tray: &AppTray, config: &Config) {
    let active = config.active_profile();
    window.set_active_mode(active.mode.index());
    tray.set_active_mode(active.mode.index());
    let items: Vec<ProfileItem> = config
        .profiles_in(active.mode)
        .map(|p| ProfileItem { id: p.id.clone().into(), name: p.name.clone().into() })
        .collect();
    window.set_mode_profiles(ModelRc::new(VecModel::from(items)));
    window.set_active_profile_id(active.id.clone().into());
    window.set_active_profile_name(display_name(active).into());
    window.set_active_builtin(active.builtin);
    apply_fan_to_ui(window, active.fan);
    apply_performance_to_ui(window, active.performance);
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
        Some(gpu) if gpu.asleep => {
            window.set_gpu_temp("Asleep".into());
            window.set_gpu_detail("Powered down to save energy".into());
            window.set_gpu_detail2("Not read while asleep, so it can stay asleep".into());
        }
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
            (_, Some(target)) if snapshot.fan_boost => format!("rpm (CPU / GPU) · short boost to {target}"),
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
    let awake_gpu = snapshot.gpu.as_ref().filter(|g| !g.asleep);
    History::push(&mut history.gpu, awake_gpu.map(|g| g.temp_c));
    let (width, height) = (window.get_chart_width(), window.get_chart_height());
    window.set_cpu_path(History::path(&history.cpu, width, height).into());
    window.set_gpu_path(History::path(&history.gpu, width, height).into());
    window.set_cpu_values(ModelRc::new(VecModel::from(Vec::from(history.cpu.clone()))));
    window.set_gpu_values(ModelRc::new(VecModel::from(Vec::from(history.gpu.clone()))));

    tray.set_tray_tooltip(
        format!(
            "Silent Performance · {}\nCPU {} · GPU {} · {} rpm",
            window.get_active_profile_name(),
            cpu.temp_c.map(|t| format!("{t:.0} °C")).unwrap_or_else(|| "--".into()),
            match &snapshot.gpu {
                Some(g) if g.asleep => "asleep".to_string(),
                Some(g) => format!("{:.0} °C", g.temp_c),
                None => "--".to_string(),
            },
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

    // Start with the profile last chosen for the current power source.
    let on_battery = Rc::new(Cell::new(power::power_source().map(|p| p.on_battery)));
    if let Some(battery) = on_battery.get() {
        let id = config.borrow().profile_for_power(battery);
        config.borrow_mut().select(&id, battery);
    }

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
    window.set_fan_control(config.borrow().fan_control);
    window.set_start_with_windows(config.borrow().start_with_windows);
    show_profile(&window, &tray, &config.borrow());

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
        Rc::new(move || {
            if let (Some(window), Some(tray)) = (window_weak.upgrade(), tray_weak.upgrade()) {
                show_profile(&window, &tray, &config.borrow());
            }
        })
    };

    // Switch to a profile and remember it for the current power source and its mode.
    let select: Rc<dyn Fn(String)> = {
        let config = config.clone();
        let on_battery = on_battery.clone();
        let refresh = refresh.clone();
        let send_config = send_config.clone();
        Rc::new(move |id: String| {
            config.borrow_mut().select(&id, on_battery.get().unwrap_or(false));
            refresh();
            send_config();
        })
    };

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
        move |mode, cpu_w, cpu_c, gpu_boost, gpu_target, gpu_clock| {
            let edited = PerformanceProfile {
                bios_mode: BiosMode::from_index(mode),
                cpu_power_w: cpu_w.round() as u32,
                cpu_temp_c: cpu_c.round() as u32,
                gpu_boost,
                gpu_target_c: gpu_target.round() as u32,
                gpu_clock_limit_mhz: gpu_clock.round() as u32,
            };
            let active = config.borrow().active.clone();
            config.borrow_mut().update_performance(&active, edited);
            let sanitized = config.borrow().active_profile().performance;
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
        let select = select.clone();
        move || {
            let snapshot = shared.lock().map(|s| s.clone()).unwrap_or_default();
            if let (Some(window), Some(tray)) = (window_weak.upgrade(), tray_weak.upgrade()) {
                update_ui(&window, &tray, &snapshot, &mut history.borrow_mut());

                // Charger plugged in or pulled out: switch to the profile remembered for it.
                if let Some(source) = power::power_source() {
                    window.set_power_text(match (source.on_battery, source.battery_percent) {
                        (true, Some(percent)) => format!("On battery · {percent}%").into(),
                        (true, None) => "On battery".into(),
                        (false, _) => "Plugged in".into(),
                    });
                    if on_battery.get() != Some(source.on_battery) {
                        let first_reading = on_battery.get().is_none();
                        on_battery.set(Some(source.on_battery));
                        if !first_reading {
                            let id = config.borrow().profile_for_power(source.on_battery);
                            log::write(format!(
                                "{}: switching to {id}",
                                if source.on_battery { "Charger unplugged" } else { "Charger plugged in" }
                            ));
                            select(id);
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
