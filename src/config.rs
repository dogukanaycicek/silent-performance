//! User settings, stored as TOML in `%APPDATA%\SilentPerformance\config.toml`.
//! Every value is clamped to hard limits when loaded or changed.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const FAN_RPM_MIN: u32 = 1500;
pub const FAN_RPM_MAX: u32 = 5900;
pub const START_TEMP_MIN: u32 = 40;
pub const START_TEMP_MAX: u32 = 85;
pub const FULL_TEMP_MAX: u32 = 95;
const FULL_TEMP_GAP: u32 = 5;

/// CPU power limit range in watts. 65 W is HP's own setting for this laptop.
pub const CPU_POWER_MIN_W: u32 = 10;
pub const CPU_POWER_MAX_W: u32 = 65;
/// CPU temperature limit range. 105 °C is AMD's maximum (Tjmax); HP ships 95 °C.
pub const CPU_TEMP_MIN_C: u32 = 70;
pub const CPU_TEMP_MAX_C: u32 = 105;
/// GPU temperature target range. The BIOS slows the GPU down hard at 87 °C.
pub const GPU_TARGET_MIN_C: u32 = 70;
pub const GPU_TARGET_MAX_C: u32 = 85;
/// GPU clock limit range in MHz; the top value means "no limit".
pub const GPU_CLOCK_MIN_MHZ: u32 = 900;
pub const GPU_CLOCK_MAX_MHZ: u32 = 2100;

/// HP BIOS thermal mode (the same modes OMEN Gaming Hub switches).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BiosMode {
    #[default]
    Balanced,
    Performance,
    Cool,
}

impl BiosMode {
    pub fn index(self) -> i32 {
        match self {
            BiosMode::Balanced => 0,
            BiosMode::Performance => 1,
            BiosMode::Cool => 2,
        }
    }

    pub fn from_index(index: i32) -> Self {
        match index {
            1 => BiosMode::Performance,
            2 => BiosMode::Cool,
            _ => BiosMode::Balanced,
        }
    }
}

/// Performance settings of a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceProfile {
    pub bios_mode: BiosMode,
    /// CPU power limit (sustained, short and medium term all set to this), watts.
    pub cpu_power_w: u32,
    /// CPU temperature limit, °C.
    pub cpu_temp_c: u32,
    /// GPU Dynamic Boost: up to 100 W instead of 80 W.
    pub gpu_boost: bool,
    /// The app lowers the GPU clock step by step to keep the GPU at or below this, °C.
    pub gpu_target_c: u32,
    /// Fixed GPU clock limit, MHz. `GPU_CLOCK_MAX_MHZ` means no limit.
    pub gpu_clock_limit_mhz: u32,
}

impl PerformanceProfile {
    pub fn sanitized(self) -> Self {
        Self {
            bios_mode: self.bios_mode,
            cpu_power_w: self.cpu_power_w.clamp(CPU_POWER_MIN_W, CPU_POWER_MAX_W),
            cpu_temp_c: self.cpu_temp_c.clamp(CPU_TEMP_MIN_C, CPU_TEMP_MAX_C),
            gpu_boost: self.gpu_boost,
            gpu_target_c: self.gpu_target_c.clamp(GPU_TARGET_MIN_C, GPU_TARGET_MAX_C),
            gpu_clock_limit_mhz: (self.gpu_clock_limit_mhz + 25) / 50 * 50,
        }
        .clamp_clock()
    }

    fn clamp_clock(mut self) -> Self {
        self.gpu_clock_limit_mhz = self.gpu_clock_limit_mhz.clamp(GPU_CLOCK_MIN_MHZ, GPU_CLOCK_MAX_MHZ);
        self
    }

    /// The fixed clock limit, or `None` when set to "no limit".
    pub fn gpu_clock_limit(&self) -> Option<u32> {
        (self.gpu_clock_limit_mhz < GPU_CLOCK_MAX_MHZ).then_some(self.gpu_clock_limit_mhz)
    }

