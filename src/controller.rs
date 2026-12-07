//! Background worker: reads all sensors once per second, runs the fan curve and talks to the BIOS.
//! COM, PDH and NVML objects live only on this thread. The UI reads the latest [`Snapshot`]
//! and sends [`Command`]s.
//!
//! Safety: leaving (shutdown, pausing or a panic) hands the fans back to BIOS automatic control
//! right away. If the process is killed or crashes, the watchdog process does the same.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::config::{BiosMode, Config, PerformanceProfile};
use crate::cpu_clock::{self, ClockSetting};
use crate::fan::{FanBoost, FanCommand, FanController};
use crate::gpu_limit::GpuLimiter;
use crate::hp_bios::{self, HpBios};
use crate::log;
use crate::ryzen::{PowerTable, RyzenSmu};
use crate::sensors::{CpuReading, GpuReading, MemoryReading, Sensors};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlState {
    /// Starting up, nothing read yet.
    #[default]
    Starting,
    /// The app is driving the fans with the active profile's curve.
    Active,
    /// Critical temperature: fans at full speed.
    Emergency,
    /// The user handed the fans back to the BIOS.
    Paused,
    /// Not running as administrator: monitoring only.
    NoAccess,
    /// The HP BIOS interface could not be opened.
    Unavailable,
    /// This computer is not supported: readings only, nothing is changed.
    Unsupported,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub cpu: CpuReading,
    /// CPU power and limits from the AMD power controller (needs PawnIO and administrator rights).
    pub cpu_power: Option<PowerTable>,
    pub gpu: Option<GpuReading>,
    pub memory: MemoryReading,
    pub fan_rpm: [Option<u32>; 2],
    pub fan_target_rpm: Option<u32>,
    pub state: ControlState,
    /// GPU clock limit in force (user limit or temperature target), MHz.
    pub gpu_clock_limit: Option<u32>,
    /// True while the temperature target is holding the GPU clock down.
    pub gpu_thermal_limited: bool,
    /// True during a short overheat boost above the profile's fan ceiling.
    pub fan_boost: bool,
    /// How often another program changed the CPU limits in the last 5 minutes (each time set back).
    pub cpu_limit_overrides: u32,
    /// GPU core and memory clock offsets in MHz, read every 10 seconds while the GPU is awake.
    pub gpu_clock_offsets: Option<(i32, i32)>,
    /// The offsets this app set, so different ones read back come from another program.
    pub gpu_offsets_applied: (i32, i32),
    /// Why the driver refused the profile's GPU clock offsets, if it did.
    pub gpu_offset_error: Option<String>,
}

/// Removes any GPU clock limit and clock offsets when dropped, so the GPU never stays capped or
/// overclocked after the app ends.
struct ClockGuard<'a> {
    sensors: &'a Sensors,
    limited: Cell<bool>,
    /// Offsets other than zero were set this session (or left over from a crash).
    offsets_set: Cell<bool>,
}

impl Drop for ClockGuard<'_> {
    fn drop(&mut self) {
        if self.limited.get() {
            match self.sensors.set_gpu_clock_limit(None) {
                Ok(()) => log::write("GPU clock limit removed"),
                Err(e) => log::write(format!("Could not remove the GPU clock limit: {e}")),
            }
        }
        if self.offsets_set.get() {
            match self.sensors.set_gpu_clock_offsets(0, 0) {
                Ok(()) => {
                    crate::sensors::mark_gpu_offsets(false);
                    log::write("GPU clock offsets reset");
                }
                Err(e) => log::write(format!("Could not reset the GPU clock offsets: {e}")),
            }
        }
    }
}

/// HP's own software writes its CPU limits back about every 30 s, so they are checked every second
/// (the power table is read every second anyway). Re-applying is logged at most this often.
const CPU_LIMIT_LOG_EVERY_S: u64 = 300;

fn bios_mode_value(mode: BiosMode) -> u8 {
    match mode {
        BiosMode::Balanced => hp_bios::THERMAL_MODE_BALANCED,
        BiosMode::Performance => hp_bios::THERMAL_MODE_PERFORMANCE,
        BiosMode::Cool => hp_bios::THERMAL_MODE_COOL,
    }
}

