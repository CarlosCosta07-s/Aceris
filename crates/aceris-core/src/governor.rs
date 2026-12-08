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

/// Maps a die temperature (millidegrees Celsius) to throttling levels 0–3.
pub fn thermal_level_from_millicelsius(temperature: Option<i64>) -> u8 {
    match temperature {
        Some(value) if value >= 95_000 => 3,
        Some(value) if value >= 85_000 => 2,
        Some(value) if value >= 75_000 => 1,
        _ => 0,
    }
}

/// Maps a battery/skin temperature (tenths of a degree Celsius, as Android
/// exposes `power_supply/*/temp`) to throttling levels 0–3. Batteries run far
/// cooler than a die, so the thresholds are lower.
pub fn thermal_level_from_battery_decicelsius(temperature: Option<i64>) -> u8 {
    match temperature {
        Some(value) if value >= 460 => 3,
        Some(value) if value >= 430 => 2,
        Some(value) if value >= 400 => 1,
        _ => 0,
    }
}

/// Normalizes a thermal-zone reading to millidegrees. Zones normally report
/// millidegrees; a few report whole degrees, and garbage is dropped.
fn normalize_zone_reading(raw: i64) -> Option<i64> {
    match raw {
        value if (1..200).contains(&value) => Some(value * 1000),
        value if (1_000..=200_000).contains(&value) => Some(value),
        _ => None,
    }
}

/// Best-effort host hints from a Linux/Android `/sys/class` tree (`root` is
/// normally `/sys/class`). Anything unreadable simply contributes nothing —
/// apps are often barred from these files — so the result is only ever a
/// hint that makes the governor more conservative.
pub fn host_hints_from_sysfs(root: &std::path::Path) -> HostHints {
    let read = |path: std::path::PathBuf| std::fs::read_to_string(path).ok();
    let number = |path: std::path::PathBuf| read(path).and_then(|v| v.trim().parse::<i64>().ok());

    let zone_temperature = std::fs::read_dir(root.join("thermal"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("thermal_zone")
        })
        .filter_map(|entry| number(entry.path().join("temp")))
        .filter_map(normalize_zone_reading)
        .max();

    let mut thermal = thermal_level_from_millicelsius(zone_temperature);
    let mut battery_saver = false;
    if let Ok(supplies) = std::fs::read_dir(root.join("power_supply")) {
        for supply in supplies.filter_map(Result::ok) {
            let dir = supply.path();
            if read(dir.join("type")).is_none_or(|kind| kind.trim() != "Battery") {
                continue;
            }
            thermal = thermal.max(thermal_level_from_battery_decicelsius(number(
                dir.join("temp"),
            )));
            let discharging = read(dir.join("status")).is_some_and(|v| v.trim() == "Discharging");
            let low = number(dir.join("capacity")).is_some_and(|capacity| capacity <= 20);
            battery_saver |= discharging && low;
        }
    }
    HostHints {
        thermal_level: thermal,
        battery_saver,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn die_temperature_maps_to_throttling_levels() {
        assert_eq!(thermal_level_from_millicelsius(None), 0);
        assert_eq!(thermal_level_from_millicelsius(Some(60_000)), 0);
        assert_eq!(thermal_level_from_millicelsius(Some(75_000)), 1);
        assert_eq!(thermal_level_from_millicelsius(Some(88_000)), 2);
        assert_eq!(thermal_level_from_millicelsius(Some(97_000)), 3);
    }

    #[test]
    fn sysfs_hints_read_zones_and_battery() {
        let root = std::env::temp_dir().join(format!("aceris-sysfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let zone = root.join("thermal/thermal_zone0");
        let battery = root.join("power_supply/battery");
        std::fs::create_dir_all(&zone).unwrap();
        std::fs::create_dir_all(&battery).unwrap();
        std::fs::write(zone.join("temp"), "88000\n").unwrap();
        std::fs::write(battery.join("type"), "Battery\n").unwrap();
        std::fs::write(battery.join("temp"), "415\n").unwrap();
        std::fs::write(battery.join("status"), "Discharging\n").unwrap();
        std::fs::write(battery.join("capacity"), "15\n").unwrap();
        let hints = host_hints_from_sysfs(&root);
        assert_eq!(hints.thermal_level, 2);
        assert!(hints.battery_saver);
        std::fs::write(battery.join("status"), "Charging\n").unwrap();
        assert!(!host_hints_from_sysfs(&root).battery_saver);
        assert_eq!(
            host_hints_from_sysfs(&root.join("missing")),
            HostHints::default()
        );
        assert_eq!(thermal_level_from_battery_decicelsius(Some(445)), 2);
        assert_eq!(normalize_zone_reading(45), Some(45_000));
        assert_eq!(normalize_zone_reading(-5), None);
        let _ = std::fs::remove_dir_all(&root);
    }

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
