//! User settings, stored as TOML in `%APPDATA%\SilentPerformance\config.toml`.
//! Every value is clamped to hard limits when loaded or changed.
//!
//! Settings are organised as four modes (Quiet, Balanced, Game, Max). Each mode holds profiles:
//! built-in ones (which can be edited and reset) and the user's own. The app remembers the last
//! profile chosen while plugged in and while on battery, and switches between them when the power
//! source changes.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::hotkeys::Shortcut;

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
/// GPU clock offsets, MHz. The core offset moves in 5 MHz steps, the memory offset in 50 MHz steps.
pub const GPU_CORE_OFFSET_MIN_MHZ: i32 = -200;
pub const GPU_CORE_OFFSET_MAX_MHZ: i32 = 200;
pub const GPU_MEMORY_OFFSET_MIN_MHZ: i32 = 0;
pub const GPU_MEMORY_OFFSET_MAX_MHZ: i32 = 1500;
/// Upper bound for a stored highest CPU clock (MHz), only against broken settings files; the
/// setting's real range comes from the CPU.
const CPU_CLOCK_MAX_MHZ: u32 = 9900;

/// Profile chosen the first time the laptop runs on battery / on the charger.
pub const DEFAULT_BATTERY_PROFILE: &str = "quiet-battery";
pub const DEFAULT_PLUGGED_PROFILE: &str = "balanced-plugged";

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Mode {
    Quiet,
    #[default]
    Balanced,
    Game,
    Max,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Quiet, Mode::Balanced, Mode::Game, Mode::Max];

    pub fn index(self) -> i32 {
        match self {
            Mode::Quiet => 0,
            Mode::Balanced => 1,
            Mode::Game => 2,
            Mode::Max => 3,
        }
    }

    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Mode::Quiet,
            2 => Mode::Game,
            3 => Mode::Max,
            _ => Mode::Balanced,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Mode::Quiet => "quiet",
            Mode::Balanced => "balanced",
            Mode::Game => "game",
            Mode::Max => "max",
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
    /// GPU core clock offset, MHz: an overclock above 0; together with a clock limit it works as
    /// an undervolt (the limit is reached at a lower voltage).
    #[serde(default)]
    pub gpu_core_offset_mhz: i32,
    /// GPU memory clock offset, MHz.
    #[serde(default)]
    pub gpu_memory_offset_mhz: i32,
    /// CPU turbo: the CPU may run above its base clock.
    #[serde(default = "turbo_on")]
    pub cpu_turbo: bool,
    /// Highest CPU clock while turbo is on, MHz; 0 leaves it to the CPU.
    #[serde(default)]
    pub cpu_max_mhz: u32,
}

fn turbo_on() -> bool {
    true
}

/// `value` rounded to the nearest multiple of `step`.
fn round_to(value: i32, step: i32) -> i32 {
    (value as f32 / step as f32).round() as i32 * step
}

impl PerformanceProfile {
    pub fn sanitized(self) -> Self {
        Self {
            bios_mode: self.bios_mode,
            cpu_power_w: self.cpu_power_w.clamp(CPU_POWER_MIN_W, CPU_POWER_MAX_W),
            cpu_temp_c: self.cpu_temp_c.clamp(CPU_TEMP_MIN_C, CPU_TEMP_MAX_C),
            gpu_boost: self.gpu_boost,
            gpu_target_c: self.gpu_target_c.clamp(GPU_TARGET_MIN_C, GPU_TARGET_MAX_C),
            gpu_clock_limit_mhz: ((self.gpu_clock_limit_mhz + 25) / 50 * 50).clamp(GPU_CLOCK_MIN_MHZ, GPU_CLOCK_MAX_MHZ),
            gpu_core_offset_mhz: round_to(self.gpu_core_offset_mhz, 5).clamp(GPU_CORE_OFFSET_MIN_MHZ, GPU_CORE_OFFSET_MAX_MHZ),
            gpu_memory_offset_mhz: round_to(self.gpu_memory_offset_mhz, 50)
                .clamp(GPU_MEMORY_OFFSET_MIN_MHZ, GPU_MEMORY_OFFSET_MAX_MHZ),
            cpu_turbo: self.cpu_turbo,
            // The CPU's own range is applied when the setting is used (see `cpu_clock`).
            cpu_max_mhz: (self.cpu_max_mhz.min(CPU_CLOCK_MAX_MHZ) + 50) / 100 * 100,
        }
    }

    /// GPU core and memory clock offsets, MHz.
    pub fn gpu_offsets(&self) -> (i32, i32) {
        (self.gpu_core_offset_mhz, self.gpu_memory_offset_mhz)
    }

