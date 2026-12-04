//! HP OMEN BIOS access through the `hpqBIntM` WMI class in `ROOT\WMI`.
//!
//! Every call builds an `hpqBDataIn` object ("SECU" signature, command, command type and payload),
//! passes it to one of the `hpqBIOSInt*` methods and reads back the return code and data bytes.
//! The methods differ only in the size of the returned data (0, 4, 128, 1024 or 4096 bytes).
//! Administrator rights are required; without them WMI answers "access denied".

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoSetProxyBlanket, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VT_ARRAY, VT_BSTR, VT_I4, VT_UI1, VT_UNKNOWN, VariantClear,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE, WbemLocator,
};
use windows::core::{BSTR, Error, IUnknown, Interface, PCWSTR, Result, w};

const SIGNATURE: [u8; 4] = *b"SECU";
const COMMAND_DEFAULT: i32 = 0x20008;

const CMD_FAN_SPEED: u32 = 0x11;
const CMD_THERMAL_MODE_SET: u32 = 0x1A;
const CMD_GPU_MODES_GET: u32 = 0x21;
const CMD_GPU_MODES_SET: u32 = 0x22;
const CMD_MAX_FAN_SET: u32 = 0x27;
const CMD_FAN_LEVEL_SET: u32 = 0x2E;

/// Commands that only read: fan count, fan speed, GPU modes, temperature, max fan state, system
/// design data and fan levels. On a computer that is not supported only these are sent.
const READ_COMMANDS: [u32; 7] = [0x10, CMD_FAN_SPEED, CMD_GPU_MODES_GET, 0x23, 0x26, 0x28, 0x2D];

/// Thermal policy v1 mode values (board 88D1 reports policy version 1).
pub const THERMAL_MODE_BALANCED: u8 = 0x30;
pub const THERMAL_MODE_PERFORMANCE: u8 = 0x31;
pub const THERMAL_MODE_COOL: u8 = 0x50;

/// Lowest fan level the app ever sends (×100 rpm). Level 0 stops the fans on this BIOS, it is not "automatic".
pub const MIN_FAN_LEVEL: u8 = 15;
/// Highest fan level the hardware reaches (×100 rpm).
pub const MAX_FAN_LEVEL: u8 = 59;

pub struct BiosResponse {
    pub return_code: i32,
    pub data: Vec<u8>,
}

pub struct HpBios {
    services: IWbemServices,
    instance_path: BSTR,
    bios_class: IWbemClassObject,
    data_in_class: IWbemClassObject,
}

fn fail(message: &str) -> Error {
    Error::new(E_FAIL, message)
}

impl HpBios {
    /// Connects to `ROOT\WMI` and finds the BIOS interface. COM must already be initialized on this thread.
    pub fn connect() -> Result<Self> {
        unsafe {
            let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
            let services = locator.ConnectServer(
                &BSTR::from("ROOT\\WMI"),
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )?;
            // 10 = RPC_C_AUTHN_WINNT, 0 = RPC_C_AUTHZ_NONE
            CoSetProxyBlanket(
                &services,
                10,
                0,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )?;

            let enumerator = services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT * FROM hpqBIntM"),
                WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0),
                None,
            )?;
            let mut objects = [None];
            let mut returned = 0u32;
            enumerator.Next(-1, &mut objects, &mut returned).ok()?;
            let instance = objects[0]
                .take()
                .filter(|_| returned == 1)
                .ok_or_else(|| fail("hpqBIntM instance not found"))?;
            let instance_path = get_bstr(&instance, w!("__RELPATH"))?;

            let mut bios_class = None;
            services.GetObject(&BSTR::from("hpqBIntM"), WBEM_GENERIC_FLAG_TYPE(0), None, Some(&mut bios_class), None)?;
            let mut data_in_class = None;
            services.GetObject(&BSTR::from("hpqBDataIn"), WBEM_GENERIC_FLAG_TYPE(0), None, Some(&mut data_in_class), None)?;

