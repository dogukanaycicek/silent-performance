//! CPU turbo and highest clock, set through the Windows power plan ("processor performance boost
//! mode" and "maximum processor frequency"), and the CPU's own clock range as Windows recorded it
//! at boot.
//!
//! The plan is changed only while a profile asks for something other than the CPU's own behaviour.
//! The values found before are saved to a file first and put back when a profile no longer needs
//! the change, when the app ends, by the watchdog after a crash, or at the next start.

use std::path::PathBuf;
use std::sync::OnceLock;

use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
use windows::Win32::System::EventLog::{
    EVT_HANDLE, EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection, EvtRender, EvtRenderEventXml,
};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex, PowerSetActiveScheme, PowerWriteACValueIndex,
    PowerWriteDCValueIndex,
};
use windows::core::{GUID, HSTRING};

use crate::log;

/// Power plan subgroup "Processor power management" and its two settings used here.
const SUBGROUP_PROCESSOR: GUID = GUID::from_u128(0x54533251_82be_4824_96c1_47b60b740d00);
const BOOST_MODE: GUID = GUID::from_u128(0xbe337238_0d82_4146_a960_4f3749d470c7);
const MAX_FREQUENCY: GUID = GUID::from_u128(0x75b0ae3f_bce0_45a7_8c89_c9611c25e100);

/// Boost mode values: off, and "aggressive" (Windows' usual value), used to turn turbo on when it
/// was off before.
const BOOST_OFF: u32 = 0;
const BOOST_AGGRESSIVE: u32 = 2;

/// File in the app's local folder with the plan values found before the app changed them.
const SAVED_FILE: &str = "cpu-clock-before";

/// The CPU's base clock and highest clock in MHz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockRange {
    pub base_mhz: u32,
    pub max_mhz: u32,
}

impl ClockRange {
    /// Lowest highest-clock setting offered: one step above the base clock (the base clock
    /// itself is what turning turbo off gives).
    pub fn lowest_setting_mhz(&self) -> u32 {
        self.base_mhz / 100 * 100 + 100
    }

    /// The CPU's highest clock rounded down to a step; a setting at or above it means no limit.
    pub fn top_setting_mhz(&self) -> u32 {
        (self.max_mhz / 100 * 100).max(self.lowest_setting_mhz())
    }
}

/// What a profile asks of the CPU clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockSetting {
    pub turbo: bool,
    /// Highest clock while turbo is on, MHz; `None` leaves it to the CPU.
    pub max_mhz: Option<u32>,
}

impl ClockSetting {
    /// The CPU's own behaviour: turbo on, no clock limit.
    pub const STOCK: Self = Self { turbo: true, max_mhz: None };

    /// A profile's turbo switch and highest clock (0 = no limit), fitted to the CPU's range. Without
    /// a known range only the turbo switch applies.
    pub fn from_profile(turbo: bool, max_mhz: u32, range: Option<ClockRange>) -> Self {
        let max_mhz = match range {
            Some(r) if turbo && max_mhz != 0 && max_mhz < r.top_setting_mhz() => Some(max_mhz.max(r.lowest_setting_mhz())),
            _ => None,
        };
        Self { turbo, max_mhz }
    }
}

/// The CPU's clock range as it reported it to Windows at boot: the "Kernel-Processor-Power"
/// event 55 in the System log gives each processor's nominal (base) frequency and its highest
/// performance in percent of it. Read once; `None` when the event is not there.
pub fn clock_range() -> Option<ClockRange> {
    static RANGE: OnceLock<Option<ClockRange>> = OnceLock::new();
    *RANGE.get_or_init(|| {
        let range = read_clock_range();
        match range {
            Some(r) => log::write(format!("CPU clock range reported by the CPU: base {} MHz, highest {} MHz", r.base_mhz, r.max_mhz)),
            None => log::write("CPU clock range not found in the event log"),
        }
        range
    })
}

fn read_clock_range() -> Option<ClockRange> {
    const QUERY: &str = "*[System[Provider[@Name='Microsoft-Windows-Kernel-Processor-Power'] and EventID=55]]";
    // The newest events first: one per processor and boot. Cores can differ in their highest
    // performance, so the best one counts.
    const MAX_EVENTS: usize = 64;
    let mut best: Option<ClockRange> = None;
    unsafe {
        let flags = EvtQueryChannelPath.0 | EvtQueryReverseDirection.0;
        let results = EvtQuery(None, &HSTRING::from("System"), &HSTRING::from(QUERY), flags).ok()?;
        let mut read = 0;
        while read < MAX_EVENTS {
            let mut events = [0isize; 16];
            let mut returned = 0u32;
            if EvtNext(results, &mut events, 0, 0, &mut returned).is_err() || returned == 0 {
                break;
            }
            for &event in &events[..returned as usize] {
                let event = EVT_HANDLE(event);
                if let Some(range) = render_xml(event).as_deref().and_then(parse_event)
                    && best.is_none_or(|b| range.max_mhz > b.max_mhz)
                {
                    best = Some(range);
                }
                let _ = EvtClose(event);
            }
            read += returned as usize;
        }
        let _ = EvtClose(results);
    }
    best
}