    /// The fixed clock limit, or `None` when set to "no limit".
    pub fn gpu_clock_limit(&self) -> Option<u32> {
        (self.gpu_clock_limit_mhz < GPU_CLOCK_MAX_MHZ).then_some(self.gpu_clock_limit_mhz)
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
    /// Short overheat boost: when the GPU stays above its target despite the clock limit, fans may
    /// briefly run up to this. Equal to `max_rpm` means off.
    #[serde(default)]
    pub boost_rpm: u32,
}

impl FanProfile {
    pub fn sanitized(self) -> Self {
        let min_rpm = round_100(self.min_rpm).clamp(FAN_RPM_MIN, FAN_RPM_MAX);
        let max_rpm = round_100(self.max_rpm).clamp(min_rpm, FAN_RPM_MAX);
        let start_c = self.start_c.clamp(START_TEMP_MIN, START_TEMP_MAX);
        let full_c = self.full_c.clamp(start_c + FULL_TEMP_GAP, FULL_TEMP_MAX);
        let boost_rpm = round_100(self.boost_rpm).clamp(max_rpm, FAN_RPM_MAX);
        Self { min_rpm, max_rpm, start_c, full_c, boost_rpm }
    }

    /// The boost ceiling, or `None` when the boost is off.
    pub fn boost(&self) -> Option<u32> {
        (self.boost_rpm > self.max_rpm).then_some(self.boost_rpm)
    }
}

fn round_100(rpm: u32) -> u32 {
    (rpm + 50) / 100 * 100
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// Stable identifier ("quiet-plugged", "custom-1", ...).
    pub id: String,
    pub mode: Mode,
    pub name: String,
    pub builtin: bool,
    pub fan: FanProfile,
    pub performance: PerformanceProfile,
}

impl Profile {
    fn sanitized(mut self) -> Self {
        self.fan = self.fan.sanitized();
        self.performance = self.performance.sanitized();
        self.name = self.name.trim().chars().take(32).collect();
        if self.name.is_empty() {
            self.name = "Profile".into();
        }
        self
    }
}

#[allow(clippy::too_many_arguments)]
fn builtin(
    id: &str,
    mode: Mode,
    name: &str,
    bios_mode: BiosMode,
    cpu: (u32, u32),
    gpu: (bool, u32, u32),
    fan: (u32, u32, u32, u32, u32),
) -> Profile {
    Profile {
        id: id.into(),
        mode,
        name: name.into(),
        builtin: true,
        fan: FanProfile { min_rpm: fan.0, max_rpm: fan.1, start_c: fan.2, full_c: fan.3, boost_rpm: fan.4 },
        performance: PerformanceProfile {
            bios_mode,
            cpu_power_w: cpu.0,
            cpu_temp_c: cpu.1,
            gpu_boost: gpu.0,
            gpu_target_c: gpu.1,
            gpu_clock_limit_mhz: gpu.2,
            gpu_core_offset_mhz: 0,
            gpu_memory_offset_mhz: 0,
            cpu_turbo: true,
            cpu_max_mhz: 0,
        },
    }
}

/// The built-in profiles with their default values.
pub fn builtin_profiles() -> Vec<Profile> {
    use BiosMode::*;
    const NO_LIMIT: u32 = GPU_CLOCK_MAX_MHZ;
    vec![
        // Fan: lowest, highest, speed up from, highest at, overheat boost (= highest means off).
        builtin("quiet-plugged", Mode::Quiet, "Plugged in", Cool, (20, 90), (false, 80, NO_LIMIT), (1800, 2800, 60, 90, 2800)),
        builtin("quiet-battery", Mode::Quiet, "On battery", Cool, (12, 75), (false, 70, 900), (1500, 2500, 60, 90, 2500)),
        builtin("balanced-plugged", Mode::Balanced, "Plugged in", Balanced, (35, 90), (false, 80, NO_LIMIT), (2000, 3500, 60, 88, 3500)),
        builtin("balanced-battery", Mode::Balanced, "On battery", Balanced, (25, 85), (false, 75, 1200), (1800, 3000, 60, 88, 3000)),
        builtin("game-cpu", Mode::Game, "CPU-heavy", Performance, (60, 95), (false, 85, NO_LIMIT), (2500, 4500, 62, 86, 5200)),
        builtin("game-gpu", Mode::Game, "GPU-heavy", Performance, (35, 95), (true, 85, NO_LIMIT), (2500, 4500, 62, 86, 5200)),
        builtin("max", Mode::Max, "Max", Performance, (65, 95), (true, 85, NO_LIMIT), (3000, 5900, 55, 82, 5900)),
    ]
}

/// What the user set for one game: keyed by its install folder (library games) or program file
/// (games added by hand). Games without any setting are not stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameSetting {
    pub path: String,
    pub name: String,
    /// Profile to use while the game runs; `None` means the last profile used in Game mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Set when the user said whether this is a game; `None` keeps the default for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_a_game: Option<bool>,
    /// Added by hand (not found in a game library).
    #[serde(default)]
    pub manual: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub fan_control: bool,
    pub start_with_windows: bool,
    /// Profile in use (also restored at start).
    pub active: String,
    /// Last profile chosen while on the charger / on battery.
    pub last_plugged: Option<String>,
    pub last_battery: Option<String>,
    /// Last profile chosen in each mode, keyed by mode name.
    pub last_in_mode: BTreeMap<String, String>,
    pub profiles: Vec<Profile>,
    /// Per-game settings (profile to use, not a game, added by hand).
    pub games: Vec<GameSetting>,
    /// The in-game overlay is shown.
    pub overlay: bool,
    /// How the overlay looks and what it shows.
    pub overlay_settings: OverlaySettings,
    /// While a game runs, background apps go into efficiency mode.
    pub background_relief: bool,
    /// Language of the interface.
    pub language: Language,
    /// Keyboard shortcuts.
    pub shortcuts: Shortcuts,
}