fn apply_cpu_limits(ryzen: &RyzenSmu, performance: &PerformanceProfile) {
    if let Err(e) = ryzen.set_power_limit(performance.cpu_power_w) {
        log::write(format!("Could not set the CPU power limit: {e}"));
    }
    if let Err(e) = ryzen.set_temperature_limit(performance.cpu_temp_c) {
        log::write(format!("Could not set the CPU temperature limit: {e}"));
    }
}

/// The profile's CPU turbo and highest clock, fitted to the CPU's own range.
fn clock_setting(performance: &PerformanceProfile) -> ClockSetting {
    ClockSetting::from_profile(performance.cpu_turbo, performance.cpu_max_mhz, cpu_clock::clock_range())
}

fn clock_text(setting: ClockSetting) -> String {
    match (setting.turbo, setting.max_mhz) {
        (false, _) => "turbo off".into(),
        (true, Some(mhz)) => format!("turbo up to {mhz} MHz"),
        (true, None) => "turbo on".into(),
    }
}

/// Puts the power plan's own CPU turbo and clock values back when dropped (also during a panic).
struct CpuClockGuard;

impl Drop for CpuClockGuard {
    fn drop(&mut self) {
        if let Err(e) = cpu_clock::restore() {
            log::write(format!("Could not put back the CPU turbo and clock settings: {e}"));
        }
    }
}

/// The BIOS keeps manual fan levels for only about 120 s after its thermal mode was last set. Then
/// it takes the fans back, ignores further fan levels (repeating them does not extend the time) and
/// puts back its own CPU limits for the mode. Setting the mode again starts a new 120 s, so while
/// the app runs the fans the mode is set again this often (seconds).
const BIOS_MODE_REFRESH_S: u64 = 90;

/// Sets a profile's BIOS thermal mode and GPU Dynamic Boost (written only if it differs).
fn set_bios_mode(b: &HpBios, performance: &PerformanceProfile) {
    if let Err(e) = b.set_thermal_mode(bios_mode_value(performance.bios_mode)) {
        log::write(format!("Could not set the BIOS mode: {e}"));
    }
    if let Err(e) = b.set_gpu_boost(performance.gpu_boost) {
        log::write(format!("Could not set GPU Dynamic Boost: {e}"));
    }
}

/// Applies a profile's BIOS mode, GPU boost, CPU limits, and CPU turbo and highest clock.
fn apply_performance(bios: Option<&HpBios>, ryzen: Option<&RyzenSmu>, performance: &PerformanceProfile) {
    if let Some(b) = bios {
        set_bios_mode(b, performance);
    }
    if let Some(r) = ryzen {
        apply_cpu_limits(r, performance);
    }
    let clock = clock_setting(performance);
    if let Err(e) = cpu_clock::apply(clock) {
        log::write(format!("Could not set the CPU turbo and highest clock: {e}"));
    }
    log::write(format!(
        "Performance applied: {:?}, CPU {} W / {} °C, {}, GPU boost {}, GPU target {} °C",
        performance.bios_mode,
        performance.cpu_power_w,
        performance.cpu_temp_c,
        clock_text(clock),
        performance.gpu_boost,
        performance.gpu_target_c
    ));
}

/// Power limit differences up to this are left alone: during games the laptop nudges the CPU limit
/// by 1–2 W every few seconds (it shifts power between CPU and GPU), which is harmless.
const CPU_POWER_TOLERANCE_W: f32 = 3.0;

/// True when the CPU limits read back differ from what the profile asks for.
fn cpu_limits_drifted(table: &PowerTable, performance: &PerformanceProfile) -> bool {
    let watts = performance.cpu_power_w as f32;
    (table.stapm_limit_w - watts).abs() > CPU_POWER_TOLERANCE_W
        || (table.slow_limit_w - watts).abs() > CPU_POWER_TOLERANCE_W
        || (table.fast_limit_w - watts).abs() > CPU_POWER_TOLERANCE_W
        || (table.tctl_limit_c - performance.cpu_temp_c as f32).abs() > 0.5
}

