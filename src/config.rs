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
    fn config_round_trips_through_toml() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }
}