/// Keyboard shortcuts in the settings form ("Ctrl+Shift+O"); empty means none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcuts {
    pub overlay: String,
    pub menu: String,
    pub quiet: String,
    pub balanced: String,
    pub game: String,
    pub max: String,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            overlay: "Ctrl+Shift+O".into(),
            menu: "Ctrl+Shift+M".into(),
            quiet: "Ctrl+Shift+1".into(),
            balanced: "Ctrl+Shift+2".into(),
            game: "Ctrl+Shift+3".into(),
            max: "Ctrl+Shift+4".into(),
        }
    }
}

impl Shortcuts {
    /// In `Hotkey::ALL` order: overlay, quick menu, Quiet, Balanced, Game, Max.
    fn slots(&mut self) -> [&mut String; 6] {
        [&mut self.overlay, &mut self.menu, &mut self.quiet, &mut self.balanced, &mut self.game, &mut self.max]
    }

    /// The shortcut of each action, in `Hotkey::ALL` order.
    pub fn all(&self) -> [Option<Shortcut>; 6] {
        [&self.overlay, &self.menu, &self.quiet, &self.balanced, &self.game, &self.max].map(|s| Shortcut::parse(s))
    }

    /// Gives action `index` a new shortcut, or none. An action that had the same one loses it.
    pub fn set(&mut self, index: usize, shortcut: Option<Shortcut>) {
        let text = shortcut.map(Shortcut::to_setting).unwrap_or_default();
        for (i, slot) in self.slots().into_iter().enumerate() {
            if i == index {
                *slot = text.clone();
            } else if shortcut.is_some() && Shortcut::parse(slot) == shortcut {
                slot.clear();
            }
        }
    }

    /// Unreadable shortcuts go back to their default; a shortcut used twice stays with the first.
    fn sanitized(mut self) -> Self {
        let defaults = Shortcuts::default().all();
        let mut seen = Vec::new();
        for (slot, default) in self.slots().into_iter().zip(defaults) {
            let shortcut = if slot.is_empty() { None } else { Shortcut::parse(slot).or(default) };
            let shortcut = shortcut.filter(|s| !seen.contains(s));
            seen.extend(shortcut);
            *slot = shortcut.map(Shortcut::to_setting).unwrap_or_default();
        }
        self
    }
}

/// Language of the interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    /// The Windows display language if the app has it, otherwise English.
    #[default]
    Auto,
    English,
    Turkish,
}

impl Language {
    pub const ALL: [Language; 3] = [Language::Auto, Language::English, Language::Turkish];

    pub fn index(self) -> i32 {
        Self::ALL.iter().position(|&l| l == self).unwrap_or(0) as i32
    }

    pub fn from_index(index: i32) -> Self {
        usize::try_from(index).ok().and_then(|i| Self::ALL.get(i).copied()).unwrap_or_default()
    }
}

/// Where the overlay sits on the screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayCorner {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl OverlayCorner {
    const ALL: [OverlayCorner; 6] = [
        OverlayCorner::TopLeft,
        OverlayCorner::TopCenter,
        OverlayCorner::TopRight,
        OverlayCorner::BottomLeft,
        OverlayCorner::BottomCenter,
        OverlayCorner::BottomRight,
    ];

    /// 0–2 along the top (left, center, right), 3–5 along the bottom.
    pub fn index(self) -> i32 {
        Self::ALL.iter().position(|c| *c == self).unwrap_or(0) as i32
    }

    pub fn from_index(index: i32) -> Self {
        usize::try_from(index).ok().and_then(|i| Self::ALL.get(i).copied()).unwrap_or_default()
    }

    pub fn is_top(self) -> bool {
        self.index() < 3
    }

    /// 0 left, 1 center, 2 right.
    pub fn column(self) -> i32 {
        self.index() % 3
    }
}

pub const OVERLAY_TEXT_SIZE_MIN: u32 = 10;
pub const OVERLAY_TEXT_SIZE_MAX: u32 = 32;
/// Largest gap to the screen edges, in pixels at 100 % scaling.
pub const OVERLAY_EDGE_DISTANCE_MAX: u32 = 40;

/// The values the overlay can show, in the order they appear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayItem {
    Profile,
    Fps,
    Latency,
    CpuTemp,
    CpuLoad,
    CpuPower,
    GpuTemp,
    GpuLoad,
    GpuPower,
    Fans,
}

