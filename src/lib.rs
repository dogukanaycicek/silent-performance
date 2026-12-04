//! Core of Silent Performance: hardware access, sensors, fan logic and settings.
//! The binary (`main.rs`) only adds the window and tray, so these modules can be unit tested
//! without the administrator manifest the app carries.

pub mod autostart;
pub mod background;
pub mod config;
pub mod controller;
pub mod cpu_clock;
pub mod device;
pub mod fan;
pub mod fps;
pub mod games;
pub mod gpu_limit;
pub mod gpu_power;
pub mod hotkeys;
pub mod hp_bios;
pub mod i18n;
pub mod log;
pub mod overlay;
pub mod paths;
pub mod pawnio;
pub mod power;
pub mod ryzen;
pub mod sensors;
pub mod system_check;
pub mod tray;
pub mod watchdog;