            Ok(Self {
                services,
                instance_path,
                bios_class: bios_class.ok_or_else(|| fail("hpqBIntM class not found"))?,
                data_in_class: data_in_class.ok_or_else(|| fail("hpqBDataIn class not found"))?,
            })
        }
    }

    /// Sends one BIOS command. `out_size` selects the method (0, 4, 128, 1024 or 4096). On a
    /// computer that is not supported, only commands that read are sent.
    pub fn call(&self, command_type: u32, input: &[u8], out_size: u32) -> Result<BiosResponse> {
        if !READ_COMMANDS.contains(&command_type) && !crate::device::control_supported() {
            return Err(fail(crate::device::NOT_SUPPORTED));
        }
        let method = match out_size {
            0 | 4 | 128 | 1024 | 4096 => BSTR::from(format!("hpqBIOSInt{out_size}")),
            _ => return Err(fail("unsupported BIOS output size")),
        };
        unsafe {
            let data_in = self.data_in_class.SpawnInstance(0)?;
            put(&data_in, w!("Sign"), variant_bytes(&SIGNATURE)?)?;
            put(&data_in, w!("Command"), variant_i32(COMMAND_DEFAULT))?;
            put(&data_in, w!("CommandType"), variant_i32(command_type as i32))?;
            put(&data_in, w!("Size"), variant_i32(input.len() as i32))?;
            put(&data_in, w!("hpqBData"), variant_bytes(input)?)?;

            let mut in_signature = None;
            let mut out_signature = None;
            self.bios_class
                .GetMethod(PCWSTR(method.as_ptr()), 0, &mut in_signature, &mut out_signature)?;
            let in_params = in_signature
                .ok_or_else(|| fail("BIOS method has no input signature"))?
                .SpawnInstance(0)?;
            put(&in_params, w!("InData"), variant_object(&data_in)?)?;

            let mut out_params = None;
            self.services.ExecMethod(
                &self.instance_path,
                &method,
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                &in_params,
                Some(&mut out_params),
                None,
            )?;
            let out_params = out_params.ok_or_else(|| fail("BIOS method returned nothing"))?;
            let out_data = get_object(&out_params, w!("OutData"))?;
            let return_code = get_i32(&out_data, w!("rwReturnCode"))?;
            let data = if out_size > 0 { get_bytes(&out_data, w!("Data"))? } else { Vec::new() };
            Ok(BiosResponse { return_code, data })
        }
    }

    fn call_checked(&self, command_type: u32, input: &[u8], out_size: u32) -> Result<Vec<u8>> {
        let response = self.call(command_type, input, out_size)?;
        if response.return_code != 0 {
            return Err(fail(&format!(
                "BIOS command 0x{command_type:02X} returned {}",
                response.return_code
            )));
        }
        Ok(response.data)
    }

    /// Current fan speed in rpm (fan 0 = CPU side, fan 1 = GPU side).
    pub fn fan_rpm(&self, fan: u8) -> Result<u32> {
        let data = self.call_checked(CMD_FAN_SPEED, &[fan], 4)?;
        if data.len() < 4 {
            return Err(fail("short fan speed answer"));
        }
        Ok(((data[2] as u32) << 8) | data[3] as u32)
    }

    /// Holds both fans at a fixed level (×100 rpm). The BIOS reverts to automatic about two minutes
    /// after the last call, so the caller must repeat it. Values are clamped and never 0.
    pub fn set_fan_levels(&self, cpu: u8, gpu: u8) -> Result<()> {
        let cpu = cpu.clamp(MIN_FAN_LEVEL, MAX_FAN_LEVEL);
        let gpu = gpu.clamp(MIN_FAN_LEVEL, MAX_FAN_LEVEL);
        self.call_checked(CMD_FAN_LEVEL_SET, &[cpu, gpu], 0).map(|_| ())
    }

    /// Full speed on/off. Switching it off returns to the previous state: a manual level stays
    /// manual (it does not clear it), automatic stays automatic.
    pub fn set_max_fan(&self, on: bool) -> Result<()> {
        self.call_checked(CMD_MAX_FAN_SET, &[on as u8, 0, 0, 0], 0).map(|_| ())
    }

    /// Level 0xFF clears any manual fan level and the BIOS takes the fans back at once
    /// (verified on board 88D1: settled within about 3 s). Same call as OmenMon's "Auto".
    pub fn clear_fan_levels(&self) -> Result<()> {
        self.call_checked(CMD_FAN_LEVEL_SET, &[0xFF, 0xFF, 0, 0], 0).map(|_| ())
    }

    /// Hands the fans back to BIOS automatic control right away: full speed off, levels cleared.
    pub fn restore_automatic(&self) -> Result<()> {
        self.set_max_fan(false)?;
        self.clear_fan_levels()
    }

    /// Switches the BIOS thermal mode (Balanced / Performance / Cool), like OMEN Gaming Hub does.
    pub fn set_thermal_mode(&self, mode: u8) -> Result<()> {
        self.call_checked(CMD_THERMAL_MODE_SET, &[0xFF, mode], 0).map(|_| ())
    }

    /// GPU power settings: [custom TGP, Dynamic Boost, D-state, slowdown temperature °C].
    pub fn gpu_modes(&self) -> Result<[u8; 4]> {
        let data = self.call_checked(CMD_GPU_MODES_GET, &[0, 0, 0, 0], 4)?;
        data.get(..4)
            .and_then(|d| d.try_into().ok())
            .ok_or_else(|| fail("short GPU mode answer"))
    }

    /// Dynamic Boost lets the GPU take up to 100 W instead of 80 W (verified on 88D1).
    pub fn set_gpu_boost(&self, on: bool) -> Result<()> {
        let mut modes = self.gpu_modes()?;
        if (modes[1] != 0) == on {
            return Ok(());
        }
        modes[1] = on as u8;
        self.call_checked(CMD_GPU_MODES_SET, &modes, 0).map(|_| ())
    }
}