impl OverlayItem {
    pub const ALL: [OverlayItem; 10] = [
        OverlayItem::Profile,
        OverlayItem::Fps,
        OverlayItem::Latency,
        OverlayItem::CpuTemp,
        OverlayItem::CpuLoad,
        OverlayItem::CpuPower,
        OverlayItem::GpuTemp,
        OverlayItem::GpuLoad,
        OverlayItem::GpuPower,
        OverlayItem::Fans,
    ];

    pub fn label(self) -> &'static str {
        match self {
            OverlayItem::Profile => "Mode and profile",
            OverlayItem::Fps => "FPS",
            OverlayItem::Latency => "Input latency",
            OverlayItem::CpuTemp => "CPU temperature",
            OverlayItem::CpuLoad => "CPU load",
            OverlayItem::CpuPower => "CPU power",
            OverlayItem::GpuTemp => "GPU temperature",
            OverlayItem::GpuLoad => "GPU load",
            OverlayItem::GpuPower => "GPU power",
            OverlayItem::Fans => "Fan speed",
        }
    }
}

/// How the in-game overlay looks and what it shows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlaySettings {
    pub corner: OverlayCorner,
    /// One value (or part) per line instead of side by side.
    pub stacked: bool,
    /// Values after the name of their part ("CPU 65° 40%") instead of one by one ("65 °C").
    pub grouped: bool,
    /// Text size in pixels at 100 % display scaling.
    pub text_size: u32,
    /// Bold text instead of normal.
    pub bold: bool,
    /// Gap to the screen edges in pixels at 100 % scaling; 0 sits right against them.
    pub edge_distance: u32,
    /// Colors as 0xRRGGBB.
    pub text_color: u32,
    pub background_color: u32,
    /// Background opacity in percent; 0 means no background.
    pub background_opacity: u32,
    pub show_profile: bool,
    pub show_fps: bool,
    /// Input latency (games with NVIDIA Reflex).
    pub show_latency: bool,
    pub show_cpu_temp: bool,
    pub show_cpu_load: bool,
    pub show_cpu_power: bool,
    pub show_gpu_temp: bool,
    pub show_gpu_load: bool,
    pub show_gpu_power: bool,
    pub show_fans: bool,
}

impl Default for OverlaySettings {
    /// Small, side by side and grouped, in the corner like a game's own FPS counter.
    fn default() -> Self {
        Self {
            corner: OverlayCorner::TopLeft,
            stacked: false,
            grouped: true,
            text_size: 13,
            bold: false,
            edge_distance: 0,
            text_color: 0xF2F2F2,
            background_color: 0x000000,
            background_opacity: 40,
            show_profile: false,
            show_fps: true,
            show_latency: false,
            show_cpu_temp: true,
            show_cpu_load: true,
            show_cpu_power: false,
            show_gpu_temp: true,
            show_gpu_load: true,
            show_gpu_power: true,
            show_fans: true,
        }
    }
}

impl OverlaySettings {
    pub fn shows(&self, item: OverlayItem) -> bool {
        match item {
            OverlayItem::Profile => self.show_profile,
            OverlayItem::Fps => self.show_fps,
            OverlayItem::Latency => self.show_latency,
            OverlayItem::CpuTemp => self.show_cpu_temp,
            OverlayItem::CpuLoad => self.show_cpu_load,
            OverlayItem::CpuPower => self.show_cpu_power,
            OverlayItem::GpuTemp => self.show_gpu_temp,
            OverlayItem::GpuLoad => self.show_gpu_load,
            OverlayItem::GpuPower => self.show_gpu_power,
            OverlayItem::Fans => self.show_fans,
        }
    }

    pub fn set_shown(&mut self, item: OverlayItem, shown: bool) {
        let field = match item {
            OverlayItem::Profile => &mut self.show_profile,
            OverlayItem::Fps => &mut self.show_fps,
            OverlayItem::Latency => &mut self.show_latency,
            OverlayItem::CpuTemp => &mut self.show_cpu_temp,
            OverlayItem::CpuLoad => &mut self.show_cpu_load,
            OverlayItem::CpuPower => &mut self.show_cpu_power,
            OverlayItem::GpuTemp => &mut self.show_gpu_temp,
            OverlayItem::GpuLoad => &mut self.show_gpu_load,
            OverlayItem::GpuPower => &mut self.show_gpu_power,
            OverlayItem::Fans => &mut self.show_fans,
        };
        *field = shown;
    }