unsafe fn render_xml(event: EVT_HANDLE) -> Option<String> {
    let mut used = 0u32;
    let mut count = 0u32;
    // The first call only asks for the size.
    let _ = unsafe { EvtRender(None, event, EvtRenderEventXml.0, 0, None, &mut used, &mut count) };
    if used == 0 {
        return None;
    }
    let mut buffer = vec![0u16; (used as usize).div_ceil(2)];
    unsafe { EvtRender(None, event, EvtRenderEventXml.0, used, Some(buffer.as_mut_ptr().cast()), &mut used, &mut count) }.ok()?;
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16(&buffer[..len]).ok()
}

fn parse_event(xml: &str) -> Option<ClockRange> {
    let base_mhz = data_value(xml, "NominalFrequency")?;
    let percent = data_value(xml, "MaximumPerformancePercent")?;
    (base_mhz > 0 && percent >= 100).then_some(ClockRange { base_mhz, max_mhz: base_mhz * percent / 100 })
}

/// The number in `<Data Name='name'>…</Data>`.
fn data_value(xml: &str, name: &str) -> Option<u32> {
    let start = xml.find(&format!("Name='{name}'")).or_else(|| xml.find(&format!("Name=\"{name}\"")))?;
    let rest = &xml[start..];
    let value = &rest[rest.find('>')? + 1..];
    value[..value.find('<')?].trim().parse().ok()
}

/// Boost mode and highest frequency of one plan, on the charger (AC) and on battery (DC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlanValues {
    ac_boost: u32,
    dc_boost: u32,
    ac_max_mhz: u32,
    dc_max_mhz: u32,
}

impl PlanValues {
    /// The values that give `setting`, starting from the plan's own values.
    fn with(self, setting: ClockSetting) -> Self {
        let on = |before: u32| if before == BOOST_OFF { BOOST_AGGRESSIVE } else { before };
        let (ac_boost, dc_boost) = if setting.turbo { (on(self.ac_boost), on(self.dc_boost)) } else { (BOOST_OFF, BOOST_OFF) };
        let (ac_max_mhz, dc_max_mhz) = match setting.max_mhz {
            Some(mhz) if setting.turbo => (mhz, mhz),
            _ => (self.ac_max_mhz, self.dc_max_mhz),
        };
        Self { ac_boost, dc_boost, ac_max_mhz, dc_max_mhz }
    }

    fn to_line(self, scheme: &GUID) -> String {
        format!("{:032x} {} {} {} {}", scheme.to_u128(), self.ac_boost, self.dc_boost, self.ac_max_mhz, self.dc_max_mhz)
    }

    fn from_line(line: &str) -> Option<(GUID, Self)> {
        let mut parts = line.split_whitespace();
        let scheme = GUID::from_u128(u128::from_str_radix(parts.next()?, 16).ok()?);
        let mut number = || parts.next()?.parse::<u32>().ok();
        let values = Self { ac_boost: number()?, dc_boost: number()?, ac_max_mhz: number()?, dc_max_mhz: number()? };
        Some((scheme, values))
    }
}

fn saved_file() -> Option<PathBuf> {
    crate::paths::local_dir().map(|d| d.join(SAVED_FILE))
}

fn load_saved() -> Vec<(GUID, PlanValues)> {
    let Some(text) = saved_file().and_then(|p| std::fs::read_to_string(p).ok()) else { return Vec::new() };
    text.lines().filter_map(PlanValues::from_line).collect()
}

fn store_saved(saved: &[(GUID, PlanValues)]) -> Result<(), String> {
    let path = saved_file().ok_or("no local folder")?;
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
    let text: String = saved.iter().map(|(scheme, values)| values.to_line(scheme) + "\n").collect();
    std::fs::write(&path, text).map_err(|e| format!("could not save the plan's values: {e}"))
}

