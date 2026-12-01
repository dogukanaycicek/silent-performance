//! Read-only sensors that do not need administrator rights:
//! CPU usage, clock and temperature through Windows performance counters (PDH, English counter
//! names so it works on any Windows language), RAM through `GlobalMemoryStatusEx`, and the
//! NVIDIA GPU through NVML (`nvml.dll`, shipped with the driver).

use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor};
use nvml_wrapper::enums::device::GpuLockedClocksSetting;
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::core::{PCWSTR, w};

const PDH_MORE_DATA: u32 = 0x8000_07D2;

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuReading {
    pub temp_c: Option<f32>,
    pub usage_pct: Option<f32>,
    pub clock_mhz: Option<f32>,
}

#[derive(Clone, Debug, Default)]
pub struct GpuReading {
    /// The GPU is powered down; it was not queried (that would wake it) and the values are zero.
    pub asleep: bool,
    pub temp_c: f32,
    pub power_w: f32,
    pub clock_mhz: u32,
    pub usage_pct: u32,
    pub vram_used_mb: u64,
    pub vram_total_mb: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryReading {
    pub used_mb: u64,
    pub total_mb: u64,
}

struct CpuCounters {
    query: PDH_HQUERY,
    utility: Option<PDH_HCOUNTER>,
    performance: Option<PDH_HCOUNTER>,
    frequency: Option<PDH_HCOUNTER>,
    thermal: Option<PDH_HCOUNTER>,
}

impl CpuCounters {
    fn open() -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY::default();
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            let add = |path: PCWSTR| {
                let mut counter = PDH_HCOUNTER::default();
                (PdhAddEnglishCounterW(query, path, 0, &mut counter) == 0).then_some(counter)
            };
            let counters = Self {
                query,
                utility: add(w!("\\Processor Information(_Total)\\% Processor Utility")),
                performance: add(w!("\\Processor Information(_Total)\\% Processor Performance")),
                frequency: add(w!("\\Processor Information(_Total)\\Processor Frequency")),
                thermal: add(w!("\\Thermal Zone Information(*)\\High Precision Temperature")),
            };
            PdhCollectQueryData(query);
            Some(counters)
        }
    }

    fn read(&self) -> CpuReading {
        unsafe {
            PdhCollectQueryData(self.query);
        }
        let usage = self.utility.and_then(single_value).map(|v| v.min(100.0));
        let clock = match (self.frequency.and_then(single_value), self.performance.and_then(single_value)) {
            (Some(base), Some(perf)) => Some(base * perf / 100.0),
            _ => None,
        };
        // High Precision Temperature is in tenths of a kelvin. Take the hottest zone.
        let temp = self
            .thermal
            .and_then(max_array_value)
            .map(|tenth_kelvin| tenth_kelvin / 10.0 - 273.15)
            .filter(|c| (1.0..130.0).contains(c));
        CpuReading { temp_c: temp, usage_pct: usage, clock_mhz: clock }
    }
}

impl Drop for CpuCounters {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

fn single_value(counter: PDH_HCOUNTER) -> Option<f32> {
    unsafe {
        let mut value = PDH_FMT_COUNTERVALUE::default();
        if PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut value) != 0 || value.CStatus != 0 {
            return None;
        }
        Some(value.Anonymous.doubleValue as f32)
    }
}

fn max_array_value(counter: PDH_HCOUNTER) -> Option<f32> {
    unsafe {
        let mut size = 0u32;
        let mut count = 0u32;
        let status = PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, None);
        if status != PDH_MORE_DATA || size == 0 {
            return None;
        }
        // u64 storage keeps the item array 8-byte aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let items = buffer.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)) != 0 {
            return None;
        }
        std::slice::from_raw_parts(items, count as usize)
            .iter()
            .filter(|item| item.FmtValue.CStatus == 0)
            .map(|item| item.FmtValue.Anonymous.doubleValue as f32)
            .reduce(f32::max)
    }
}

/// File that exists while the app has GPU clock offsets set (in the app's local folder).
const GPU_OFFSETS_MARKER: &str = "gpu-offsets-set";

/// Records whether GPU clock offsets are set, for the watchdog.
pub fn mark_gpu_offsets(set: bool) {
    let Some(path) = crate::paths::local_dir().map(|d| d.join(GPU_OFFSETS_MARKER)) else { return };
    if set {
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
        let _ = std::fs::write(&path, b"");
    } else {
        let _ = std::fs::remove_file(&path);
    }
}

