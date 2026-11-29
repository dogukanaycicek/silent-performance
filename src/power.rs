//! Power source: charger or battery.

use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerSource {
    pub on_battery: bool,
    /// Battery charge in percent, if known.
    pub battery_percent: Option<u8>,
}

/// Current power source; `None` if Windows cannot tell.
pub fn power_source() -> Option<PowerSource> {
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) }.ok()?;
    let on_battery = match status.ACLineStatus {
        0 => true,
        1 => false,
        _ => return None,
    };
    let battery_percent = (status.BatteryLifePercent <= 100).then_some(status.BatteryLifePercent);
    Some(PowerSource { on_battery, battery_percent })
}