pub enum Command {
    Apply(Config),
    /// Whether fan speeds are on screen (window, quick menu or overlay): they are read every
    /// second then, otherwise every `FAN_READ_IDLE_S` seconds.
    ShowFanSpeeds(bool),
    Shutdown,
}

/// How often fan speeds are read while nothing shows them. Fan control does not need them: it
/// sets speeds from temperatures. Reading them takes two BIOS calls.
const FAN_READ_IDLE_S: u64 = 10;
/// CPU limit changes by other programs are counted over this many seconds.
const OVERRIDE_WINDOW_S: u64 = 300;
/// The warning about another program changing the CPU limits needs this many changes within
/// `OVERRIDE_WINDOW_S`: HP's software did it about every 30 s, while the BIOS on its own resets them
/// once every few minutes during games, which the app fixes within a second.
pub const OVERRIDES_TO_WARN: u32 = 3;
/// For this many seconds after the app applies a profile, changed CPU limits are its own doing:
/// the BIOS sets its own limits for the new mode about a second later, and the power table can
/// still show the previous ones. They are set again but not counted as another program's change.
const APPLY_SETTLE_S: u64 = 10;
/// GPU clock offsets are read this often (seconds).
const GPU_OFFSETS_EVERY_S: u64 = 10;
/// The power plan's CPU turbo and clock values are checked this often (seconds), in case another
/// plan was chosen or another program changed them.
const CPU_CLOCK_CHECK_EVERY_S: u64 = 10;

/// First wait between NVML reconnects while the driver keeps failing (seconds); it doubles up to
/// `RECONNECT_MAX_S`. After `RECONNECT_QUIET_S` without errors a new failure is handled at once.
const RECONNECT_MIN_S: u64 = 30;
const RECONNECT_MAX_S: u64 = 1800;
const RECONNECT_QUIET_S: u64 = 600;

/// Paces NVML reconnects after GPU driver errors: the first at once, then further apart while the
/// driver keeps failing, so a GPU that stays broken does not fill the log.
#[derive(Debug)]
struct ReconnectPacer {
    since_s: Option<u64>,
    wait_s: u64,
    quiet_s: u64,
}

impl Default for ReconnectPacer {
    fn default() -> Self {
        Self { since_s: None, wait_s: RECONNECT_MIN_S, quiet_s: 0 }
    }
}

impl ReconnectPacer {
    /// Called once per second with whether NVML needs reconnecting; true when it is time to.
    fn tick(&mut self, lost: bool) -> bool {
        if let Some(s) = self.since_s.as_mut() {
            *s += 1;
        }
        if !lost {
            self.quiet_s += 1;
            return false;
        }
        let new_failure = self.quiet_s >= RECONNECT_QUIET_S;
        self.quiet_s = 0;
        match self.since_s {
            None => {}
            Some(_) if new_failure => self.wait_s = RECONNECT_MIN_S,
            Some(s) if s < self.wait_s => return false,
            Some(_) => self.wait_s = (self.wait_s * 2).min(RECONNECT_MAX_S),
        }
        self.since_s = Some(0);
        true
    }
}

/// Hands the fans back to the BIOS when dropped (also during a panic), if the worker had taken them over.
struct FanGuard<'a> {
    bios: Option<&'a HpBios>,
    engaged: Cell<bool>,
}

impl FanGuard<'_> {
    fn release(&self) {
        if !self.engaged.replace(false) {
            return;
        }
        let Some(bios) = self.bios else { return };
        match bios.restore_automatic() {
            Ok(()) => log::write("Fans returned to BIOS automatic control"),
            Err(e) => log::write(format!("Could not return fans to BIOS automatic control: {e}")),
        }
    }
}

impl Drop for FanGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn spawn(config: Config, is_admin: bool, shared: Arc<Mutex<Snapshot>>) -> (Sender<Command>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("controller".into())
        .spawn(move || run(config, is_admin, shared, receiver))
        .expect("failed to start controller thread");
    (sender, handle)
}

