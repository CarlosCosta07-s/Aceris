//! Automatic performance governor.
//!
//! Chooses the per-frame instruction budget from what the host actually
//! manages, instead of a fixed number the user has to tune. It never reads the
//! clock itself: the frontend reports measured host time, so the logic is
//! deterministic and unit-testable. Thermal and battery hints are optional
//! inputs from the frontend (Android thermal status, desktop power source).

/// Lowest budget ever used, so the guest always makes progress.
pub const MIN_BUDGET: usize = 50_000;
/// Highest budget; guests do not need more than real-time speed.
pub const MAX_BUDGET: usize = 4_000_000;
/// Nanoseconds in one 60 Hz frame.
pub const FRAME_NANOS: u64 = 16_666_667;

/// Host conditions that make the governor leave more headroom.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct HostHints {
    /// 0 = normal, 1 = light, 2 = moderate, 3 = severe throttling.
    pub thermal_level: u8,
    /// Battery saver on, or running on battery with a low charge.
    pub battery_saver: bool,
}

/// What the frontend measured for one emulated frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameObservation {
    /// Host time spent running the guest (not presenting), in nanoseconds.
    pub emulation_nanos: u64,
    pub instructions: u64,
    /// The guest stopped before the budget ran out (idle, waiting for vblank).
    pub guest_idle: bool,
}

#[derive(Clone, Debug)]
pub struct PerformanceGovernor {
    budget: usize,
    /// Smoothed host nanoseconds per guest instruction.
    nanos_per_instruction: f64,
    hints: HostHints,
}

impl Default for PerformanceGovernor {
    fn default() -> Self {
        Self::new()
    }
}

impl PerformanceGovernor {
    pub fn new() -> Self {
        Self {
            budget: crate::DEFAULT_FRAME_INSTRUCTION_BUDGET,
            nanos_per_instruction: 0.0,
            hints: HostHints::default(),
        }
    }

    pub fn set_hints(&mut self, hints: HostHints) {
        self.hints = HostHints {
            thermal_level: hints.thermal_level.min(3),
            ..hints
        };
    }

    pub fn hints(&self) -> HostHints {
        self.hints
    }

    /// Instruction budget for the next frame.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Fraction of a frame the host may spend on emulation, in percent.
    pub fn utilization_percent(&self) -> u64 {
        let base = match self.hints.thermal_level {
            0 => 85,
            1 => 75,
            2 => 55,
            _ => 40,
        };
        if self.hints.battery_saver {
            base * 80 / 100
        } else {
            base
        }
    }

    /// Records a finished frame and returns the nanoseconds the frontend
    /// should sleep so the CPU can idle instead of spinning.
    pub fn finish_frame(&mut self, frame: FrameObservation, elapsed_nanos: u64) -> u64 {
        if frame.instructions >= 10_000 && frame.emulation_nanos > 0 {
            let sample = frame.emulation_nanos as f64 / frame.instructions as f64;
            self.nanos_per_instruction = if self.nanos_per_instruction == 0.0 {
                sample
            } else {
                self.nanos_per_instruction * 0.8 + sample * 0.2
            };
        }
        // An idle guest says nothing about speed; keep the budget as is.
        if !frame.guest_idle && self.nanos_per_instruction > 0.0 {
            let allowed = (FRAME_NANOS * self.utilization_percent() / 100) as f64;
            let wanted = allowed / self.nanos_per_instruction;
            let current = self.budget as f64;
            let next = wanted.clamp(current * 0.7, current * 1.25);
            self.budget = (next as usize).clamp(MIN_BUDGET, MAX_BUDGET);
        } else if frame.guest_idle && self.budget < MAX_BUDGET {
            // The guest finished early; probe a little higher next time.
            self.budget = ((self.budget as f64 * 1.1) as usize).clamp(MIN_BUDGET, MAX_BUDGET);
        }
        FRAME_NANOS.saturating_sub(elapsed_nanos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy(governor: &mut PerformanceGovernor, nanos_per_instruction: f64) {
        let instructions = governor.budget() as u64;
        let observation = FrameObservation {
            emulation_nanos: (instructions as f64 * nanos_per_instruction) as u64,
            instructions,
            guest_idle: false,
        };
        governor.finish_frame(observation, observation.emulation_nanos);
    }

    #[test]
    fn budget_converges_to_the_host_speed() {
        let mut governor = PerformanceGovernor::new();
        for _ in 0..60 {
            busy(&mut governor, 25.0);
        }
        let expected = (FRAME_NANOS * 85 / 100) as f64 / 25.0;
        let ratio = governor.budget() as f64 / expected;
        assert!((0.95..=1.05).contains(&ratio), "ratio {ratio}");
    }

    #[test]
    fn faster_host_gets_a_larger_budget_up_to_the_cap() {
        let mut slow = PerformanceGovernor::new();
        let mut fast = PerformanceGovernor::new();
        for _ in 0..60 {
            busy(&mut slow, 50.0);
            busy(&mut fast, 2.0);
        }
        assert!(fast.budget() > slow.budget());
        assert!(fast.budget() <= MAX_BUDGET);
        assert!(slow.budget() >= MIN_BUDGET);
    }

    #[test]
    fn thermal_and_battery_hints_reduce_the_budget() {
        let settle = |hints| {
            let mut governor = PerformanceGovernor::new();
            governor.set_hints(hints);
            for _ in 0..80 {
                busy(&mut governor, 10.0);
            }
            governor.budget()
        };
        let normal = settle(HostHints::default());
        let warm = settle(HostHints {
            thermal_level: 2,
            battery_saver: false,
        });
        let hot = settle(HostHints {
            thermal_level: 3,
            battery_saver: true,
        });
        assert!(warm < normal && hot < warm, "{normal} {warm} {hot}");
    }

    #[test]
    fn budget_changes_gradually() {
        let mut governor = PerformanceGovernor::new();
        let before = governor.budget();
        busy(&mut governor, 1000.0);
        assert!(governor.budget() as f64 >= before as f64 * 0.69);
    }

    #[test]
    fn idle_frames_sleep_the_rest_of_the_frame() {
        let mut governor = PerformanceGovernor::new();
        let observation = FrameObservation {
            emulation_nanos: 2_000_000,
            instructions: 5_000,
            guest_idle: true,
        };
        assert_eq!(
            governor.finish_frame(observation, 3_000_000),
            FRAME_NANOS - 3_000_000
        );
        assert_eq!(governor.finish_frame(observation, FRAME_NANOS * 2), 0);
    }

    #[test]
    fn thermal_level_is_clamped() {
        let mut governor = PerformanceGovernor::new();
        governor.set_hints(HostHints {
            thermal_level: 9,
            battery_saver: false,
        });
        assert_eq!(governor.hints().thermal_level, 3);
    }
}
