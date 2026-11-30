//! Is the NVIDIA GPU asleep? On hybrid laptops the GPU powers down (D3) when nothing uses it,
//! but every NVML query wakes it up again. Windows' device manager keeps the last power state of
//! each device, and reading that does not touch the GPU, so it is checked before any NVML call.

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_PRESENT, GUID_DEVCLASS_DISPLAY, SP_DEVINFO_DATA, SPDRP_HARDWAREID, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDevicePropertyW, SetupDiGetDeviceRegistryPropertyW,
};
use windows::Win32::Devices::Properties::{DEVPKEY_Device_PowerData, DEVPROPTYPE};
use windows::core::PCWSTR;

/// DEVICE_POWER_STATE value of a fully powered device.
const POWER_DEVICE_D0: i32 = 1;
/// Byte offset of `PD_MostRecentPowerState` inside CM_POWER_DATA (after the 4-byte size field).
const MOST_RECENT_STATE_OFFSET: usize = 4;

/// `Some(true)` when the NVIDIA GPU is powered down, `Some(false)` when it is on,
/// `None` when it cannot be told (no NVIDIA GPU, or the property is missing).
pub fn nvidia_gpu_asleep() -> Option<bool> {
    unsafe {
        let devices = SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_DISPLAY), PCWSTR::null(), None, DIGCF_PRESENT).ok()?;
        let mut result = None;
        for index in 0.. {
            let mut info = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInfo(devices, index, &mut info).is_err() {
                break;
            }
            let mut ids = [0u8; 1024];
            if SetupDiGetDeviceRegistryPropertyW(devices, &info, SPDRP_HARDWAREID, None, Some(&mut ids), None).is_err() {
                continue;
            }
            let ids: Vec<u16> = ids.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            if !String::from_utf16_lossy(&ids).to_ascii_uppercase().contains("VEN_10DE") {
                continue;
            }
            let mut data = [0u8; 64];
            let mut kind = DEVPROPTYPE::default();
            if SetupDiGetDevicePropertyW(devices, &info, &DEVPKEY_Device_PowerData, &mut kind, Some(&mut data), None, 0).is_ok() {
                let state = i32::from_le_bytes(data[MOST_RECENT_STATE_OFFSET..MOST_RECENT_STATE_OFFSET + 4].try_into().unwrap());
                result = Some(state != POWER_DEVICE_D0);
            }
            break;
        }
        let _ = SetupDiDestroyDeviceInfoList(devices);
        result
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_power_state() {
        // Prints the state on this machine; run with `cargo test gpu_power -- --nocapture`.
        println!("NVIDIA GPU asleep: {:?}", super::nvidia_gpu_asleep());
    }
}