fn run(mut config: Config, is_admin: bool, shared: Arc<Mutex<Snapshot>>, commands: Receiver<Command>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED).ok();
    }
    let bios = if is_admin {
        match HpBios::connect() {
            Ok(bios) => Some(bios),
            Err(e) => {
                log::write(format!("HP BIOS interface unavailable: {e}"));
                None
            }
        }
    } else {
        None
    };
    let supported = crate::device::control_supported();
    if !supported {
        let device = crate::device::this();
        log::write(if device.supported() {
            format!("{} is set: readings only, no settings are changed", crate::device::MONITOR_ONLY_ENV)
        } else {
            format!(
                "This computer is not supported ({}, board {} {}): readings only, no settings are changed",
                device.display_name(),
                device.manufacturer,
                device.board
            )
        });
    }
    let sensors = Sensors::open();
    let ryzen = if is_admin {
        match RyzenSmu::open() {
            Ok(smu) => Some(smu),
            Err(e) => {
                log::write(format!("CPU power controller unavailable: {e}"));
                None
            }
        }
    } else {
        None
    };
    {
        let guard = FanGuard { bios: bios.as_ref(), engaged: Cell::new(false) };
        // Offsets left set by a crash are reset with the first profile applied.
        let control = is_admin && supported;
        let clock_guard = ClockGuard {
            sensors: &sensors,
            limited: Cell::new(false),
            offsets_set: Cell::new(control && crate::sensors::gpu_offsets_marked()),
        };
        let _cpu_clock_guard = control.then_some(CpuClockGuard);
        let hardware = Hardware { bios: bios.as_ref(), ryzen: ryzen.as_ref(), sensors: &sensors };
        work_loop(&mut config, is_admin, supported, &hardware, &guard, &clock_guard, &shared, &commands);
        // The guards drop here (also during a panic): automatic fans, no GPU clock limit, the
        // power plan's own CPU turbo and clock values.
    }
    drop(ryzen);
    drop(sensors);
    drop(bios);
    unsafe { CoUninitialize() };
}

struct Hardware<'a> {
    bios: Option<&'a HpBios>,
    ryzen: Option<&'a RyzenSmu>,
    sensors: &'a Sensors,
}