    /// Inside the limits: text size, edge distance, colors and opacity.
    pub fn sanitized(mut self) -> Self {
        self.text_size = self.text_size.clamp(OVERLAY_TEXT_SIZE_MIN, OVERLAY_TEXT_SIZE_MAX);
        self.edge_distance = self.edge_distance.min(OVERLAY_EDGE_DISTANCE_MAX);
        self.text_color &= 0xFF_FFFF;
        self.background_color &= 0xFF_FFFF;
        self.background_opacity = self.background_opacity.min(100);
        self
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fan_control: true,
            start_with_windows: true,
            active: DEFAULT_PLUGGED_PROFILE.into(),
            last_plugged: None,
            last_battery: None,
            last_in_mode: BTreeMap::new(),
            profiles: builtin_profiles(),
            games: Vec::new(),
            overlay: false,
            overlay_settings: OverlaySettings::default(),
            background_relief: true,
            language: Language::Auto,
            shortcuts: Shortcuts::default(),
        }
    }
}

impl Config {
    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    fn profile_mut(&mut self, id: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    /// The profile in use; falls back to the first one if `active` is unknown.
    pub fn active_profile(&self) -> &Profile {
        self.profile(&self.active).unwrap_or(&self.profiles[0])
    }

    pub fn profiles_in(&self, mode: Mode) -> impl Iterator<Item = &Profile> {
        self.profiles.iter().filter(move |p| p.mode == mode)
    }

    /// Makes `id` the active profile and remembers it for the current power source and its mode.
    pub fn select(&mut self, id: &str, on_battery: bool) {
        let Some(mode) = self.profile(id).map(|p| p.mode) else { return };
        self.active = id.into();
        if on_battery {
            self.last_battery = Some(id.into());
        } else {
            self.last_plugged = Some(id.into());
        }
        self.last_in_mode.insert(mode.key().into(), id.into());
    }

    /// Makes `id` the active profile while a game runs: the power-source choices are left alone,
    /// so the app returns to them when the game ends. `remember_in_mode` also makes it the last
    /// profile of its mode (for choices the user made).
    pub fn activate(&mut self, id: &str, remember_in_mode: bool) {
        let Some(mode) = self.profile(id).map(|p| p.mode) else { return };
        self.active = id.into();
        if remember_in_mode {
            self.last_in_mode.insert(mode.key().into(), id.into());
        }
    }

    /// The profile to use for a mode: the last one chosen there, else its first profile.
    pub fn profile_for_mode(&self, mode: Mode) -> Option<String> {
        self.last_in_mode
            .get(mode.key())
            .filter(|id| self.profile(id).is_some_and(|p| p.mode == mode))
            .cloned()
            .or_else(|| self.profiles_in(mode).next().map(|p| p.id.clone()))
    }

    /// The profile to switch to when the power source becomes `on_battery`.
    pub fn profile_for_power(&self, on_battery: bool) -> String {
        let (remembered, fallback) = if on_battery {
            (&self.last_battery, DEFAULT_BATTERY_PROFILE)
        } else {
            (&self.last_plugged, DEFAULT_PLUGGED_PROFILE)
        };
        remembered.as_deref().filter(|id| self.profile(id).is_some()).unwrap_or(fallback).to_string()
    }

    pub fn update_fan(&mut self, id: &str, fan: FanProfile) {
        if let Some(p) = self.profile_mut(id) {
            p.fan = fan.sanitized();
        }
    }

    pub fn update_performance(&mut self, id: &str, performance: PerformanceProfile) {
        if let Some(p) = self.profile_mut(id) {
            p.performance = performance.sanitized();
        }
    }

    /// Copies profile `from` into a new profile of the same mode and returns its id.
    pub fn add_custom(&mut self, from: &str, name: &str) -> Option<String> {
        let source = self.profile(from)?.clone();
        let number = (1..).find(|n| self.profile(&format!("custom-{n}")).is_none())?;
        let id = format!("custom-{number}");
        let profile = Profile { id: id.clone(), name: name.into(), builtin: false, ..source }.sanitized();
        self.profiles.push(profile);
        Some(id)
    }

    /// Deletes a user profile (built-ins cannot be deleted) and returns where to go next.
    pub fn delete_custom(&mut self, id: &str) -> Option<String> {
        let mode = self.profile(id).filter(|p| !p.builtin)?.mode;
        self.profiles.retain(|p| p.id != id);
        for remembered in [&mut self.last_plugged, &mut self.last_battery] {
            if remembered.as_deref() == Some(id) {
                *remembered = None;
            }
        }
        self.last_in_mode.retain(|_, v| v != id);
        for game in &mut self.games {
            if game.profile.as_deref() == Some(id) {
                game.profile = None;
            }
        }
        self.prune_games();
        self.profile_for_mode(mode)
    }

    // --- Games ---

    pub fn game_setting(&self, path: &str) -> Option<&GameSetting> {
        let key = crate::games::normalize(path);
        self.games.iter().find(|g| crate::games::normalize(&g.path) == key)
    }

    fn game_setting_mut(&mut self, path: &str, name: &str) -> &mut GameSetting {
        let key = crate::games::normalize(path);
        let index = match self.games.iter().position(|g| crate::games::normalize(&g.path) == key) {
            Some(index) => index,
            None => {
                self.games.push(GameSetting { path: path.into(), name: name.into(), profile: None, not_a_game: None, manual: false });
                self.games.len() - 1
            }
        };
        &mut self.games[index]
    }

    /// Drops game entries that no longer hold any setting.
    fn prune_games(&mut self) {
        self.games.retain(|g| g.manual || g.profile.is_some() || g.not_a_game.is_some());
    }

    /// Profile to use while the game runs (`None`: the last one used in Game mode).
    pub fn set_game_profile(&mut self, path: &str, name: &str, profile: Option<String>) {
        let profile = profile.filter(|id| self.profile(id).is_some());
        self.game_setting_mut(path, name).profile = profile;
        self.prune_games();
    }

    /// Marks a program as not a game (it never switches profiles) or as a game again.
    pub fn set_not_a_game(&mut self, path: &str, name: &str, not_a_game: bool) {
        let manual = self.game_setting(path).is_some_and(|g| g.manual);
        let default = !manual && crate::games::not_a_game_by_default(path);
        // Store it only when it differs from the default, so the default can still change later.
        self.game_setting_mut(path, name).not_a_game = (not_a_game != default).then_some(not_a_game);
        self.prune_games();
    }

    pub fn is_not_a_game(&self, path: &str) -> bool {
        let setting = self.game_setting(path);
        setting
            .and_then(|g| g.not_a_game)
            .unwrap_or_else(|| !setting.is_some_and(|g| g.manual) && crate::games::not_a_game_by_default(path))
    }

    /// Adds a program by hand; it counts as a game wherever it is installed.
    pub fn add_manual_game(&mut self, program: &str, name: &str) {
        self.game_setting_mut(program, name).manual = true;
    }

    pub fn remove_manual_game(&mut self, program: &str) {
        let key = crate::games::normalize(program);
        self.games.retain(|g| !(g.manual && crate::games::normalize(&g.path) == key));
    }

    /// The profile to use while a game runs: its own one, else the last one used in Game mode.
    pub fn profile_for_game(&self, path: &str) -> Option<String> {
        self.game_setting(path)
            .and_then(|g| g.profile.clone())
            .filter(|id| self.profile(id).is_some())
            .or_else(|| self.profile_for_mode(Mode::Game))
    }

    /// Restores a built-in profile's default values.
    pub fn reset_builtin(&mut self, id: &str) {
        if let Some(default) = builtin_profiles().into_iter().find(|p| p.id == id) {
            if let Some(p) = self.profile_mut(id) {
                *p = default;
            }
        }
    }

    pub fn rename(&mut self, id: &str, name: &str) {
        if let Some(p) = self.profile_mut(id) {
            if !p.builtin {
                p.name = name.into();
                *p = p.clone().sanitized();
            }
        }
    }

    fn path() -> Option<PathBuf> {
        crate::paths::settings_dir().map(|dir| dir.join("config.toml"))
    }

    /// Clamps every value and makes sure all built-in profiles exist and `active` is valid.
    fn repaired(mut self) -> Self {
        let defaults = builtin_profiles();
        for default in &defaults {
            if self.profile(&default.id).is_none() {
                self.profiles.push(default.clone());
            }
        }
        // Settings saved before the overheat boost existed have none (0): take the default of the
        // same built-in profile, or of the first built-in profile of the same mode.
        for p in self.profiles.iter_mut().filter(|p| p.fan.boost_rpm == 0) {
            let default = defaults.iter().find(|d| d.id == p.id).or_else(|| defaults.iter().find(|d| d.mode == p.mode));
            if let Some(d) = default {
                p.fan.boost_rpm = d.fan.boost_rpm;
            }
        }
        self.profiles = self.profiles.into_iter().map(Profile::sanitized).collect();
        // Keep the built-in order first, user profiles after, each group in creation order.
        let order = builtin_profiles();
        self.profiles.sort_by_key(|p| order.iter().position(|b| b.id == p.id).unwrap_or(usize::MAX));
        if self.profile(&self.active).is_none() {
            self.active = DEFAULT_PLUGGED_PROFILE.into();
        }
        self.overlay_settings = self.overlay_settings.sanitized();
        self.shortcuts = self.shortcuts.sanitized();
        self
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| toml::from_str::<Config>(&text).ok())
            .unwrap_or_default()
            .repaired()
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
    fn fan_limits_are_clamped() {
        let p = FanProfile { min_rpm: 0, max_rpm: 9000, start_c: 10, full_c: 200, boost_rpm: 0 }.sanitized();
        assert_eq!(
            p,
            FanProfile { min_rpm: FAN_RPM_MIN, max_rpm: FAN_RPM_MAX, start_c: START_TEMP_MIN, full_c: FULL_TEMP_MAX, boost_rpm: FAN_RPM_MAX }
        );
        let q = FanProfile { min_rpm: 4000, max_rpm: 3000, start_c: 80, full_c: 70, boost_rpm: 1000 }.sanitized();
        assert!(q.max_rpm >= q.min_rpm && q.full_c >= q.start_c + FULL_TEMP_GAP);
        assert_eq!(q.boost(), None, "a boost below the ceiling means off");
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
            gpu_core_offset_mhz: 503,
            gpu_memory_offset_mhz: -80,
            cpu_turbo: true,
            cpu_max_mhz: 3549,
        }
        .sanitized();
        assert_eq!(p.cpu_max_mhz, 3500, "rounded to a 100 MHz step");
        assert_eq!(p.gpu_offsets(), (GPU_CORE_OFFSET_MAX_MHZ, GPU_MEMORY_OFFSET_MIN_MHZ));
        assert_eq!(PerformanceProfile { gpu_core_offset_mhz: -47, gpu_memory_offset_mhz: 520, ..p }.sanitized().gpu_offsets(), (-45, 500));
        assert_eq!(p.cpu_power_w, CPU_POWER_MAX_W);
        assert_eq!(p.cpu_temp_c, CPU_TEMP_MAX_C);
        assert_eq!(p.gpu_target_c, GPU_TARGET_MAX_C);
        assert_eq!(p.gpu_clock_limit_mhz, GPU_CLOCK_MIN_MHZ);
    }

