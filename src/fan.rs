//! Fan curve logic. Pure state machine, called once per second; the controller turns its
//! commands into BIOS calls. Kept free of I/O so it can be unit tested.

use crate::config::FanProfile;
use crate::hp_bios::{MAX_FAN_LEVEL, MIN_FAN_LEVEL};

/// How strongly a new temperature reading moves the smoothed value (0..1). Ryzen temperature
/// jumps for a second or two at light load; smoothing keeps the fans from reacting to it.
const SMOOTHING: f32 = 0.35;
const RAMP_UP_RPM_PER_S: f32 = 300.0;
const RAMP_DOWN_RPM_PER_S: f32 = 100.0;
/// The target must stay lower for this long before the fans start slowing down.
const DOWN_HOLD_S: u32 = 8;
/// The level is repeated this often, soon enough to end a change made by other software. Repeating
/// it does not extend the BIOS's ~120 s manual-fan countdown: only setting the BIOS thermal mode
/// does, which the controller does every `BIOS_MODE_REFRESH_S`. OMEN Gaming Hub hands the fans to
/// BIOS automatic control during games, and the BIOS then runs them up to ~5400 rpm; the fans need
/// about 6 s to speed up, so a 2 s repeat takes them back before they have gained much speed. The
/// fan levels read back from the BIOS jitter too much to detect the change itself. The cost is one
/// BIOS call every 2 s (showing the fan speeds takes two every second).
const RESEND_S: u32 = 2;

const EMERGENCY_CPU_C: f32 = 100.0;
const EMERGENCY_GPU_C: f32 = 86.0;
const EMERGENCY_SAMPLES: u32 = 3;
const RECOVER_CPU_C: f32 = 88.0;
const RECOVER_GPU_C: f32 = 80.0;
const RECOVER_SAMPLES: u32 = 10;

/// Overheat boost: the GPU must sit at or above its temperature target, with the clock limit
/// already working, for this long before the fans may go above the profile's ceiling.
const BOOST_AFTER_S: u32 = 10;
/// A boost lasts at most this long...
const BOOST_MAX_S: u32 = 45;
/// ...and is followed by this rest, so it can never become the normal fan speed.
const BOOST_REST_S: u32 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FanCommand {
    None,
    SetLevels(u8, u8),
    MaxOn,
    MaxOff,
}

#[derive(Debug, Default)]
pub struct FanController {
    smoothed_c: Option<f32>,
    current_rpm: f32,
    lower_for_s: u32,
    last_level: Option<u8>,
    since_send_s: u32,
    emergency: bool,
    hot_samples: u32,
    cool_samples: u32,
}

/// Target rpm for a temperature on the profile's curve, rounded to 100 rpm.
pub fn curve_rpm(profile: &FanProfile, temp_c: f32) -> u32 {
    let (start, full) = (profile.start_c as f32, profile.full_c as f32);
    let ratio = ((temp_c - start) / (full - start)).clamp(0.0, 1.0);
    let rpm = profile.min_rpm as f32 + ratio * (profile.max_rpm - profile.min_rpm) as f32;
    ((rpm / 100.0).round() as u32) * 100
}

impl FanController {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Sends the level again at the next tick, for when other software may have changed the fans.
    pub fn resend_now(&mut self) {
        self.since_send_s = RESEND_S;
    }

    pub fn in_emergency(&self) -> bool {
        self.emergency
    }

    /// Fan speed the controller is currently aiming for (rpm).
    pub fn target_rpm(&self) -> u32 {
        if self.emergency { (MAX_FAN_LEVEL as u32) * 100 } else { self.current_rpm as u32 }
    }