#[allow(clippy::too_many_arguments)]
fn work_loop(
    config: &mut Config,
    is_admin: bool,
    supported: bool,
    hardware: &Hardware,
    guard: &FanGuard,
    clock_guard: &ClockGuard,
    shared: &Arc<Mutex<Snapshot>>,
    commands: &Receiver<Command>,
) {
    let Hardware { bios, ryzen, sensors } = *hardware;
    // Settings are written only with administrator rights on a supported computer.
    let control = is_admin && supported;
    let mut fan = FanController::default();
    let mut boost = FanBoost::default();
    let mut gpu_limiter = GpuLimiter::default();
    let mut applied_performance: Option<PerformanceProfile> = None;
    // When the app last set its own CPU limits or BIOS mode (see `APPLY_SETTLE_S`).
    let mut last_apply: Option<Instant> = None;
    // When the BIOS thermal mode was last set (see `BIOS_MODE_REFRESH_S`); `None` once the fans were
    // handed back to the BIOS, so the mode is set again as soon as the app takes them.
    let mut last_mode_set: Option<Instant> = None;
    let mut applied_clock_limit: Option<Option<u32>> = None;
    let mut reapplied_since_log: u32 = 0;
    let mut last_reapply_log: Option<Instant> = None;
    let mut was_thermal_limited = false;
    let mut next_tick = Instant::now();
    let mut fan_speeds_shown = true;
    let mut fan_rpm: [Option<u32>; 2] = [None, None];
    let mut last_fan_read: Option<Instant> = None;
    let mut overrides: VecDeque<Instant> = VecDeque::new();
    let mut gpu_clock_offsets: Option<(i32, i32)> = None;
    let mut last_offsets_read: Option<Instant> = None;
    // Offsets set on the GPU (`None` until set, and again after the GPU slept), and the last
    // refusal, so a refused setting is not retried every second.
    let mut applied_offsets: Option<(i32, i32)> = None;
    let mut offset_error: Option<((i32, i32), String)> = None;
    let mut reconnect = ReconnectPacer::default();
    let mut last_clock_check = Instant::now();
    loop {
        // Wait for the next tick while handling commands as they arrive.
        loop {
            let now = Instant::now();
            if now >= next_tick {
                break;
            }
            match commands.recv_timeout(next_tick - now) {
                Ok(Command::Apply(new_config)) => *config = new_config,
                Ok(Command::ShowFanSpeeds(shown)) => fan_speeds_shown = shown,
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
        next_tick += Duration::from_secs(1);
        if next_tick < Instant::now() {
            next_tick = Instant::now() + Duration::from_secs(1);
        }

        let mut cpu = sensors.cpu();
        // Prefer the CPU's own sensor (Tctl) over the ACPI thermal zone when PawnIO is available.
        if let Some(tctl) = ryzen.and_then(RyzenSmu::tctl_c) {
            cpu.temp_c = Some(tctl);
        }
        let cpu_power = ryzen.and_then(RyzenSmu::power_table);
        // After a GPU driver crash NVML keeps failing until it is opened again. The crash has also
        // cleared the clock limit and offsets, so they are set again below.
        if reconnect.tick(sensors.gpu_lost()) {
            if sensors.reconnect_gpu() {
                log::write("NVIDIA driver error: reconnected, GPU settings are applied again");
            } else {
                log::write("NVIDIA driver error: could not reconnect yet");
            }
            applied_offsets = None;
            applied_clock_limit = None;
            offset_error = None;
        }
        let gpu = sensors.gpu();
        let memory = sensors.memory();
        if let Some(b) = bios {
            if fan_speeds_shown || last_fan_read.is_none_or(|t| t.elapsed().as_secs() >= FAN_READ_IDLE_S) {
                fan_rpm = [b.fan_rpm(0).ok(), b.fan_rpm(1).ok()];
                last_fan_read = Some(Instant::now());
            }
        }

        // Performance settings of the active profile: applied when they change, and the CPU
        // limits are re-applied if something else (HP's own software) overwrites them.
        let performance = config.active_profile().performance;
        if control && applied_performance != Some(performance) {
            apply_performance(bios, ryzen, &performance);
            applied_performance = Some(performance);
            last_apply = Some(Instant::now());
            last_mode_set = Some(Instant::now());
        } else if let (true, Some(r), Some(table)) = (control, ryzen, cpu_power.as_ref()) {
            if cpu_limits_drifted(table, &performance) {
                apply_cpu_limits(r, &performance);
                // HP's software hands the fans to the BIOS at the same moments: take them back now.
                fan.resend_now();
                // Shortly after the app's own change this is the BIOS and the power table catching
                // up, not another program.
                let settling = last_apply.is_some_and(|t| t.elapsed().as_secs() < APPLY_SETTLE_S);
                if !settling {
                    reapplied_since_log += 1;
                    overrides.push_back(Instant::now());
                    if last_reapply_log.is_none_or(|t| t.elapsed().as_secs() >= CPU_LIMIT_LOG_EVERY_S) {
                        log::write(format!(
                            "CPU limits overwritten by other software ({:.0} W / {:.0} °C); re-applied {} time(s) since last note",
                            table.stapm_limit_w, table.tctl_limit_c, reapplied_since_log
                        ));
                        reapplied_since_log = 0;
                        last_reapply_log = Some(Instant::now());
                    }
                }
            }
        }
        // Keep the BIOS taking the app's fan levels (see `BIOS_MODE_REFRESH_S`). Left out during
        // full fan speed, which uses another command; at such temperatures the BIOS runs the fans
        // fast on its own as well. The BIOS sets its own CPU limits again about a second later,
        // which the check above then puts back without counting it as another program's change.
        if let (true, Some(b), true) = (control, bios, config.fan_control) {
            let due = last_mode_set.is_none_or(|t| t.elapsed().as_secs() >= BIOS_MODE_REFRESH_S);
            if due && !fan.in_emergency() {
                set_bios_mode(b, &performance);
                last_mode_set = Some(Instant::now());
                last_apply = Some(Instant::now());
                fan.resend_now();
            }
        }
        if control && last_clock_check.elapsed().as_secs() >= CPU_CLOCK_CHECK_EVERY_S {
            last_clock_check = Instant::now();
            let clock = clock_setting(&performance);
            if cpu_clock::drifted(clock) {
                match cpu_clock::apply(clock) {
                    Ok(()) => log::write(format!("CPU turbo and clock settings were changed elsewhere; set again ({})", clock_text(clock))),
                    Err(e) => log::write(format!("Could not set the CPU turbo and highest clock again: {e}")),
                }
            }
        }

        // A sleeping GPU is not read (that would wake it): no temperature, nothing to limit.
        let awake_gpu = gpu.as_ref().filter(|g| !g.asleep);
        let gpu_temp = awake_gpu.map(|g| g.temp_c);
        while overrides.front().is_some_and(|t| t.elapsed().as_secs() >= OVERRIDE_WINDOW_S) {
            overrides.pop_front();
        }
        // GPU clock offsets of the profile: written only once the user set some (or a crash left
        // some), and again after the GPU slept.
        if awake_gpu.is_none() {
            applied_offsets = None;
        } else if control {
            let wanted = performance.gpu_offsets();
            let refused = offset_error.as_ref().is_some_and(|(offsets, _)| *offsets == wanted);
            let needed = wanted != (0, 0) || clock_guard.offsets_set.get();
            if needed && applied_offsets != Some(wanted) && !refused {
                match sensors.set_gpu_clock_offsets(wanted.0, wanted.1) {
                    Ok(()) => {
                        applied_offsets = Some(wanted);
                        offset_error = None;
                        let set = wanted != (0, 0);
                        clock_guard.offsets_set.set(set);
                        crate::sensors::mark_gpu_offsets(set);
                        log::write(format!("GPU clock offsets set: core {:+} MHz, memory {:+} MHz", wanted.0, wanted.1));
                        // Read them back below, so the warning does not compare the new offsets
                        // with a reading from before the change.
                        last_offsets_read = None;
                    }
                    Err(e) => {
                        log::write(format!("GPU clock offsets {wanted:?} refused: {e}"));
                        offset_error = Some((wanted, e));
                    }
                }
            }
        }
        if awake_gpu.is_none() {
            gpu_clock_offsets = None;
        } else if last_offsets_read.is_none_or(|t| t.elapsed().as_secs() >= GPU_OFFSETS_EVERY_S) {
            gpu_clock_offsets = sensors.gpu_clock_offsets();
            last_offsets_read = Some(Instant::now());
        }

        // GPU temperature target and fixed clock limit.
        let mut gpu_clock_limit = None;
        if let (true, Some(g)) = (control, awake_gpu) {
            let limit = gpu_limiter.tick(g.temp_c, performance.gpu_target_c, performance.gpu_clock_limit(), g.clock_mhz);
            if applied_clock_limit != Some(limit) {
                if let Err(e) = sensors.set_gpu_clock_limit(limit) {
                    log::write(format!("Could not set the GPU clock limit to {limit:?}: {e}"));
                }
                clock_guard.limited.set(limit.is_some());
                applied_clock_limit = Some(limit);
            }
            gpu_clock_limit = limit;
            let thermal = gpu_limiter.thermal_cap().is_some();
            if thermal != was_thermal_limited {
                log::write(if thermal {
                    format!("GPU above {} °C target: lowering its clock limit", performance.gpu_target_c)
                } else {
                    "GPU back under its temperature target: clock limit lifted".to_string()
                });
                was_thermal_limited = thermal;
            }
        }

        let state = match bios {
            _ if !supported => ControlState::Unsupported,
            None if !is_admin => ControlState::NoAccess,
            None => ControlState::Unavailable,
            Some(_) if !config.fan_control => {
                if guard.engaged.get() {
                    guard.release();
                    fan.reset();
                    boost.reset();
                }
                last_mode_set = None;
                ControlState::Paused
            }
            Some(b) => {
                let fan_profile = config.active_profile().fan;
                // Short boost above the ceiling when the GPU stays at its target although its clock
                // is already being lowered (only for profiles that allow one).
                let held_hot = fan_profile.boost().is_some()
                    && gpu_limiter.thermal_cap().is_some()
                    && gpu_temp.is_some_and(|t| t >= performance.gpu_target_c as f32);
                let was_boosting = boost.active();
                let boosting = boost.tick(held_hot);
                if boosting && !was_boosting {
                    log::write(format!(
                        "GPU still at {:.0} °C (target {} °C) despite the lower clock: short fan boost up to {} rpm",
                        gpu_temp.unwrap_or_default(),
                        performance.gpu_target_c,
                        fan_profile.boost_rpm
                    ));
                } else if was_boosting && !boosting {
                    log::write("Fan boost ended");
                }
                let command = fan.tick(&fan_profile, cpu.temp_c, gpu_temp, boosting);
                let result = match command {
                    FanCommand::None => Ok(()),
                    FanCommand::SetLevels(cpu_level, gpu_level) => b.set_fan_levels(cpu_level, gpu_level),
                    FanCommand::MaxOn => {
                        log::write(format!("Critical temperature (CPU {:?}, GPU {:?}): fans to full speed", cpu.temp_c, gpu_temp));
                        b.set_max_fan(true)
                    }
                    FanCommand::MaxOff => {
                        log::write("Temperatures back to normal: leaving full speed");
                        b.set_max_fan(false)
                    }
                };
                if command != FanCommand::None {
                    guard.engaged.set(true);
                }
                if let Err(e) = result {
                    log::write(format!("Fan command {command:?} failed: {e}"));
                }
                if fan.in_emergency() { ControlState::Emergency } else { ControlState::Active }
            }
        };

        let fan_target_rpm = matches!(state, ControlState::Active | ControlState::Emergency).then(|| fan.target_rpm());
        if let Ok(mut snapshot) = shared.lock() {
            *snapshot = Snapshot {
                cpu,
                cpu_power,
                gpu,
                memory,
                fan_rpm,
                fan_target_rpm,
                state,
                gpu_clock_limit,
                gpu_thermal_limited: was_thermal_limited,
                fan_boost: boost.active(),
                cpu_limit_overrides: overrides.len() as u32,
                gpu_clock_offsets,
                gpu_offsets_applied: applied_offsets.unwrap_or((0, 0)),
                gpu_offset_error: offset_error.as_ref().map(|(_, e)| e.clone()),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::builtin_profiles;

    fn table(watts: f32, celsius: f32) -> PowerTable {
        PowerTable { stapm_limit_w: watts, fast_limit_w: watts, slow_limit_w: watts, tctl_limit_c: celsius, ..Default::default() }
    }

    #[test]
    fn reconnects_at_once_then_further_apart() {
        let mut pacer = ReconnectPacer::default();
        let times: Vec<u64> = (0..400).filter(|_| pacer.tick(true)).collect();
        assert_eq!(times, vec![0, 30, 90, 210], "waits of 30, 60 and 120 s");
    }

    #[test]
    fn never_waits_longer_than_the_maximum() {
        let mut pacer = ReconnectPacer::default();
        let times: Vec<u64> = (0..20_000).filter(|_| pacer.tick(true)).collect();
        let longest = times.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert_eq!(longest, RECONNECT_MAX_S);
    }

    #[test]
    fn a_new_failure_after_a_quiet_spell_is_handled_at_once() {
        let mut pacer = ReconnectPacer::default();
        for _ in 0..300 {
            pacer.tick(true);
        }
        for _ in 0..RECONNECT_QUIET_S {
            assert!(!pacer.tick(false));
        }
        assert!(pacer.tick(true), "driver worked for 10 minutes, then failed again");
        assert!(!pacer.tick(true));
        assert_eq!((0..RECONNECT_MIN_S).filter(|_| pacer.tick(true)).count(), 1, "back to the short wait");
    }

    #[test]
    fn small_power_nudges_are_not_drift() {
        let performance = builtin_profiles().into_iter().find(|p| p.id == "game-gpu").unwrap().performance;
        let (w, c) = (performance.cpu_power_w as f32, performance.cpu_temp_c as f32);
        assert!(!cpu_limits_drifted(&table(w, c), &performance));
        assert!(!cpu_limits_drifted(&table(w + 1.0, c), &performance), "1 W nudge from the laptop");
        assert!(!cpu_limits_drifted(&table(w + 2.0, c), &performance), "2 W nudge from the laptop");
        assert!(cpu_limits_drifted(&table(65.0, c), &performance), "HP software's 65 W");
        assert!(cpu_limits_drifted(&table(w, 90.0), &performance), "temperature limit changed");
    }
}