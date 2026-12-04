//! Watchdog: a second copy of the app started as `--watchdog <pid>`. It sleeps until the main
//! process ends for any reason (normal exit, crash, or being killed) and then hands the fans back
//! to BIOS automatic control and undoes the app's other settings that would outlive it. Waiting on
//! a process handle costs no CPU time.

use std::os::windows::process::CommandExt;
use std::process::{Child, Command};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

use crate::hp_bios::HpBios;
use crate::log;

pub const ARG: &str = "--watchdog";

/// Starts the watchdog for the current process.
pub fn spawn() -> std::io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg(ARG)
        .arg(std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
}

/// Watchdog entry point: waits for `parent_pid` to exit, then restores automatic fans. On a
/// computer that is not supported the app changes nothing, so there is nothing to undo.
pub fn run(parent_pid: u32) {
    if !crate::device::control_supported() {
        return;
    }
    unsafe {
        let Ok(parent) = OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid) else {
            log::write(format!("Watchdog: could not watch process {parent_pid}"));
            return;
        };
        WaitForSingleObject(parent, INFINITE);
        let _ = CloseHandle(parent);

        let _ = CoInitializeEx(None, COINIT_MULTITHREADED).ok();
        match HpBios::connect().and_then(|bios| bios.restore_automatic()) {
            Ok(()) => log::write("Watchdog: app ended, fans on BIOS automatic control"),
            Err(e) => log::write(format!("Watchdog: could not restore automatic fans: {e}")),
        }
        CoUninitialize();
    }
    // The power plan keeps a CPU turbo or clock change across restarts: put its own values back.
    if let Err(e) = crate::cpu_clock::restore() {
        log::write(format!("Watchdog: could not put back the CPU turbo and clock settings: {e}"));
    }
    // A GPU clock limit and clock offsets would otherwise stay until the driver restarts.
    if let Ok(nvml) = nvml_wrapper::Nvml::init() {
        if let Ok(mut device) = nvml.device_by_index(0) {
            let _ = device.reset_gpu_locked_clocks();
            if crate::sensors::gpu_offsets_marked() {
                use nvml_wrapper::enum_wrappers::device::{Clock, PerformanceState};
                let reset = device
                    .set_clock_offset(Clock::Graphics, PerformanceState::Zero, 0)
                    .and_then(|_| device.set_clock_offset(Clock::Memory, PerformanceState::Zero, 0));
                match reset {
                    Ok(()) => {
                        crate::sensors::mark_gpu_offsets(false);
                        log::write("Watchdog: GPU clock offsets reset");
                    }
                    Err(e) => log::write(format!("Watchdog: could not reset the GPU clock offsets: {e}")),
                }
            }
        }
    }
}
