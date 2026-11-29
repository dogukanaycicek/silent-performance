//! GPU temperature target: instead of letting the BIOS cut the GPU hard at 87 °C, lower its clock
//! limit in small steps while it is above the target and raise it again once it has cooled down.
//! Pure state machine, called once per second; the controller applies the result through NVML.

use crate::config::GPU_CLOCK_MAX_MHZ;

const STEP_MHZ: u32 = 50;
/// Never cap below this; the BIOS 87 °C protection stays as the last line of defence.
const FLOOR_MHZ: u32 = 900;
const DOWN_EVERY_S: u32 = 2;
const UP_EVERY_S: u32 = 3;
/// Raise the cap again only once the GPU is this far below the target (avoids see-sawing).
const HYSTERESIS_C: f32 = 3.0;

#[derive(Debug, Default)]
pub struct GpuLimiter {
    thermal_cap: Option<u32>,
    since_change_s: u32,
}

impl GpuLimiter {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Clock reduction caused by the temperature target, if any.
    pub fn thermal_cap(&self) -> Option<u32> {
        self.thermal_cap
    }

    /// One step per second. Returns the clock limit to apply: `None` means no limit.
    pub fn tick(&mut self, temp_c: f32, target_c: u32, user_limit: Option<u32>, current_mhz: u32) -> Option<u32> {
        self.since_change_s = self.since_change_s.saturating_add(1);
        let ceiling = user_limit.unwrap_or(GPU_CLOCK_MAX_MHZ);
        let target = target_c as f32;

        if temp_c > target && self.since_change_s >= DOWN_EVERY_S {
            // Start just below the clock the GPU is running at, so the first step has an effect.
            let start = self.thermal_cap.unwrap_or_else(|| current_mhz.min(ceiling));
            self.thermal_cap = Some(start.saturating_sub(STEP_MHZ).max(FLOOR_MHZ));
            self.since_change_s = 0;
        } else if temp_c <= target - HYSTERESIS_C && self.since_change_s >= UP_EVERY_S {
            if let Some(cap) = self.thermal_cap {
                let raised = cap + STEP_MHZ;
                self.thermal_cap = (raised < ceiling).then_some(raised);
                self.since_change_s = 0;
            }
        }

        match (self.thermal_cap, user_limit) {
            (Some(cap), _) => Some(cap.min(ceiling)),
            (None, limit) => limit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_cap_when_cool() {
        let mut g = GpuLimiter::default();
        for _ in 0..10 {
            assert_eq!(g.tick(70.0, 85, None, 1650), None);
        }
    }

    #[test]
    fn user_limit_applies_without_heat() {
        let mut g = GpuLimiter::default();
        assert_eq!(g.tick(60.0, 85, Some(1500), 1400), Some(1500));
    }

    #[test]
    fn steps_down_while_hot_and_back_up_when_cool() {
        let mut g = GpuLimiter::default();
        let mut cap = None;
        for _ in 0..6 {
            cap = g.tick(87.0, 85, None, 1650);
        }
        assert_eq!(cap, Some(1500), "three 50 MHz steps in six seconds");
        for _ in 0..60 {
            cap = g.tick(78.0, 85, None, 1500);
        }
        assert_eq!(cap, None, "cap removed after cooling down");
    }

    #[test]
    fn holds_inside_hysteresis_band() {
        let mut g = GpuLimiter::default();
        for _ in 0..2 {
            g.tick(86.0, 85, None, 1650);
        }
        let held = g.thermal_cap();
        for _ in 0..10 {
            g.tick(84.0, 85, None, 1600);
        }
        assert_eq!(g.thermal_cap(), held);
    }

    #[test]
    fn never_below_floor() {
        let mut g = GpuLimiter::default();
        let mut cap = None;
        for _ in 0..200 {
            cap = g.tick(95.0, 85, None, 1650);
        }
        assert_eq!(cap, Some(FLOOR_MHZ));
    }
}
