//! Background worker: reads all sensors once per second, runs the fan curve and talks to the BIOS.
//! COM, PDH and NVML objects live only on this thread. The UI reads the latest [`Snapshot`]
//! and sends [`Command`]s.
//!
//! Safety: leaving (shutdown, pausing or a panic) hands the fans back to BIOS automatic control
//! right away. If the process is killed or crashes, the watchdog process does the same.

use std::cell::Cell;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::config::Config;
use crate::fan::{FanCommand, FanController};
use crate::hp_bios::HpBios;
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
}

pub enum Command {
    Apply(Config),
    Shutdown,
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
        let hardware = Hardware { bios: bios.as_ref(), ryzen: ryzen.as_ref(), sensors: &sensors };
        work_loop(&mut config, is_admin, &hardware, &guard, &shared, &commands);
        // `guard` drops here (also during a panic) and restores automatic fans if needed.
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

fn work_loop(
    config: &mut Config,
    is_admin: bool,
    hardware: &Hardware,
    guard: &FanGuard,
    shared: &Arc<Mutex<Snapshot>>,
    commands: &Receiver<Command>,
) {
    let Hardware { bios, ryzen, sensors } = *hardware;
    let mut fan = FanController::default();
    let mut next_tick = Instant::now();
    loop {
        // Wait for the next tick while handling commands as they arrive.
        loop {
            let now = Instant::now();
            if now >= next_tick {
                break;
            }
            match commands.recv_timeout(next_tick - now) {
                Ok(Command::Apply(new_config)) => *config = new_config,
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
        let gpu = sensors.gpu();
        let memory = sensors.memory();
        let fan_rpm = match bios {
            Some(b) => [b.fan_rpm(0).ok(), b.fan_rpm(1).ok()],
            None => [None, None],
        };

        let state = match bios {
            None if !is_admin => ControlState::NoAccess,
            None => ControlState::Unavailable,
            Some(_) if !config.fan_control => {
                if guard.engaged.get() {
                    guard.release();
                    fan.reset();
                }
                ControlState::Paused
            }
            Some(b) => {
                let command = fan.tick(&config.active_profile(), cpu.temp_c, gpu.as_ref().map(|g| g.temp_c));
                let result = match command {
                    FanCommand::None => Ok(()),
                    FanCommand::SetLevels(cpu_level, gpu_level) => b.set_fan_levels(cpu_level, gpu_level),
                    FanCommand::MaxOn => {
                        log::write(format!("Critical temperature (CPU {:?}, GPU {:?}): fans to full speed", cpu.temp_c, gpu.as_ref().map(|g| g.temp_c)));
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
            *snapshot = Snapshot { cpu, cpu_power, gpu, memory, fan_rpm, fan_target_rpm, state };
        }
    }
}