    #[test]
    fn builtin_profiles_are_already_within_limits() {
        for p in builtin_profiles() {
            assert_eq!(p.clone().sanitized(), p, "{}", p.id);
        }
    }

    #[test]
    fn power_source_remembers_last_choice() {
        let mut c = Config::default();
        assert_eq!(c.profile_for_power(true), DEFAULT_BATTERY_PROFILE);
        assert_eq!(c.profile_for_power(false), DEFAULT_PLUGGED_PROFILE);
        c.select("max", true);
        c.select("game-gpu", false);
        assert_eq!(c.profile_for_power(true), "max");
        assert_eq!(c.profile_for_power(false), "game-gpu");
    }

    #[test]
    fn mode_returns_last_profile_used_there() {
        let mut c = Config::default();
        assert_eq!(c.profile_for_mode(Mode::Game).as_deref(), Some("game-cpu"));
        c.select("game-gpu", false);
        assert_eq!(c.profile_for_mode(Mode::Game).as_deref(), Some("game-gpu"));
    }

    #[test]
    fn custom_profiles_copy_reset_and_delete() {
        let mut c = Config::default();
        let id = c.add_custom("game-cpu", "CS2").unwrap();
        assert_eq!(c.profile(&id).unwrap().mode, Mode::Game);
        assert_eq!(c.profile(&id).unwrap().performance, c.profile("game-cpu").unwrap().performance);
        c.select(&id, false);
        assert_eq!(c.delete_custom(&id).as_deref(), Some("game-cpu"));
        assert!(c.profile(&id).is_none());
        assert_eq!(c.profile_for_power(false), DEFAULT_PLUGGED_PROFILE);
        assert!(c.delete_custom("max").is_none(), "built-ins cannot be deleted");

        c.update_performance("max", PerformanceProfile { cpu_power_w: 20, ..c.profile("max").unwrap().performance });
        c.reset_builtin("max");
        assert_eq!(c.profile("max").unwrap().performance.cpu_power_w, 65);
    }