    /// One step per second. `boost` lets the fans run up to the profile's boost speed (see [`FanBoost`]).
    pub fn tick(&mut self, profile: &FanProfile, cpu_c: Option<f32>, gpu_c: Option<f32>, boost: bool) -> FanCommand {
        let cpu = cpu_c.unwrap_or(0.0);
        let gpu = gpu_c.unwrap_or(0.0);

        // Safety first: sustained critical temperatures switch the fans to full speed.
        if cpu >= EMERGENCY_CPU_C || gpu >= EMERGENCY_GPU_C {
            self.hot_samples += 1;
        } else {
            self.hot_samples = 0;
        }
        if cpu < RECOVER_CPU_C && gpu < RECOVER_GPU_C {
            self.cool_samples += 1;
        } else {
            self.cool_samples = 0;
        }
        if !self.emergency && self.hot_samples >= EMERGENCY_SAMPLES {
            self.emergency = true;
            self.since_send_s = 0;
            return FanCommand::MaxOn;
        }
        if self.emergency {
            if self.cool_samples >= RECOVER_SAMPLES {
                self.emergency = false;
                self.last_level = None;
                return FanCommand::MaxOff;
            }
            self.since_send_s += 1;
            if self.since_send_s >= RESEND_S {
                self.since_send_s = 0;
                return FanCommand::MaxOn;
            }
            return FanCommand::None;
        }

        // Without any temperature reading, run at the profile's ceiling.
        let hottest = match (cpu_c, gpu_c) {
            (None, None) => None,
            _ => Some(cpu.max(gpu)),
        };
        let target = match hottest {
            Some(t) => {
                let smoothed = match self.smoothed_c {
                    Some(s) => s + SMOOTHING * (t - s),
                    None => t,
                };
                self.smoothed_c = Some(smoothed);
                curve_rpm(profile, smoothed) as f32
            }
            None => profile.max_rpm as f32,
        };
        let target = match profile.boost() {
            Some(boost_rpm) if boost => target.max(boost_rpm as f32),
            _ => target,
        };

        if self.last_level.is_none() && self.current_rpm == 0.0 {
            self.current_rpm = target;
        } else if target > self.current_rpm {
            self.current_rpm = (self.current_rpm + RAMP_UP_RPM_PER_S).min(target);
            self.lower_for_s = 0;
        } else if target < self.current_rpm {
            self.lower_for_s += 1;
            if self.lower_for_s >= DOWN_HOLD_S {
                self.current_rpm = (self.current_rpm - RAMP_DOWN_RPM_PER_S).max(target);
            }
        } else {
            self.lower_for_s = 0;
        }

        let level = ((self.current_rpm / 100.0).round() as u8).clamp(MIN_FAN_LEVEL, MAX_FAN_LEVEL);
        self.since_send_s += 1;
        if self.last_level != Some(level) || self.since_send_s >= RESEND_S {
            self.last_level = Some(level);
            self.since_send_s = 0;
            return FanCommand::SetLevels(level, level);
        }
        FanCommand::None
    }
}

/// Decides when the fans may briefly go above the profile's ceiling: only after the GPU has stayed
/// at its temperature target for a while although its clock is already being lowered, for at most
/// [`BOOST_MAX_S`] seconds, and then not again for [`BOOST_REST_S`] seconds.
#[derive(Debug, Default)]
pub struct FanBoost {
    hot_for_s: u32,
    /// Seconds into the current boost.
    active_for_s: Option<u32>,
    rest_left_s: u32,
}

impl FanBoost {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn active(&self) -> bool {
        self.active_for_s.is_some()
    }

