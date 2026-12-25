//! Deterministic MCU RTC notification-LED model.
//!
//! The LED engine advances from the emulated ARM11 virtual frame clock. It
//! does not use host timers, so PC and Android produce the same pattern for
//! the same guest time/input. The pattern format and 512 Hz interpolation
//! behavior follow the public Azahar implementation, re-expressed in Rust.

pub const INFO_LED_PATTERN_INDEX_COUNT: usize = 32;
pub const INFO_LED_PATTERN_SIZE: usize = 0x64;
pub const MCU_TICK_PERIOD_NS: u64 = 1_000_000_000 / 512;
pub const DEFAULT_EMPTY_BATTERY_PATTERN: u32 = 0x5555_5555;

/// Number of 512 Hz MCU ticks per warning-pattern phase.
const EMPTY_BATTERY_TICKS_PER_INDEX: u8 = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InfoLedPatternHeader {
    pub ticks_per_index: u8,
    pub ticks_to_progress: u8,
    pub last_index_repeat_times: u8,
    pub padding: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InfoLedPattern {
    pub header: InfoLedPatternHeader,
    pub red: [u8; INFO_LED_PATTERN_INDEX_COUNT],
    pub green: [u8; INFO_LED_PATTERN_INDEX_COUNT],
    pub blue: [u8; INFO_LED_PATTERN_INDEX_COUNT],
}

impl InfoLedPattern {
    /// Decodes the exact 0x64-byte guest structure (header, R[32], G[32], B[32]).
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != INFO_LED_PATTERN_SIZE {
            return None;
        }
        let mut pattern = Self {
            header: InfoLedPatternHeader {
                ticks_per_index: bytes[0],
                ticks_to_progress: bytes[1],
                last_index_repeat_times: bytes[2],
                padding: bytes[3],
            },
            ..Self::default()
        };
        pattern.red.copy_from_slice(&bytes[4..36]);
        pattern.green.copy_from_slice(&bytes[36..68]);
        pattern.blue.copy_from_slice(&bytes[68..100]);
        Some(pattern)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryState {
    /// Nintendo's PTM charge level: 1 is critical, 5 is full.
    pub charge_level: u8,
    pub adapter_connected: bool,
    pub charging: bool,
}

impl Default for BatteryState {
    fn default() -> Self {
        Self {
            charge_level: 5,
            adapter_connected: false,
            charging: false,
        }
    }
}

impl BatteryState {
    pub const fn is_critical(self) -> bool {
        self.charge_level <= 1
    }

    /// Shared-page byte at offset 0x85: adapter, charging, then 3-bit level.
    pub const fn shared_page_byte(self) -> u8 {
        let charge_level = if self.charge_level > 5 {
            5
        } else {
            self.charge_level
        };
        (self.adapter_connected as u8) | ((self.charging as u8) << 1) | ((charge_level & 0x07) << 2)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LedSmoothState {
    target: i16,
    increment: i16,
    current: i16,
}

impl LedSmoothState {
    fn set_target(&mut self, color: u8, ticks: u8) {
        self.target = i16::from(color) * 128;
        let ticks = i16::from(ticks.max(1));
        self.increment = (self.target - self.current) / ticks;
    }

    fn tick(&mut self) -> u8 {
        if self.current != self.target {
            if (self.target - self.current).abs() > self.increment.abs() {
                self.current += self.increment;
            } else {
                self.current = self.target;
            }
        }
        (self.current / 128).clamp(0, 255) as u8
    }
}

/// MCU-owned RGB LED state. Each advance_time call can process any number of
/// 512 Hz ticks, including fractional ticks carried across VBlank boundaries.
#[derive(Clone, Debug)]
pub struct McuRtc {
    pattern: InfoLedPattern,
    pattern_changed: bool,
    status_finished: bool,
    empty_battery: bool,
    ticks_to_next_index: u8,
    index: u8,
    last_index_repeat_count: u8,
    empty_battery_index: u8,
    empty_battery_counter: u8,
    empty_battery_pattern: u32,
    red: LedSmoothState,
    green: LedSmoothState,
    blue: LedSmoothState,
    color: [u8; 3],
    elapsed_ns: u64,
}

impl Default for McuRtc {
    fn default() -> Self {
        Self {
            pattern: InfoLedPattern::default(),
            pattern_changed: false,
            status_finished: false,
            empty_battery: false,
            ticks_to_next_index: 0,
            index: 0,
            last_index_repeat_count: 0,
            empty_battery_index: 0,
            empty_battery_counter: 0,
            empty_battery_pattern: DEFAULT_EMPTY_BATTERY_PATTERN,
            red: LedSmoothState::default(),
            green: LedSmoothState::default(),
            blue: LedSmoothState::default(),
            color: [0; 3],
            elapsed_ns: 0,
        }
    }
}

impl McuRtc {
    pub fn set_pattern(&mut self, pattern: InfoLedPattern) {
        self.pattern = pattern;
        self.pattern_changed = true;
    }

    pub fn set_header(&mut self, header: InfoLedPatternHeader) {
        self.pattern.header = header;
        self.pattern_changed = true;
    }

    pub fn set_empty_battery_pattern(&mut self, pattern: u32) {
        self.empty_battery_pattern = pattern;
    }

    pub const fn color(&self) -> [u8; 3] {
        self.color
    }

    pub const fn status_finished(&self) -> bool {
        self.status_finished
    }

    pub const fn elapsed_subtick_ns(&self) -> u64 {
        self.elapsed_ns
    }

    /// Advances the MCU by emulated time. Battery critical mode overrides the
    /// normal animation with the 32-bit red/off warning pattern.
    pub fn advance_time(&mut self, elapsed_ns: u64, battery_critical: bool) {
        self.elapsed_ns = self.elapsed_ns.saturating_add(elapsed_ns);
        while self.elapsed_ns >= MCU_TICK_PERIOD_NS {
            self.elapsed_ns -= MCU_TICK_PERIOD_NS;
            self.tick(battery_critical);
        }
    }

    fn tick(&mut self, battery_critical: bool) {
        if battery_critical {
            self.empty_battery = true;
            self.empty_battery_counter = self.empty_battery_counter.saturating_add(1);
            if self.empty_battery_counter >= EMPTY_BATTERY_TICKS_PER_INDEX {
                self.empty_battery_index = (self.empty_battery_index + 1) % 32;
                self.empty_battery_counter = 0;
            }
            let red = (self.empty_battery_pattern & (1u32 << self.empty_battery_index)) != 0;
            self.color = [if red { 255 } else { 0 }, 0, 0];
            return;
        }

        if self.empty_battery {
            self.empty_battery = false;
            self.empty_battery_index = 0;
            self.empty_battery_counter = 0;
        }

        if self.pattern_changed {
            self.pattern_changed = false;
            self.status_finished = false;
            self.ticks_to_next_index = 0;
            self.index = 0;
        } else {
            if self.ticks_to_next_index == 0 {
                self.ticks_to_next_index = self.pattern.header.ticks_per_index;
                if usize::from(self.index) < INFO_LED_PATTERN_INDEX_COUNT - 1 {
                    self.status_finished = false;
                    self.index = (self.index + 1) % INFO_LED_PATTERN_INDEX_COUNT as u8;
                    self.last_index_repeat_count = 0;
                } else {
                    self.status_finished = true;
                    if self.pattern.header.last_index_repeat_times != u8::MAX {
                        self.last_index_repeat_count =
                            self.last_index_repeat_count.saturating_add(1);
                        if self.last_index_repeat_count
                            > self.pattern.header.last_index_repeat_times
                        {
                            self.index = 0;
                        }
                    }
                }

                let index = usize::from(self.index);
                let ticks = self.pattern.header.ticks_to_progress;
                self.red.set_target(self.pattern.red[index], ticks);
                self.green.set_target(self.pattern.green[index], ticks);
                self.blue.set_target(self.pattern.blue[index], ticks);
            }
            self.ticks_to_next_index = self.ticks_to_next_index.saturating_sub(1);
        }

        self.color = [self.red.tick(), self.green.tick(), self.blue.tick()];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_guest_pattern_layout_exactly() {
        let mut bytes = [0u8; INFO_LED_PATTERN_SIZE];
        bytes[..4].copy_from_slice(&[3, 2, 4, 0xA5]);
        bytes[4] = 11;
        bytes[36] = 22;
        bytes[68] = 33;
        let pattern = InfoLedPattern::from_bytes(&bytes).unwrap();
        assert_eq!(pattern.header.ticks_per_index, 3);
        assert_eq!(pattern.header.ticks_to_progress, 2);
        assert_eq!(pattern.header.last_index_repeat_times, 4);
        assert_eq!(pattern.header.padding, 0xA5);
        assert_eq!(pattern.red[0], 11);
        assert_eq!(pattern.green[0], 22);
        assert_eq!(pattern.blue[0], 33);
        assert!(InfoLedPattern::from_bytes(&bytes[..99]).is_none());
    }

    #[test]
    fn led_pattern_uses_emulated_512hz_ticks_and_rgb_interpolation() {
        let mut rtc = McuRtc::default();
        let mut pattern = InfoLedPattern::default();
        pattern.header.ticks_per_index = 4;
        pattern.header.ticks_to_progress = 2;
        pattern.header.last_index_repeat_times = 0xFF;
        pattern.red[1] = 200;
        pattern.green[1] = 100;
        pattern.blue[1] = 50;
        rtc.set_pattern(pattern);

        rtc.advance_time(MCU_TICK_PERIOD_NS - 1, false);
        assert_eq!(rtc.color(), [0, 0, 0]);
        assert_eq!(rtc.elapsed_subtick_ns(), MCU_TICK_PERIOD_NS - 1);
        rtc.advance_time(1, false);
        assert_eq!(rtc.color(), [0, 0, 0]);
        rtc.advance_time(MCU_TICK_PERIOD_NS, false);
        assert_eq!(rtc.color(), [100, 50, 25]);
        rtc.advance_time(MCU_TICK_PERIOD_NS, false);
        assert_eq!(rtc.color(), [200, 100, 50]);
    }

    #[test]
    fn critical_battery_overrides_pattern_with_the_configured_red_pulse() {
        let mut rtc = McuRtc::default();
        rtc.set_empty_battery_pattern(1);
        rtc.advance_time(MCU_TICK_PERIOD_NS * 63, true);
        assert_eq!(rtc.color(), [255, 0, 0]);
        rtc.advance_time(MCU_TICK_PERIOD_NS, true);
        assert_eq!(rtc.color(), [0, 0, 0]);
        rtc.advance_time(MCU_TICK_PERIOD_NS, false);
        assert_eq!(rtc.color(), [0, 0, 0]);
    }

    #[test]
    fn battery_state_has_the_documented_shared_page_bit_layout() {
        assert_eq!(BatteryState::default().shared_page_byte(), 5 << 2);
        assert_eq!(
            BatteryState {
                charge_level: 1,
                adapter_connected: true,
                charging: true,
            }
            .shared_page_byte(),
            0b0000_0111,
        );
    }

    #[test]
    fn battery_charge_level_is_clamped_before_encoding() {
        for charge_level in [6, u8::MAX] {
            let state = BatteryState {
                charge_level,
                adapter_connected: true,
                charging: false,
            };
            assert_eq!(state.shared_page_byte(), 0b0001_0101);
        }
    }
}