unsafe fn put(object: &IWbemClassObject, name: PCWSTR, mut value: VARIANT) -> Result<()> {
    let result = unsafe { object.Put(name, 0, &value, 0) };
    unsafe {
        let _ = VariantClear(&mut value);
    }
    result
}

unsafe fn get_raw(object: &IWbemClassObject, name: PCWSTR) -> Result<VARIANT> {
    let mut value = VARIANT::default();
    unsafe { object.Get(name, 0, &mut value, None, None)? };
    Ok(value)
}

fn variant_type(value: &VARIANT) -> u16 {
    unsafe { value.Anonymous.Anonymous.vt.0 }
}

unsafe fn variant_i32(number: i32) -> VARIANT {
    let mut value = VARIANT::default();
    unsafe {
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = number;
    }
    value
}

unsafe fn variant_bytes(bytes: &[u8]) -> Result<VARIANT> {
    unsafe {
        let array = SafeArrayCreateVector(VT_UI1, 0, bytes.len() as u32);
        if array.is_null() {
            return Err(fail("could not allocate a SAFEARRAY"));
        }
        let mut data: *mut c_void = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data as *mut u8, bytes.len());
        SafeArrayUnaccessData(array)?;

        let mut value = VARIANT::default();
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VARENUM(VT_ARRAY.0 | VT_UI1.0);
        inner.Anonymous.parray = array;
        Ok(value)
    }
}

unsafe fn variant_object(object: &IWbemClassObject) -> Result<VARIANT> {
    let unknown: IUnknown = object.cast()?;
    let mut value = VARIANT::default();
    unsafe {
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_UNKNOWN;
        inner.Anonymous.punkVal = ManuallyDrop::new(Some(unknown));
    }
    Ok(value)
}

unsafe fn get_i32(object: &IWbemClassObject, name: PCWSTR) -> Result<i32> {
    unsafe {
        let mut value = get_raw(object, name)?;
        let result = match variant_type(&value) {
            t if t == VT_I4.0 => Ok(value.Anonymous.Anonymous.Anonymous.lVal),
            t if t == VT_UI1.0 => Ok(value.Anonymous.Anonymous.Anonymous.bVal as i32),
            _ => Err(fail("unexpected WMI value type (expected integer)")),
        };
        let _ = VariantClear(&mut value);
        result
    }
}

unsafe fn get_bstr(object: &IWbemClassObject, name: PCWSTR) -> Result<BSTR> {
    unsafe {
        let mut value = get_raw(object, name)?;
        let result = if variant_type(&value) == VT_BSTR.0 {
            Ok((*value.Anonymous.Anonymous.Anonymous.bstrVal).clone())
        } else {
            Err(fail("unexpected WMI value type (expected string)"))
        };
        let _ = VariantClear(&mut value);
        result
    }
}

unsafe fn get_object(object: &IWbemClassObject, name: PCWSTR) -> Result<IWbemClassObject> {
    unsafe {
        let mut value = get_raw(object, name)?;
        let result = if variant_type(&value) == VT_UNKNOWN.0 {
            match (*value.Anonymous.Anonymous.Anonymous.punkVal).clone() {
                Some(unknown) => unknown.cast::<IWbemClassObject>(),
                None => Err(fail("empty WMI object value")),
            }
        } else {
            Err(fail("unexpected WMI value type (expected object)"))
        };
        let _ = VariantClear(&mut value);
        result
    }
}

unsafe fn get_bytes(object: &IWbemClassObject, name: PCWSTR) -> Result<Vec<u8>> {
    unsafe {
        let mut value = get_raw(object, name)?;
        if variant_type(&value) != (VT_ARRAY.0 | VT_UI1.0) {
            let _ = VariantClear(&mut value);
            return Err(fail("unexpected WMI value type (expected byte array)"));
        }
        let array = value.Anonymous.Anonymous.Anonymous.parray;
        let result = (|| -> Result<Vec<u8>> {
            let lower = SafeArrayGetLBound(array, 1)?;
            let upper = SafeArrayGetUBound(array, 1)?;
            let len = if upper >= lower { (upper - lower + 1) as usize } else { 0 };
            let mut data: *mut c_void = std::ptr::null_mut();
            SafeArrayAccessData(array, &mut data)?;
            let bytes = std::slice::from_raw_parts(data as *const u8, len).to_vec();
            SafeArrayUnaccessData(array)?;
            Ok(bytes)
        })();
        let _ = VariantClear(&mut value);
        result
    }
}