    /// One step per second. `gpu_held_hot`: the clock limit is working and the GPU is still at or
    /// above its target. Returns whether the boost is on for this second.
    pub fn tick(&mut self, gpu_held_hot: bool) -> bool {
        if let Some(seconds) = self.active_for_s {
            if !gpu_held_hot || seconds >= BOOST_MAX_S {
                self.active_for_s = None;
                self.hot_for_s = 0;
                self.rest_left_s = BOOST_REST_S;
                return false;
            }
            self.active_for_s = Some(seconds + 1);
            return true;
        }
        if self.rest_left_s > 0 {
            self.rest_left_s -= 1;
            return false;
        }
        self.hot_for_s = if gpu_held_hot { self.hot_for_s + 1 } else { 0 };
        if self.hot_for_s >= BOOST_AFTER_S {
            self.active_for_s = Some(1);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME: FanProfile = FanProfile { min_rpm: 2500, max_rpm: 4500, start_c: 62, full_c: 86, boost_rpm: 5200 };

    #[test]
    fn curve_is_flat_outside_and_linear_inside() {
        assert_eq!(curve_rpm(&GAME, 40.0), 2500);
        assert_eq!(curve_rpm(&GAME, 74.0), 3500);
        assert_eq!(curve_rpm(&GAME, 99.0), 4500);
    }

    #[test]
    fn first_tick_sends_the_curve_value() {
        let mut fan = FanController::default();
        assert_eq!(fan.tick(&GAME, Some(74.0), Some(60.0), false), FanCommand::SetLevels(35, 35));
    }

    #[test]
    fn never_sends_level_zero() {
        let quiet = FanProfile { min_rpm: 1500, max_rpm: 2000, start_c: 60, full_c: 80, boost_rpm: 2000 };
        let mut fan = FanController::default();
        match fan.tick(&quiet, Some(30.0), Some(30.0), false) {
            FanCommand::SetLevels(a, b) => assert!(a >= MIN_FAN_LEVEL && b >= MIN_FAN_LEVEL),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn short_spike_does_not_reach_full_speed() {
        let mut fan = FanController::default();
        fan.tick(&GAME, Some(60.0), Some(55.0), false);
        fan.tick(&GAME, Some(92.0), Some(55.0), false);
        assert!(fan.target_rpm() < 3400, "target {} after one spike", fan.target_rpm());
    }

    #[test]
    fn slows_down_only_after_hold_time() {
        let mut fan = FanController::default();
        for _ in 0..30 {
            fan.tick(&GAME, Some(86.0), Some(70.0), false);
        }
        let high = fan.target_rpm();
        for _ in 0..(DOWN_HOLD_S - 1) {
            fan.tick(&GAME, Some(50.0), Some(50.0), false);
        }
        assert_eq!(fan.target_rpm(), high);
        fan.tick(&GAME, Some(50.0), Some(50.0), false);
        assert!(fan.target_rpm() < high);
    }

    #[test]
    fn repeats_level_before_bios_timeout() {
        let mut fan = FanController::default();
        fan.tick(&GAME, Some(70.0), Some(60.0), false);
        let mut sent = false;
        for _ in 0..RESEND_S {
            if let FanCommand::SetLevels(..) = fan.tick(&GAME, Some(70.0), Some(60.0), false) {
                sent = true;
            }
        }
        assert!(sent);
    }

    #[test]
    fn emergency_needs_sustained_heat_and_recovers() {
        let mut fan = FanController::default();
        fan.tick(&GAME, Some(70.0), Some(60.0), false);
        assert_ne!(fan.tick(&GAME, Some(97.0), Some(60.0), false), FanCommand::MaxOn, "97 °C is below the limit");
        assert_ne!(fan.tick(&GAME, Some(101.0), Some(60.0), false), FanCommand::MaxOn);
        assert_ne!(fan.tick(&GAME, Some(101.0), Some(60.0), false), FanCommand::MaxOn);
        assert_eq!(fan.tick(&GAME, Some(101.0), Some(60.0), false), FanCommand::MaxOn);
        assert!(fan.in_emergency());
        let mut last = FanCommand::None;
        for _ in 0..RECOVER_SAMPLES {
            last = fan.tick(&GAME, Some(70.0), Some(60.0), false);
        }
        assert_eq!(last, FanCommand::MaxOff);
        assert!(matches!(fan.tick(&GAME, Some(70.0), Some(60.0), false), FanCommand::SetLevels(..)));
    }

    #[test]
    fn boost_raises_the_ceiling_only_while_on() {
        let mut fan = FanController::default();
        for _ in 0..30 {
            fan.tick(&GAME, Some(70.0), Some(85.0), false);
        }
        assert_eq!(fan.target_rpm(), 4400);
        for _ in 0..10 {
            fan.tick(&GAME, Some(70.0), Some(85.0), true);
        }
        assert_eq!(fan.target_rpm(), 5200);
        let quiet = FanProfile { min_rpm: 1500, max_rpm: 2500, start_c: 60, full_c: 90, boost_rpm: 2500 };
        let mut fan = FanController::default();
        fan.tick(&quiet, Some(95.0), Some(84.0), true);
        assert_eq!(fan.target_rpm(), 2500, "a profile without boost ignores it");
    }

    #[test]
    fn boost_needs_sustained_heat_is_short_and_rests() {
        let mut boost = FanBoost::default();
        for _ in 0..(BOOST_AFTER_S - 1) {
            assert!(!boost.tick(true));
        }
        assert!(boost.tick(true), "starts after {BOOST_AFTER_S} s");
        let mut on_for = 1;
        while boost.tick(true) {
            on_for += 1;
        }
        assert_eq!(on_for, BOOST_MAX_S, "stops after {BOOST_MAX_S} s even if still hot");
        for _ in 0..(BOOST_REST_S + BOOST_AFTER_S - 1) {
            assert!(!boost.tick(true), "no new boost during the rest");
        }
        assert!(boost.tick(true), "may boost again after resting");
    }

    #[test]
    fn boost_ends_when_the_gpu_cools() {
        let mut boost = FanBoost::default();
        for _ in 0..BOOST_AFTER_S {
            boost.tick(true);
        }
        assert!(boost.active());
        assert!(!boost.tick(false));
        assert!(!boost.active());
    }

    #[test]
    fn short_heat_does_not_boost() {
        let mut boost = FanBoost::default();
        for _ in 0..5 {
            for _ in 0..(BOOST_AFTER_S - 1) {
                assert!(!boost.tick(true));
            }
            assert!(!boost.tick(false));
        }
    }
}
