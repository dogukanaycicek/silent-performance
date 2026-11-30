//! Checks of the system around the app: other tuning software that changes the same settings, and
//! Windows settings that affect the overlay.

use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows::core::w;

/// Other software that changes fans, power limits or clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    pub name: &'static str,
    /// Program file names (lower case) that show it is running.
    pub programs: &'static [&'static str],
    /// What it changes, in the user's words.
    pub changes: &'static str,
}

pub const OMEN_GAMING_HUB: Tool = Tool {
    name: "OMEN Gaming Hub",
    programs: &["omencommandcenterbackground.exe", "omencap.exe"],
    changes: "fans and CPU limits",
};
pub const UXTU: Tool = Tool {
    name: "Universal x86 Tuning Utility",
    programs: &["universal x86 tuning utility.exe"],
    changes: "CPU limits",
};
pub const AFTERBURNER: Tool =
    Tool { name: "MSI Afterburner", programs: &["msiafterburner.exe"], changes: "GPU clocks" };
pub const OMENMON: Tool = Tool { name: "OmenMon", programs: &["omenmon.exe"], changes: "fans" };

pub const TOOLS: [Tool; 4] = [OMEN_GAMING_HUB, UXTU, AFTERBURNER, OMENMON];

/// The tools among the running programs (file names, any case), in the order of [`TOOLS`].
pub fn running_tools<'a>(programs: impl IntoIterator<Item = &'a str>) -> Vec<Tool> {
    let running: Vec<String> = programs.into_iter().map(str::to_lowercase).collect();
    TOOLS
        .iter()
        .filter(|tool| tool.programs.iter().any(|program| running.iter().any(|r| r == program)))
        .copied()
        .collect()
}

/// Whether multiplane overlay is turned off in Windows (`OverlayTestMode` = 5 under the DWM key).
/// Without it any window over a game, the overlay included, makes Windows compose every frame,
/// which costs FPS and adds a frame of input lag.
pub fn mpo_disabled() -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\Dwm"),
            w!("OverlayTestMode"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    result.is_ok() && value == 5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_running_tools_by_program_name() {
        let found = running_tools(["explorer.exe", "OmenCap.exe", "MSIAfterburner.exe", "RTSS.exe"]);
        assert_eq!(found, vec![OMEN_GAMING_HUB, AFTERBURNER]);
        assert!(running_tools(["brave.exe"]).is_empty());
    }
}