    #[test]
    fn old_or_partial_config_is_repaired() {
        let old = "active = \"Game\"\nfan_control = true\n[quiet]\nmin_rpm = 2000\nmax_rpm = 3000\nstart_c = 60\nfull_c = 88\n";
        let config = toml::from_str::<Config>(old).unwrap().repaired();
        assert_eq!(config.profiles.len(), builtin_profiles().len());
        assert_eq!(config.active, DEFAULT_PLUGGED_PROFILE);
    }

    #[test]
    fn settings_from_before_the_boost_get_its_default() {
        let mut config = Config::default();
        let id = config.add_custom("game-gpu", "Cyberpunk").unwrap();
        let text = toml::to_string_pretty(&config).unwrap();
        let old: String = text.lines().filter(|l| !l.starts_with("boost_rpm")).map(|l| format!("{l}\n")).collect();
        assert_ne!(old, text, "the test must actually remove the field");
        let repaired = toml::from_str::<Config>(&old).unwrap().repaired();
        assert_eq!(repaired.profile("game-gpu").unwrap().fan.boost(), Some(5200));
        assert_eq!(repaired.profile(&id).unwrap().fan.boost(), Some(5200));
        assert_eq!(repaired.profile("quiet-battery").unwrap().fan.boost(), None);
    }