/// Whether the app left GPU clock offsets set (it ended without resetting them).
pub fn gpu_offsets_marked() -> bool {
    crate::paths::local_dir().is_some_and(|d| d.join(GPU_OFFSETS_MARKER).exists())
}

pub struct Sensors {
    cpu: Option<CpuCounters>,
    nvml: Option<Nvml>,
}

impl Sensors {
    pub fn open() -> Self {
        Self { cpu: CpuCounters::open(), nvml: Nvml::init().ok() }
    }

    pub fn cpu(&self) -> CpuReading {
        self.cpu.as_ref().map(CpuCounters::read).unwrap_or_default()
    }

    pub fn gpu(&self) -> Option<GpuReading> {
        let nvml = self.nvml.as_ref()?;
        // Any NVML query wakes a sleeping GPU, which costs battery; check Windows' record first.
        if crate::gpu_power::nvidia_gpu_asleep() == Some(true) {
            return Some(GpuReading { asleep: true, ..Default::default() });
        }
        let device = nvml.device_by_index(0).ok()?;
        let memory = device.memory_info().ok();
        Some(GpuReading {
            asleep: false,
            temp_c: device.temperature(TemperatureSensor::Gpu).ok()? as f32,
            power_w: device.power_usage().map(|mw| mw as f32 / 1000.0).unwrap_or(0.0),
            clock_mhz: device.clock_info(Clock::Graphics).unwrap_or(0),
            usage_pct: device.utilization_rates().map(|u| u.gpu).unwrap_or(0),
            vram_used_mb: memory.as_ref().map(|m| m.used / (1024 * 1024)).unwrap_or(0),
            vram_total_mb: memory.as_ref().map(|m| m.total / (1024 * 1024)).unwrap_or(0),
        })
    }

    /// Sets the GPU core and memory clock offsets, MHz. Needs administrator rights. They stay
    /// until set again or the driver restarts, so callers reset them (and mark that they are set,
    /// see [`mark_gpu_offsets`], so the watchdog can reset them after a crash).
    /// They apply to the full-speed state (P0) that games run in.
    pub fn set_gpu_clock_offsets(&self, core: i32, memory: i32) -> Result<(), String> {
        let nvml = self.nvml.as_ref().ok_or("NVIDIA driver not available")?;
        let mut device = nvml.device_by_index(0).map_err(|e| e.to_string())?;
        device.set_clock_offset(Clock::Graphics, PerformanceState::Zero, core).map_err(|e| format!("core: {e}"))?;
        device.set_clock_offset(Clock::Memory, PerformanceState::Zero, memory).map_err(|e| format!("memory: {e}"))
    }

    /// GPU core and memory clock offsets in MHz (what overclocking tools such as MSI Afterburner
    /// set); `None` when the driver does not report them. Call only while the GPU is awake.
    pub fn gpu_clock_offsets(&self) -> Option<(i32, i32)> {
        let device = self.nvml.as_ref()?.device_by_index(0).ok()?;
        let offset = |clock| device.clock_offset(clock, PerformanceState::Zero).ok().map(|o| o.clock_offset_mhz);
        Some((offset(Clock::Graphics)?, offset(Clock::Memory)?))
    }

    /// Limits the GPU core clock (`Some(MHz)`) or removes the limit (`None`). Needs administrator
    /// rights. The limit stays until removed or the driver restarts, so callers must clean up.
    pub fn set_gpu_clock_limit(&self, limit_mhz: Option<u32>) -> Result<(), String> {
        let nvml = self.nvml.as_ref().ok_or("NVIDIA driver not available")?;
        let mut device = nvml.device_by_index(0).map_err(|e| e.to_string())?;
        match limit_mhz {
            // 210 MHz is the idle clock; the same range `nvidia-smi -lgc 210,<max>` accepted on this GPU.
            Some(max) => device.set_gpu_locked_clocks(GpuLockedClocksSetting::Numeric { min_clock_mhz: 210, max_clock_mhz: max }),
            None => device.reset_gpu_locked_clocks(),
        }
        .map_err(|e| e.to_string())
    }

    pub fn memory(&self) -> MemoryReading {
        let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
            return MemoryReading::default();
        }
        let total = status.ullTotalPhys / (1024 * 1024);
        let available = status.ullAvailPhys / (1024 * 1024);
        MemoryReading { used_mb: total.saturating_sub(available), total_mb: total }
    }
}

