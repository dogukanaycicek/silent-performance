//! Background apps while a game runs: Windows' efficiency mode (they get less CPU time, at lower
//! clocks) and low memory priority (when memory runs short, Windows takes it from them before the
//! game). Only apps with a window are touched, together with their helper processes; apps playing
//! sound (a voice chat, music) and recording or overlay tools are left alone. Everything is put
//! back when the game ends, and when this app quits.

use std::collections::{HashMap, HashSet};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Threading::{
    GetProcessInformation, MEMORY_PRIORITY, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, OpenProcess,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, ProcessMemoryPriority,
    ProcessPowerThrottling, SetProcessInformation,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface};

/// Programs never touched, even with a window: the Windows shell, and tools that must keep up
/// with the game (recording, streaming, overlays).
const LEFT_ALONE: [&str; 14] = [
    "explorer.exe",
    "dwm.exe",
    "applicationframehost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "textinputhost.exe",
    "obs64.exe",
    "obs32.exe",
    "streamlabs obs.exe",
    "gameoverlayui.exe",
    "nvidia overlay.exe",
    "nvidia share.exe",
    "rtss.exe",
];

struct Changed {
    /// Kept open, so a process id reused by a new process cannot be mistaken for this one.
    handle: HANDLE,
    memory_priority: MEMORY_PRIORITY,
    throttling: PROCESS_POWER_THROTTLING_STATE,
}

#[derive(Default)]
pub struct Relief {
    changed: HashMap<u32, Changed>,
}

impl Relief {
    pub fn active(&self) -> bool {
        !self.changed.is_empty()
    }

    /// Puts the background apps among `processes` (id, file name, full path) in efficiency mode,
    /// except programs for which `is_game` says yes. Apps already changed are skipped. Returns how
    /// many processes were changed now.
    pub fn apply<'a>(
        &mut self,
        processes: impl IntoIterator<Item = (u32, &'a str, Option<&'a str>)>,
        is_game: impl Fn(&str) -> bool,
    ) -> usize {
        let processes: Vec<(u32, &str, Option<&str>)> = processes.into_iter().collect();
        let path_of: HashMap<u32, &str> = processes.iter().filter_map(|&(pid, _, path)| Some((pid, path?))).collect();
        let lower = |pids: HashSet<u32>| -> HashSet<String> {
            pids.iter().filter_map(|pid| path_of.get(pid)).map(|path| path.to_lowercase()).collect()
        };
        let with_window = lower(window_pids());
        let with_sound = lower(sounding_pids());
        let own_path = std::env::current_exe().ok().map(|p| p.to_string_lossy().to_lowercase());

        let mut count = 0;
        for (pid, name, path) in processes {
            let Some(path) = path else { continue };
            let path_lower = path.to_lowercase();
            let candidate = pid != std::process::id()
                && !self.changed.contains_key(&pid)
                && with_window.contains(&path_lower)
                && !with_sound.contains(&path_lower)
                && Some(&path_lower) != own_path.as_ref()
                && !LEFT_ALONE.contains(&name.to_lowercase().as_str())
                && !is_game(path);
            if candidate && let Some(changed) = relieve(pid) {
                self.changed.insert(pid, changed);
                count += 1;
            }
        }
        count
    }

    /// Puts every changed process back the way it was.
    pub fn restore(&mut self) {
        for (_, changed) in self.changed.drain() {
            unsafe {
                // Fails only for a process that has ended, which needs nothing.
                let _ = SetProcessInformation(
                    changed.handle,
                    ProcessPowerThrottling,
                    &changed.throttling as *const _ as *const _,
                    size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                );
                let priority = MEMORY_PRIORITY_INFORMATION { MemoryPriority: changed.memory_priority };
                let _ = SetProcessInformation(
                    changed.handle,
                    ProcessMemoryPriority,
                    &priority as *const _ as *const _,
                    size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
                );
                let _ = CloseHandle(changed.handle);
            }
        }
    }
}

impl Drop for Relief {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Efficiency mode and low memory priority for one process; `None` if it cannot be changed.
fn relieve(pid: u32) -> Option<Changed> {
    unsafe {
        let handle = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut priority = MEMORY_PRIORITY_INFORMATION::default();
        let mut throttling = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ..Default::default() };
        let read = GetProcessInformation(
            handle,
            ProcessMemoryPriority,
            &mut priority as *mut _ as *mut _,
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );
        // Older Windows cannot read the throttling state back; "Windows decides" is then the way back.
        if GetProcessInformation(
            handle,
            ProcessPowerThrottling,
            &mut throttling as *mut _ as *mut _,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_err()
        {
            throttling = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ..Default::default() };
        }
        if read.is_err() {
            let _ = CloseHandle(handle);
            return None;
        }
        let efficient = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        };
        let set = SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            &efficient as *const _ as *const _,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
        if set.is_err() {
            let _ = CloseHandle(handle);
            return None;
        }
        if priority.MemoryPriority.0 > MEMORY_PRIORITY_LOW.0 {
            let low = MEMORY_PRIORITY_INFORMATION { MemoryPriority: MEMORY_PRIORITY_LOW };
            let _ = SetProcessInformation(
                handle,
                ProcessMemoryPriority,
                &low as *const _ as *const _,
                size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            );
        }
        Some(Changed { handle, memory_priority: priority.MemoryPriority, throttling })
    }
}

unsafe extern "system" fn collect_window(hwnd: HWND, list: LPARAM) -> BOOL {
    unsafe {
        let pids = &mut *(list.0 as *mut HashSet<u32>);
        let tool_window = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        if IsWindowVisible(hwnd).as_bool() && !tool_window && GetWindowTextLengthW(hwnd) > 0 {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            pids.insert(pid);
        }
    }
    BOOL(1)
}

/// Processes with a visible, titled window: the apps the user opened.
fn window_pids() -> HashSet<u32> {
    let mut pids = HashSet::new();
    unsafe {
        let _ = EnumWindows(Some(collect_window), LPARAM(&mut pids as *mut _ as isize));
    }
    pids
}

/// Processes playing sound right now, on any output device.
fn sounding_pids() -> HashSet<u32> {
    let mut pids = HashSet::new();
    unsafe {
        // Already initialized on this thread is fine.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return pids;
        };
        let Ok(devices) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return pids };
        for d in 0..devices.GetCount().unwrap_or(0) {
            let Ok(device) = devices.Item(d) else { continue };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(sessions) = manager.GetSessionEnumerator() else { continue };
            for s in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(session) = sessions.GetSession(s) else { continue };
                if session.GetState().ok() != Some(AudioSessionStateActive) {
                    continue;
                }
                if let Ok(pid) = session.cast::<IAudioSessionControl2>().and_then(|c| c.GetProcessId()) {
                    pids.insert(pid);
                }
            }
        }
    }
    pids
}
