//! Which computers the app may change. Fan, BIOS, CPU and GPU settings have only been verified on
//! the boards in [`SUPPORTED_BOARDS`]. On every other computer the app only shows readings: the
//! write functions refuse to run, whatever the settings say, so it cannot harm hardware it does
//! not know.

use std::sync::OnceLock;

use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{PCWSTR, w};

/// Boards the app may control: board maker and board id as Windows reports them
/// (`BaseBoardManufacturer`, `BaseBoardProduct`), and the model they belong to.
pub const SUPPORTED_BOARDS: &[SupportedBoard] =
    &[SupportedBoard { manufacturer: "HP", board: "88D1", model: "OMEN 15-en1xxx (2021, AMD Ryzen 5000H, NVIDIA RTX 30)" }];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SupportedBoard {
    pub manufacturer: &'static str,
    pub board: &'static str,
    pub model: &'static str,
}

/// This computer as the firmware describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub manufacturer: String,
    pub board: String,
    /// Model name for messages, e.g. "OMEN Laptop 15-en1xxx".
    pub model: String,
}

impl DeviceInfo {
    /// Reads `HKLM\HARDWARE\DESCRIPTION\System\BIOS`, which Windows fills from the firmware at boot
    /// (no administrator rights needed). Missing values stay empty.
    pub fn read() -> Self {
        Self {
            manufacturer: bios_value(w!("BaseBoardManufacturer")),
            board: bios_value(w!("BaseBoardProduct")),
            model: bios_value(w!("SystemProductName")),
        }
    }

    pub fn supported(&self) -> bool {
        is_supported(&self.manufacturer, &self.board)
    }

    /// Name for messages: the model, or the board maker and id when the model is unknown.
    pub fn display_name(&self) -> String {
        let model = self.model.trim();
        if !model.is_empty() {
            return model.to_string();
        }
        format!("{} {}", self.manufacturer.trim(), self.board.trim()).trim().to_string()
    }
}

/// True when the board is in [`SUPPORTED_BOARDS`] (case and surrounding spaces ignored).
pub fn is_supported(manufacturer: &str, board: &str) -> bool {
    let (manufacturer, board) = (manufacturer.trim(), board.trim());
    SUPPORTED_BOARDS
        .iter()
        .any(|s| s.manufacturer.eq_ignore_ascii_case(manufacturer) && s.board.eq_ignore_ascii_case(board))
}

/// This computer, read once.
pub fn this() -> &'static DeviceInfo {
    static INFO: OnceLock<DeviceInfo> = OnceLock::new();
    INFO.get_or_init(DeviceInfo::read)
}

/// Set to any value, this environment variable keeps the app to readings even on a supported
/// computer (it can only turn control off, never on). Useful to see what other computers get.
pub const MONITOR_ONLY_ENV: &str = "SILENT_PERFORMANCE_MONITOR_ONLY";

/// True when the app may change this computer's fans, BIOS, CPU and GPU settings.
pub fn control_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| this().supported() && std::env::var_os(MONITOR_ONLY_ENV).is_none())
}

/// The error the write functions return on a computer that is not supported.
pub const NOT_SUPPORTED: &str = "this computer is not supported: settings are not changed";

fn bios_value(name: PCWSTR) -> String {
    let mut buffer = [0u16; 256];
    let mut size = (buffer.len() * 2) as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"HARDWARE\DESCRIPTION\System\BIOS"),
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if result.is_err() {
        return String::new();
    }
    let chars = (size as usize / 2).min(buffer.len());
    String::from_utf16_lossy(&buffer[..chars]).trim_end_matches('\0').trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_boards_are_supported() {
        assert!(is_supported("HP", "88D1"));
        assert!(is_supported(" hp ", "88d1"), "case and spaces do not matter");
        assert!(!is_supported("HP", "8A14"), "another OMEN board");
        assert!(!is_supported("HP", ""), "board unknown");
        assert!(!is_supported("", "88D1"), "maker unknown");
        assert!(!is_supported("LENOVO", "88D1"), "same id from another maker");
        assert!(!is_supported("Micro-Star International Co., Ltd.", "MS-7C02"));
    }

    #[test]
    fn names_the_device() {
        let device = DeviceInfo { manufacturer: "HP".into(), board: "88D1".into(), model: "OMEN Laptop 15-en1xxx".into() };
        assert_eq!(device.display_name(), "OMEN Laptop 15-en1xxx");
        let no_model = DeviceInfo { model: " ".into(), ..device };
        assert_eq!(no_model.display_name(), "HP 88D1");
        assert_eq!(DeviceInfo::default().display_name(), "");
    }

    #[test]
    fn reads_this_computer() {
        // Prints what this machine reports; run with `cargo test device -- --nocapture`.
        let device = DeviceInfo::read();
        println!("{device:?}, supported: {}", device.supported());
    }
}