    #[test]
    fn games_use_their_own_profile_or_game_mode() {
        let mut c = Config::default();
        let cyberpunk = r"D:\SteamLibrary\steamapps\common\Cyberpunk 2077";
        c.select("game-gpu", false);
        assert_eq!(c.profile_for_game(cyberpunk).as_deref(), Some("game-gpu"), "last used in Game mode");
        c.set_game_profile(cyberpunk, "Cyberpunk 2077", Some("max".into()));
        assert_eq!(c.profile_for_game(&cyberpunk.to_uppercase()).as_deref(), Some("max"), "paths compare case-insensitively");
        c.set_game_profile(cyberpunk, "Cyberpunk 2077", None);
        assert!(c.games.is_empty(), "an entry without settings is not kept");

        let id = c.add_custom("game-cpu", "CS2").unwrap();
        c.set_game_profile(cyberpunk, "Cyberpunk 2077", Some(id.clone()));
        c.delete_custom(&id);
        assert_eq!(c.profile_for_game(cyberpunk).as_deref(), Some("game-gpu"), "deleted profile falls back");
    }

    #[test]
    fn not_a_game_defaults_and_overrides() {
        let mut c = Config::default();
        let lossless = r"C:\Program Files (x86)\Steam\steamapps\common\Lossless Scaling";
        let game = r"C:\Program Files (x86)\Steam\steamapps\common\Rust";
        assert!(c.is_not_a_game(lossless));
        assert!(!c.is_not_a_game(game));
        c.set_not_a_game(lossless, "Lossless Scaling", false);
        assert!(!c.is_not_a_game(lossless));
        c.set_not_a_game(lossless, "Lossless Scaling", true);
        assert!(c.is_not_a_game(lossless));
        assert!(c.games.is_empty(), "back to the default: nothing stored");
        c.set_not_a_game(game, "Rust", true);
        assert!(c.is_not_a_game(game));

        let tool = r"C:\Tools\emulator.exe";
        c.add_manual_game(tool, "emulator.exe");
        assert!(!c.is_not_a_game(tool));
        c.remove_manual_game(tool);
        assert!(c.game_setting(tool).is_none());
    }

    #[test]
    fn game_switch_leaves_power_choices_alone() {
        let mut c = Config::default();
        c.select("balanced-plugged", false);
        c.activate("max", false);
        assert_eq!(c.active, "max");
        assert_eq!(c.profile_for_power(false), "balanced-plugged");
        assert_eq!(c.profile_for_mode(Mode::Max).as_deref(), Some("max"));
        c.activate("game-gpu", true);
        assert_eq!(c.profile_for_mode(Mode::Game).as_deref(), Some("game-gpu"));
    }

    #[test]
    fn config_round_trips_through_toml() {
        let mut config = Config::default();
        config.add_custom("quiet-plugged", "Night");
        config.set_game_profile(r"D:\Games\Some Game", "Some Game", Some("max".into()));
        config.set_not_a_game(r"D:\Games\Tool", "Tool", true);
        config.add_manual_game(r"C:\Tools\emulator.exe", "emulator.exe");
        config.overlay_settings.corner = OverlayCorner::BottomCenter;
        config.overlay_settings.set_shown(OverlayItem::CpuPower, true);
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn overlay_settings_have_defaults_and_limits() {
        // Settings saved before the overlay could be styled get the compact default.
        let c: Config = toml::from_str("overlay = true").unwrap();
        assert_eq!(c.repaired().overlay_settings, OverlaySettings::default());

        let wild = OverlaySettings { edge_distance: 99, text_size: 200, text_color: 0xFF12_3456, background_opacity: 150, ..Default::default() };
        let tidy = wild.sanitized();
        assert_eq!(tidy.text_size, OVERLAY_TEXT_SIZE_MAX);
        assert_eq!(tidy.edge_distance, OVERLAY_EDGE_DISTANCE_MAX);
        assert_eq!(tidy.text_color, 0x12_3456);
        assert_eq!(tidy.background_opacity, 100);

        for (i, corner) in OverlayCorner::ALL.iter().enumerate() {
            assert_eq!(OverlayCorner::from_index(i as i32), *corner);
        }
        assert_eq!(OverlayCorner::from_index(9), OverlayCorner::TopLeft);
        assert!(OverlayCorner::TopRight.is_top() && !OverlayCorner::BottomLeft.is_top());
        assert_eq!(OverlayCorner::BottomCenter.column(), 1);

        let mut s = OverlaySettings::default();
        for item in OverlayItem::ALL {
            s.set_shown(item, false);
            assert!(!s.shows(item));
        }
    }

    #[test]
    fn a_shortcut_moves_to_its_new_action_and_bad_ones_are_repaired() {
        let mut s = Shortcuts::default();
        s.set(1, Shortcut::parse("Ctrl+Shift+O"));
        assert_eq!((s.overlay.as_str(), s.menu.as_str()), ("", "Ctrl+Shift+O"));
        s.set(0, None);
        assert_eq!(s.overlay, "");

        let mut c = Config::default();
        c.shortcuts.quiet = "nonsense".into();
        c.shortcuts.max = "ctrl+shift+m".into();
        c.shortcuts.game = String::new();
        let c = c.repaired();
        assert_eq!(c.shortcuts.quiet, "Ctrl+Shift+1");
        assert_eq!(c.shortcuts.max, "");
        assert_eq!(c.shortcuts.game, "");
    }
}