fn active_scheme() -> Result<GUID, String> {
    unsafe {
        let mut pointer: *mut GUID = std::ptr::null_mut();
        let error = PowerGetActiveScheme(None, &mut pointer);
        if error != ERROR_SUCCESS || pointer.is_null() {
            return Err(format!("could not read the active power plan (error {})", error.0));
        }
        let scheme = *pointer;
        let _ = LocalFree(Some(HLOCAL(pointer.cast())));
        Ok(scheme)
    }
}

fn read_setting(scheme: &GUID, setting: &GUID) -> Result<(u32, u32), String> {
    let (mut ac, mut dc) = (0u32, 0u32);
    let (scheme, subgroup, setting) = (std::ptr::from_ref(scheme), std::ptr::from_ref(&SUBGROUP_PROCESSOR), std::ptr::from_ref(setting));
    let ac_error = unsafe { PowerReadACValueIndex(None, Some(scheme), Some(subgroup), Some(setting), &mut ac) };
    let dc_error = unsafe { PowerReadDCValueIndex(None, Some(scheme), Some(subgroup), Some(setting), &mut dc) };
    if ac_error != ERROR_SUCCESS || dc_error != 0 {
        return Err(format!("could not read the power plan (errors {}, {dc_error})", ac_error.0));
    }
    Ok((ac, dc))
}

fn write_setting(scheme: &GUID, setting: &GUID, ac: u32, dc: u32) -> Result<(), String> {
    let (subgroup, setting) = (std::ptr::from_ref(&SUBGROUP_PROCESSOR), std::ptr::from_ref(setting));
    let ac_error = unsafe { PowerWriteACValueIndex(None, scheme, Some(subgroup), Some(setting), ac) };
    let dc_error = unsafe { PowerWriteDCValueIndex(None, scheme, Some(subgroup), Some(setting), dc) };
    if ac_error != ERROR_SUCCESS || dc_error != 0 {
        return Err(format!("could not change the power plan (errors {}, {dc_error})", ac_error.0));
    }
    Ok(())
}

fn read_plan(scheme: &GUID) -> Result<PlanValues, String> {
    let (ac_boost, dc_boost) = read_setting(scheme, &BOOST_MODE)?;
    let (ac_max_mhz, dc_max_mhz) = read_setting(scheme, &MAX_FREQUENCY)?;
    Ok(PlanValues { ac_boost, dc_boost, ac_max_mhz, dc_max_mhz })
}

/// Writes `values` to `scheme`; the active plan is activated again so Windows uses them at once.
fn write_plan(scheme: &GUID, values: PlanValues, active: &GUID) -> Result<(), String> {
    write_setting(scheme, &BOOST_MODE, values.ac_boost, values.dc_boost)?;
    write_setting(scheme, &MAX_FREQUENCY, values.ac_max_mhz, values.dc_max_mhz)?;
    if scheme == active {
        let error = unsafe { PowerSetActiveScheme(None, Some(std::ptr::from_ref(active))) };
        if error != ERROR_SUCCESS {
            return Err(format!("could not activate the power plan again (error {})", error.0));
        }
    }
    Ok(())
}

/// Sets `setting` on the active power plan. For the CPU's own behaviour the values found before
/// are put back instead (nothing is written if the app never changed them). Refused on a computer
/// that is not supported; [`restore`] still runs there, since it only undoes the app's own change.
pub fn apply(setting: ClockSetting) -> Result<(), String> {
    if setting == ClockSetting::STOCK {
        return restore();
    }
    if !crate::device::control_supported() {
        return Err(crate::device::NOT_SUPPORTED.into());
    }
    let scheme = active_scheme()?;
    let mut saved = load_saved();
    let before = match saved.iter().find(|(s, _)| *s == scheme) {
        Some(&(_, values)) => values,
        None => {
            let values = read_plan(&scheme)?;
            saved.push((scheme, values));
            // Saved before anything is changed, so a crash cannot lose them.
            store_saved(&saved)?;
            values
        }
    };
    let wanted = before.with(setting);
    if read_plan(&scheme)? != wanted {
        write_plan(&scheme, wanted, &scheme)?;
    }
    Ok(())
}

/// True when the active plan no longer gives `setting` (another plan was chosen, or another
/// program changed it).
pub fn drifted(setting: ClockSetting) -> bool {
    if setting == ClockSetting::STOCK {
        return false;
    }
    let Ok(scheme) = active_scheme() else { return false };
    let Ok(now) = read_plan(&scheme) else { return false };
    match load_saved().iter().find(|(s, _)| *s == scheme) {
        Some(&(_, before)) => now != before.with(setting),
        None => true,
    }
}

