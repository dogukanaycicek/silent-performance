//! AMD Ryzen power controller (SMU) access through PawnIO's RyzenSMU module.
//! Supports Cezanne (Ryzen 5000 mobile, e.g. the 5800H) only, which is what has been verified.
//!
//! - Temperature: the Tctl register (SMN 0x59800), the value HWiNFO and LibreHardwareMonitor show.
//! - Power and limits: the SMU power table (version 0x400005 on Cezanne).
//! - Setting limits: the MP1 mailbox, with the same messages RyzenAdj and UXTU send.

use std::thread;
use std::time::Duration;

use crate::pawnio::{Module, PciGuard};

const RYZEN_SMU_MODULE: &[u8] = include_bytes!("../third_party/pawnio-modules/RyzenSMU.bin");

const CODENAME_CEZANNE: u64 = 13;
const PM_TABLE_VERSION_CEZANNE: u64 = 0x0040_0005;
const PM_TABLE_BYTES: usize = 0x944;

const SMN_THM_TCON_CUR_TMP: u64 = 0x0005_9800;

const MP1_MSG: u64 = 0x03B1_0528;
const MP1_RSP: u64 = 0x03B1_0564;
const MP1_ARG0: u64 = 0x03B1_0998;
const MSG_SET_STAPM_LIMIT: u32 = 0x14;
const MSG_SET_FAST_LIMIT: u32 = 0x15;
const MSG_SET_SLOW_LIMIT: u32 = 0x16;
const MSG_SET_TCTL_LIMIT: u32 = 0x19;
const SMU_OK: u64 = 0x01;

/// One read of the SMU power table. Watts and °C.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PowerTable {
    pub stapm_limit_w: f32,
    pub stapm_w: f32,
    pub fast_limit_w: f32,
    pub fast_w: f32,
    pub slow_limit_w: f32,
    pub slow_w: f32,
    pub tctl_limit_c: f32,
    pub socket_w: f32,
}

pub struct RyzenSmu {
    module: Module,
}

impl RyzenSmu {
    pub fn open() -> Result<Self, String> {
        let module = Module::load(RYZEN_SMU_MODULE)?;
        let code = module.execute("ioctl_get_code_name", &[], 1)?[0];
        if code != CODENAME_CEZANNE {
            return Err(format!("CPU family not supported yet (code name {code})"));
        }
        let table = module.execute("ioctl_resolve_pm_table", &[], 2)?;
        if table[0] != PM_TABLE_VERSION_CEZANNE {
            return Err(format!("unknown power table version 0x{:X}", table[0]));
        }
        Ok(Self { module })
    }

    /// CPU temperature (Tctl) in °C.
    pub fn tctl_c(&self) -> Option<f32> {
        let raw = self.module.execute("ioctl_read_smu_register", &[SMN_THM_TCON_CUR_TMP], 1).ok()?[0];
        let mut celsius = (raw >> 21) as f32 * 0.125;
        // Range select bit (19), or both bits 17:16: the reading carries a -49 °C offset.
        if (raw >> 19) & 1 == 1 || (raw >> 16) & 3 == 3 {
            celsius -= 49.0;
        }
        (1.0..130.0).contains(&celsius).then_some(celsius)
    }

    /// Refreshes and reads the power table. The SMU is sometimes briefly busy, so it retries.
    pub fn power_table(&self) -> Option<PowerTable> {
        let updated = (0..3).any(|attempt| {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(20));
            }
            self.module.execute("ioctl_update_pm_table", &[], 0).is_ok()
        });
        if !updated {
            return None;
        }
        let qwords = PM_TABLE_BYTES.div_ceil(8);
        let raw = self.module.execute("ioctl_read_pm_table", &[], qwords).ok()?;
        let bytes: Vec<u8> = raw.iter().flat_map(|q| q.to_le_bytes()).collect();
        let f = |offset: usize| f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        Some(PowerTable {
            stapm_limit_w: f(0x00),
            stapm_w: f(0x04),
            fast_limit_w: f(0x08),
            fast_w: f(0x0C),
            slow_limit_w: f(0x10),
            slow_w: f(0x14),
            tctl_limit_c: f(0x40),
            socket_w: f(0x98),
        })
    }

    fn read_register(&self, address: u64) -> Result<u64, String> {
        Ok(self.module.execute("ioctl_read_smu_register", &[address], 1)?[0])
    }

    fn write_register(&self, address: u64, value: u64) -> Result<(), String> {
        self.module.execute("ioctl_write_smu_register", &[address, value], 0).map(|_| ())
    }

    /// Sends one message to the MP1 mailbox and waits for the answer. The PCI lock is held for
    /// the whole exchange so no other tool can interleave. Refused on a computer that is not
    /// supported: every limit the app sets goes through here.
    fn mp1_command(&self, message: u32, argument: u32) -> Result<(), String> {
        if !crate::device::control_supported() {
            return Err(crate::device::NOT_SUPPORTED.into());
        }
        let _guard = PciGuard::acquire()?;
        let wait_response = || -> Result<u64, String> {
            for _ in 0..8192 {
                let response = self.read_register(MP1_RSP)?;
                if response != 0 {
                    return Ok(response);
                }
            }
            Err("SMU did not answer".into())
        };
        wait_response()?;
        self.write_register(MP1_RSP, 0)?;
        self.write_register(MP1_ARG0, argument as u64)?;
        for i in 1..6 {
            self.write_register(MP1_ARG0 + 4 * i, 0)?;
        }
        self.write_register(MP1_MSG, message as u64)?;
        match wait_response()? {
            SMU_OK => Ok(()),
            0xFC => Err("SMU busy".into()),
            0xFD => Err("SMU rejected the command".into()),
            0xFE => Err("SMU does not know the command".into()),
            other => Err(format!("SMU answered 0x{other:X}")),
        }
    }

    /// Sustained, short-term and medium-term power limit in watts (all set to the same value).
    pub fn set_power_limit(&self, watts: u32) -> Result<(), String> {
        let milliwatts = watts * 1000;
        self.mp1_command(MSG_SET_STAPM_LIMIT, milliwatts)?;
        self.mp1_command(MSG_SET_FAST_LIMIT, milliwatts)?;
        self.mp1_command(MSG_SET_SLOW_LIMIT, milliwatts)
    }

    /// Temperature limit in °C: the CPU slows down to stay at or below it.
    pub fn set_temperature_limit(&self, celsius: u32) -> Result<(), String> {
        self.mp1_command(MSG_SET_TCTL_LIMIT, celsius)
    }
}
