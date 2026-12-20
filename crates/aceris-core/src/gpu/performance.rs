//! GSP interrupt timing counters kept separate from the guest relay queue.
//!
//! This component is intentionally standalone: the service dispatcher can be
//! connected to it after the rest of the GSP service audit is complete.

use super::gsp_interrupt::GspInterruptId;

/// Number of interrupt sources represented by the hardware GSP performance log.
pub const GSP_PERFORMANCE_INTERRUPT_COUNT: usize = GspInterruptId::Dma as usize + 1;

/// One interrupt source's most recent duration and accumulated duration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GspPerformanceEntry {
    /// Duration of the most recent recorded event, in nanoseconds modulo 2^32.
    pub delta_time_ns: u32,
    /// Sum of recorded durations, wrapping at 32 bits.
    pub sum_time_ns: u32,
}

/// Per-interrupt timing recorder for the GSP service.
///
/// The recorder does not schedule interrupts or measure wall-clock time. The
/// caller supplies elapsed nanoseconds at the point where an interrupt is
/// accounted for, keeping platform clocks and emulation timing outside this
/// data structure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GspPerformanceRecorder {
    enabled: bool,
    entries: [GspPerformanceEntry; GSP_PERFORMANCE_INTERRUPT_COUNT],
}

impl Default for GspPerformanceRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl GspPerformanceRecorder {
    /// Creates a disabled recorder with zeroed counters.
    pub const fn new() -> Self {
        Self {
            enabled: false,
            entries: [GspPerformanceEntry {
                delta_time_ns: 0,
                sum_time_ns: 0,
            }; GSP_PERFORMANCE_INTERRUPT_COUNT],
        }
    }

    /// Returns whether new timing samples are currently accepted.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Changes recording mode. Enabling starts a fresh measurement interval.
    ///
    /// Disabling leaves the previous results available for inspection.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.reset();
        }
    }

    /// Clears every source's delta and accumulated duration.
    pub fn reset(&mut self) {
        self.entries.fill(GspPerformanceEntry::default());
    }

    /// Adds one elapsed-time sample to the given interrupt source.
    ///
    /// Values are represented in 32-bit nanosecond counters. Conversion and
    /// accumulation intentionally use modulo-2^32 arithmetic.
    pub fn record(&mut self, interrupt: GspInterruptId, elapsed_nanoseconds: u64) {
        if !self.enabled {
            return;
        }

        let sample = elapsed_nanoseconds as u32;
        let entry = &mut self.entries[interrupt.raw() as usize];
        entry.delta_time_ns = sample;
        entry.sum_time_ns = entry.sum_time_ns.wrapping_add(sample);
    }

    /// Returns a copy of all counters in GSP interrupt-id order.
    pub const fn results(
        &self,
    ) -> &[GspPerformanceEntry; GSP_PERFORMANCE_INTERRUPT_COUNT] {
        &self.entries
    }

    /// Reads one counter entry by its typed GSP interrupt identifier.
    pub fn result(&self, interrupt: GspInterruptId) -> GspPerformanceEntry {
        self.entries[interrupt.raw() as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorder_starts_disabled_with_empty_results() {
        let recorder = GspPerformanceRecorder::new();

        assert!(!recorder.is_enabled());
        assert!(
            recorder
                .results()
                .iter()
                .all(|entry| *entry == GspPerformanceEntry::default())
        );
    }

    #[test]
    fn disabled_recorder_does_not_accept_samples() {
        let mut recorder = GspPerformanceRecorder::new();

        recorder.record(GspInterruptId::P3d, 125);
        assert_eq!(recorder.result(GspInterruptId::P3d), GspPerformanceEntry::default());
    }

    #[test]
    fn records_delta_and_accumulated_time_independently_per_interrupt() {
        let mut recorder = GspPerformanceRecorder::new();
        recorder.set_enabled(true);

        recorder.record(GspInterruptId::P3d, 125);
        recorder.record(GspInterruptId::P3d, 75);
        recorder.record(GspInterruptId::Ppf, 40);

        assert_eq!(
            recorder.result(GspInterruptId::P3d),
            GspPerformanceEntry {
                delta_time_ns: 75,
                sum_time_ns: 200,
            }
        );
        assert_eq!(
            recorder.result(GspInterruptId::Ppf),
            GspPerformanceEntry {
                delta_time_ns: 40,
                sum_time_ns: 40,
            }
        );
        assert_eq!(recorder.result(GspInterruptId::Dma), GspPerformanceEntry::default());
    }

    #[test]
    fn enabling_again_starts_a_fresh_measurement_interval() {
        let mut recorder = GspPerformanceRecorder::new();
        recorder.set_enabled(true);
        recorder.record(GspInterruptId::Dma, 500);
        recorder.set_enabled(true);

        assert!(recorder.is_enabled());
        assert_eq!(recorder.result(GspInterruptId::Dma), GspPerformanceEntry::default());
    }

    #[test]
    fn disabling_preserves_results_but_ignores_later_samples() {
        let mut recorder = GspPerformanceRecorder::new();
        recorder.set_enabled(true);
        recorder.record(GspInterruptId::Pdc0, 90);
        recorder.set_enabled(false);
        recorder.record(GspInterruptId::Pdc0, 300);

        assert!(!recorder.is_enabled());
        assert_eq!(
            recorder.result(GspInterruptId::Pdc0),
            GspPerformanceEntry {
                delta_time_ns: 90,
                sum_time_ns: 90,
            }
        );
    }

    #[test]
    fn elapsed_time_and_accumulator_follow_32_bit_counter_wrap() {
        let mut recorder = GspPerformanceRecorder::new();
        recorder.set_enabled(true);

        recorder.record(GspInterruptId::Psc0, u64::from(u32::MAX));
        recorder.record(GspInterruptId::Psc0, (1u64 << 32) + 2);

        assert_eq!(
            recorder.result(GspInterruptId::Psc0),
            GspPerformanceEntry {
                delta_time_ns: 2,
                sum_time_ns: 1,
            }
        );
    }

    #[test]
    fn results_follow_the_gsp_interrupt_identifier_order() {
        let mut recorder = GspPerformanceRecorder::new();
        recorder.set_enabled(true);
        recorder.record(GspInterruptId::Dma, 7);

        assert_eq!(recorder.results().len(), 7);
        assert_eq!(recorder.results()[GspInterruptId::Dma as usize].delta_time_ns, 7);
    }
}