    pub fn defaults(id: ProfileId) -> Self {
        let base = Self {
            bios_mode: BiosMode::Performance,
            cpu_power_w: 45,
            cpu_temp_c: 95,
            gpu_boost: true,
            gpu_target_c: 85,
            gpu_clock_limit_mhz: GPU_CLOCK_MAX_MHZ,
        };
        match id {
            ProfileId::Quiet => Self { bios_mode: BiosMode::Balanced, cpu_power_w: 25, gpu_boost: false, gpu_target_c: 80, ..base },
            ProfileId::Game => base,
            ProfileId::Max => Self { cpu_power_w: CPU_POWER_MAX_W, ..base },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileId {
    #[default]
    Quiet,
    Game,
    Max,
}

impl ProfileId {
    pub const ALL: [ProfileId; 3] = [ProfileId::Quiet, ProfileId::Game, ProfileId::Max];

    pub fn index(self) -> usize {
        match self {
            ProfileId::Quiet => 0,
            ProfileId::Game => 1,
            ProfileId::Max => 2,
        }
    }

    pub fn from_index(index: i32) -> Self {
        match index {
            0 => ProfileId::Quiet,
            2 => ProfileId::Max,
            _ => ProfileId::Game,
        }
    }
}

/// A fan curve: `min_rpm` up to `start_c`, rising linearly to `max_rpm` at `full_c`.
/// `max_rpm` is the profile's fan ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanProfile {
    pub min_rpm: u32,
    pub max_rpm: u32,
    pub start_c: u32,
    pub full_c: u32,
}

impl FanProfile {
    pub fn sanitized(self) -> Self {
        let min_rpm = round_100(self.min_rpm).clamp(FAN_RPM_MIN, FAN_RPM_MAX);
        let max_rpm = round_100(self.max_rpm).clamp(min_rpm, FAN_RPM_MAX);
        let start_c = self.start_c.clamp(START_TEMP_MIN, START_TEMP_MAX);
        let full_c = self.full_c.clamp(start_c + FULL_TEMP_GAP, FULL_TEMP_MAX);
        Self { min_rpm, max_rpm, start_c, full_c }
    }

    pub fn defaults(id: ProfileId) -> Self {
        match id {
            ProfileId::Quiet => Self { min_rpm: 2000, max_rpm: 3000, start_c: 60, full_c: 88 },
            ProfileId::Game => Self { min_rpm: 2500, max_rpm: 4500, start_c: 62, full_c: 86 },
            ProfileId::Max => Self { min_rpm: 3000, max_rpm: 5900, start_c: 55, full_c: 82 },
        }
    }
}

fn round_100(rpm: u32) -> u32 {
    (rpm + 50) / 100 * 100
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub active: ProfileId,
    pub fan_control: bool,
    pub start_with_windows: bool,
    pub quiet: FanProfile,
    pub game: FanProfile,
    pub max: FanProfile,
    pub quiet_performance: PerformanceProfile,
    pub game_performance: PerformanceProfile,
    pub max_performance: PerformanceProfile,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            active: ProfileId::Quiet,
            fan_control: true,
            start_with_windows: true,
            quiet: FanProfile::defaults(ProfileId::Quiet),
            game: FanProfile::defaults(ProfileId::Game),
            max: FanProfile::defaults(ProfileId::Max),
            quiet_performance: PerformanceProfile::defaults(ProfileId::Quiet),
            game_performance: PerformanceProfile::defaults(ProfileId::Game),
            max_performance: PerformanceProfile::defaults(ProfileId::Max),
        }
    }
}

impl Config {
    pub fn profile(&self, id: ProfileId) -> FanProfile {
        match id {
            ProfileId::Quiet => self.quiet,
            ProfileId::Game => self.game,
            ProfileId::Max => self.max,
        }
    }

    pub fn set_profile(&mut self, id: ProfileId, profile: FanProfile) {
        let profile = profile.sanitized();
        match id {
            ProfileId::Quiet => self.quiet = profile,
            ProfileId::Game => self.game = profile,
            ProfileId::Max => self.max = profile,
        }
    }

    pub fn active_profile(&self) -> FanProfile {
        self.profile(self.active)
    }

    pub fn performance(&self, id: ProfileId) -> PerformanceProfile {
        match id {
            ProfileId::Quiet => self.quiet_performance,
            ProfileId::Game => self.game_performance,
            ProfileId::Max => self.max_performance,
        }
    }

    pub fn set_performance(&mut self, id: ProfileId, performance: PerformanceProfile) {
        let performance = performance.sanitized();
        match id {
            ProfileId::Quiet => self.quiet_performance = performance,
            ProfileId::Game => self.game_performance = performance,
            ProfileId::Max => self.max_performance = performance,
        }
    }

    pub fn active_performance(&self) -> PerformanceProfile {
        self.performance(self.active)
    }

    fn path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("SilentPerformance").join("config.toml"))
    }

    pub fn load() -> Self {
        let mut config = Self::path()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| toml::from_str::<Config>(&text).ok())
            .unwrap_or_default();
        for id in ProfileId::ALL {
            config.set_profile(id, config.profile(id));
            config.set_performance(id, config.performance(id));
        }
        config
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else { return Ok(()) };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        fs::write(path, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_enforces_hard_limits() {
        let p = FanProfile { min_rpm: 0, max_rpm: 9000, start_c: 10, full_c: 200 }.sanitized();
        assert_eq!(p, FanProfile { min_rpm: FAN_RPM_MIN, max_rpm: FAN_RPM_MAX, start_c: START_TEMP_MIN, full_c: FULL_TEMP_MAX });
    }

    #[test]
    fn sanitize_keeps_order() {
        let p = FanProfile { min_rpm: 4000, max_rpm: 3000, start_c: 80, full_c: 70 }.sanitized();
        assert!(p.max_rpm >= p.min_rpm);
        assert!(p.full_c >= p.start_c + FULL_TEMP_GAP);
    }

    #[test]
    fn performance_limits_are_clamped() {
        let p = PerformanceProfile {
            bios_mode: BiosMode::Cool,
            cpu_power_w: 500,
            cpu_temp_c: 150,
            gpu_boost: true,
            gpu_target_c: 99,
            gpu_clock_limit_mhz: 123,
        }
        .sanitized();
        assert_eq!(p.cpu_power_w, CPU_POWER_MAX_W);
        assert_eq!(p.cpu_temp_c, CPU_TEMP_MAX_C);
        assert_eq!(p.gpu_target_c, GPU_TARGET_MAX_C);
        assert_eq!(p.gpu_clock_limit_mhz, GPU_CLOCK_MIN_MHZ);
        assert_eq!(PerformanceProfile::defaults(ProfileId::Game).gpu_clock_limit(), None);
    }

    #[test]
    fn old_config_without_performance_gets_defaults() {
        let old = "active = \"Game\"\nfan_control = true\n[quiet]\nmin_rpm = 2000\nmax_rpm = 3000\nstart_c = 60\nfull_c = 88\n";
        let config: Config = toml::from_str(old).unwrap();
        assert_eq!(config.game_performance, PerformanceProfile::defaults(ProfileId::Game));
    }

    #[test]
    fn config_round_trips_through_toml() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }
}