/// Puts back the plan values found before the app changed them, if it did.
pub fn restore() -> Result<(), String> {
    let saved = load_saved();
    if saved.is_empty() {
        return Ok(());
    }
    let active = active_scheme().unwrap_or_default();
    for (scheme, values) in &saved {
        write_plan(scheme, *values, &active)?;
    }
    if let Some(path) = saved_file() {
        let _ = std::fs::remove_file(path);
    }
    log::write("CPU turbo and highest clock back to the power plan's own values");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANGE: ClockRange = ClockRange { base_mhz: 3201, max_mhz: 4449 };

    #[test]
    fn reads_the_range_from_the_event() {
        let xml = "<Event><EventData><Data Name='NominalFrequency'>3201</Data>\
            <Data Name='MaximumPerformancePercent'>139</Data></EventData></Event>";
        assert_eq!(parse_event(xml), Some(RANGE));
        assert_eq!(parse_event(&xml.replace('\'', "\"")), Some(RANGE));
        assert_eq!(parse_event("<Event/>"), None);
    }

    #[test]
    fn settings_fit_the_cpu_range() {
        assert_eq!(RANGE.lowest_setting_mhz(), 3300);
        assert_eq!(RANGE.top_setting_mhz(), 4400);
        let setting = |turbo, mhz| ClockSetting::from_profile(turbo, mhz, Some(RANGE));
        assert_eq!(setting(true, 0), ClockSetting::STOCK);
        assert_eq!(setting(true, 4400), ClockSetting::STOCK, "the top means no limit");
        assert_eq!(setting(true, 3600).max_mhz, Some(3600));
        assert_eq!(setting(true, 2000).max_mhz, Some(3300), "not below the lowest setting");
        assert_eq!(setting(false, 3600), ClockSetting { turbo: false, max_mhz: None });
        assert_eq!(ClockSetting::from_profile(true, 3600, None), ClockSetting::STOCK, "no range known");
    }

    #[test]
    fn plan_values_for_a_setting() {
        let before = PlanValues { ac_boost: 2, dc_boost: 2, ac_max_mhz: 0, dc_max_mhz: 3500 };
        assert_eq!(before.with(ClockSetting::STOCK), before);
        let off = before.with(ClockSetting { turbo: false, max_mhz: None });
        assert_eq!((off.ac_boost, off.dc_boost, off.ac_max_mhz, off.dc_max_mhz), (0, 0, 0, 3500));
        let capped = before.with(ClockSetting { turbo: true, max_mhz: Some(3600) });
        assert_eq!((capped.ac_boost, capped.ac_max_mhz, capped.dc_max_mhz), (2, 3600, 3600));
        let was_off = PlanValues { ac_boost: 0, ..before }.with(ClockSetting::STOCK);
        assert_eq!(was_off.ac_boost, BOOST_AGGRESSIVE, "turbo on when the plan had it off");
    }

    /// Changes this PC's active power plan for a moment and puts it back:
    /// `cargo test --lib -- --ignored changes_and_restores_the_active_plan`.
    #[test]
    #[ignore]
    fn changes_and_restores_the_active_plan() {
        let scheme = active_scheme().unwrap();
        let before = read_plan(&scheme).unwrap();
        apply(ClockSetting { turbo: true, max_mhz: Some(3600) }).unwrap();
        let capped = read_plan(&scheme).unwrap();
        assert_eq!((capped.ac_max_mhz, capped.dc_max_mhz), (3600, 3600));
        assert!(!drifted(ClockSetting { turbo: true, max_mhz: Some(3600) }));
        apply(ClockSetting { turbo: false, max_mhz: None }).unwrap();
        let off = read_plan(&scheme).unwrap();
        assert_eq!((off.ac_boost, off.dc_boost, off.ac_max_mhz, off.dc_max_mhz), (0, 0, before.ac_max_mhz, before.dc_max_mhz));
        assert!(drifted(ClockSetting { turbo: true, max_mhz: Some(3600) }));
        apply(ClockSetting::STOCK).unwrap();
        assert_eq!(read_plan(&scheme).unwrap(), before);
        assert!(load_saved().is_empty());
    }

    #[test]
    fn saved_line_round_trips() {
        let scheme = GUID::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e);
        let values = PlanValues { ac_boost: 2, dc_boost: 3, ac_max_mhz: 0, dc_max_mhz: 3500 };
        assert_eq!(PlanValues::from_line(&values.to_line(&scheme)), Some((scheme, values)));
        assert_eq!(PlanValues::from_line("garbage"), None);
    }
}
