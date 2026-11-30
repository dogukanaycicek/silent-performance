#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, IsUserAnAdmin, SIGDN_FILESYSPATH, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, PCWSTR, w};

use silent_performance::config::{BiosMode, Config, FanProfile, Mode, PerformanceProfile, Profile};
use silent_performance::controller::{self, Command, ControlState, Snapshot};
use silent_performance::fps::FpsCounter;
use silent_performance::games::{self, Game, GameEvent, GameIndex, GameTracker, ProcessWatcher};
use silent_performance::hotkeys::{self, Hotkey};
use silent_performance::overlay::{Overlay, OverlayContent};
use silent_performance::{autostart, icon, log, power, watchdog};

thread_local! {
    /// Runs shortcut presses on the UI thread (the shortcut thread only sends the key over).
    static HOTKEY_HANDLER: RefCell<Option<Rc<dyn Fn(Hotkey)>>> = const { RefCell::new(None) };
}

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

/// Process id of the window in front (the game while playing).
fn foreground_pid() -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
    }
    pid
}

/// What the overlay shows: the active profile, then CPU, GPU and fans (and FPS when known).
fn overlay_content(snapshot: &Snapshot, config: &Config, fps: Option<f32>) -> OverlayContent {
    let active = config.active_profile();
    let mut lines = Vec::new();
    if let Some(fps) = fps {
        lines.push(format!("FPS {fps:.0}"));
    }
    let cpu = snapshot.cpu;
    lines.push(format!(
        "CPU {} · {}",
        cpu.temp_c.map_or_else(|| "--".to_string(), |t| format!("{t:.0} °C")),
        cpu.usage_pct.map_or_else(|| "--".to_string(), |u| format!("{u:.0}%")),
    ));
    lines.push(match &snapshot.gpu {
        Some(gpu) if gpu.asleep => "GPU asleep".to_string(),
        Some(gpu) => format!("GPU {:.0} °C · {}% · {:.0} W", gpu.temp_c, gpu.usage_pct, gpu.power_w),
        None => "GPU --".to_string(),
    });
    lines.push(match snapshot.fan_rpm {
        [Some(cpu), Some(gpu)] => format!("Fans {cpu} / {gpu} rpm"),
        [Some(rpm), None] | [None, Some(rpm)] => format!("Fans {rpm} rpm"),
        [None, None] => "Fans --".to_string(),
    });
    OverlayContent {
        title: display_name(active),
        lines,
        active_mode: active.mode.index(),
        click_hint: format!("{}: back to the game", hotkeys::describe(Hotkey::ToggleOverlayClicks)),
    }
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
    std::iter::once(SharedString::from("Game mode (last used)"))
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
                    Some(s) => format!("Playing {} · {}", s.name, display_name(config.active_profile())),
                    None => "No game running".to_string(),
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
                    config.borrow_mut().activate(&target, false);
                    log::write(format!("Game started: {}, switching to {target}", game.name));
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

    // In-game overlay. Its mode buttons run after the click is handled, never inside it.
    // `shown_for_clicks`: the overlay was off and only opened to pick a mode.
    let shown_for_clicks = Rc::new(Cell::new(false));
    let overlay: Option<Rc<Overlay>> = {
        let select_mode = select_mode.clone();
        let shown_for_clicks = shown_for_clicks.clone();
        let created = Overlay::create(move |mode| {
            let select_mode = select_mode.clone();
            let shown_for_clicks = shown_for_clicks.clone();
            Timer::single_shot(Duration::ZERO, move || {
                select_mode(mode);
                shown_for_clicks.set(false);
            });
        });
        created.map_err(|e| log::write(format!("Could not create the overlay: {e}"))).ok().map(Rc::new)
    };
    // Hide again an overlay that was only opened for its mode buttons.
    let hide_if_only_for_clicks: Rc<dyn Fn()> = {
        let overlay = overlay.clone();
        let shown_for_clicks = shown_for_clicks.clone();
        let config = config.clone();
        Rc::new(move || {
            if let Some(overlay) = &overlay {
                if !shown_for_clicks.get() && !overlay.is_clickable() && !config.borrow().overlay && overlay.is_visible() {
                    overlay.set_visible(false);
                }
            }
        })
    };

    let set_overlay: Rc<dyn Fn(bool)> = {
        let config = config.clone();
        let overlay = overlay.clone();
        let tray_weak = tray.as_weak();
        let dirty = dirty.clone();
        Rc::new(move |on| {
            config.borrow_mut().overlay = on;
            dirty.set(true);
            if let Some(overlay) = &overlay {
                overlay.set_visible(on);
            }
            if let Some(tray) = tray_weak.upgrade() {
                tray.set_overlay_on(on);
            }
        })
    };
    tray.set_overlay_on(config.borrow().overlay);
    if let (true, Some(overlay)) = (config.borrow().overlay, &overlay) {
        overlay.set_visible(true);
    }
    tray.on_toggle_overlay({
        let config = config.clone();
        let set_overlay = set_overlay.clone();
        move || {
            let on = !config.borrow().overlay;
            set_overlay(on);
        }
    });

    // Shortcuts, also while a game has the focus.
    let on_hotkey: Rc<dyn Fn(Hotkey)> = {
        let config = config.clone();
        let overlay = overlay.clone();
        let set_overlay = set_overlay.clone();
        let select_mode = select_mode.clone();
        let shown_for_clicks = shown_for_clicks.clone();
        Rc::new(move |key| match key {
            Hotkey::ToggleOverlay => {
                let on = !config.borrow().overlay;
                set_overlay(on);
            }
            Hotkey::ToggleOverlayClicks => {
                if let Some(overlay) = &overlay {
                    let clickable = !overlay.is_clickable();
                    if clickable {
                        shown_for_clicks.set(!overlay.is_visible());
                        overlay.set_clickable(true);
                    } else {
                        overlay.set_clickable(false);
                        if shown_for_clicks.replace(false) {
                            overlay.set_visible(false);
                        }
                    }
                }
            }
            Hotkey::Mode(index) => select_mode(index),
        })
    };
    HOTKEY_HANDLER.with(|handler| *handler.borrow_mut() = Some(on_hotkey));
    let hotkey_failures = hotkeys::spawn(|key| {
        let _ = slint::invoke_from_event_loop(move || {
            let handler = HOTKEY_HANDLER.with(|handler| handler.borrow().clone());
            if let Some(handler) = handler {
                handler(key);
            }
        });
    });
    if let Ok(failed) = hotkey_failures.recv_timeout(Duration::from_secs(2)) {
        if !failed.is_empty() {
            log::write(format!("Shortcuts already used by another program: {}", failed.join(", ")));
            window.set_shortcut_problem(format!("Already used by another program, so they do nothing: {}", failed.join(", ")).into());
        }
    }

    let history = Rc::new(RefCell::new(History::default()));
    let watcher = RefCell::new(ProcessWatcher::default());
    let ticks = Cell::new(0u32);
    // Frame counter: runs only while the overlay is shown. `fps_pid`: the last program in front
    // other than this app (the overlay takes the focus in click mode).
    let fps_counter: RefCell<Option<FpsCounter>> = RefCell::new(None);
    let fps_unavailable = Cell::new(!is_admin);
    let fps_pid = Cell::new(0u32);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), {
        let window_weak = window.as_weak();
        let tray_weak = tray.as_weak();
        let config = config.clone();
        let select = select.clone();
        let session = session.clone();
        let overlay = overlay.clone();
        move || {
            let snapshot = shared.lock().map(|s| s.clone()).unwrap_or_default();
            if let Some(overlay) = overlay.as_ref().filter(|o| o.is_visible()) {
                if fps_counter.borrow().is_none() && !fps_unavailable.get() {
                    match FpsCounter::start() {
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
                let fps = fps_counter.borrow_mut().as_mut().and_then(|counter| counter.read(fps_pid.get()));
                overlay.update(overlay_content(&snapshot, &config.borrow(), fps));
            } else if fps_counter.borrow().is_some() {
                // Overlay hidden: stop counting frames.
                *fps_counter.borrow_mut() = None;
            }
            hide_if_only_for_clicks();
            if let (Some(window), Some(tray)) = (window_weak.upgrade(), tray_weak.upgrade()) {
                update_ui(&window, &tray, &snapshot, &mut history.borrow_mut());

                // Charger plugged in or pulled out: switch to the profile remembered for it
                // (during a game: when the game closes).
                if let Some(source) = power::power_source() {
                    let power_text = match (source.on_battery, source.battery_percent) {
                        (true, Some(percent)) => format!("On battery · {percent}%"),
                        (true, None) => "On battery".to_string(),
                        (false, _) => "Plugged in".to_string(),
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

            // Look for a running game every 2 seconds.
            ticks.set(ticks.get().wrapping_add(1));
            if ticks.get() % 2 == 0 {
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
