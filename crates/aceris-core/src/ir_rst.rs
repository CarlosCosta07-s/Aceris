// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/92a91c5e626727baf4351aba2b0443c49d9ba046/src/core/hle/service/ir/ir_rst.cpp
// Upstream commit: 92a91c5e626727baf4351aba2b0443c49d9ba046
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-09
// Aceris changes: Rust-owned pad ring (`IrRstMemory`) fed from `InputSnapshot`;
// the upstream update scheduling/serialization and movie hooks are not ported.
// See docs/AZAHAR_PROVENANCE.md for details.

//! `ir:rst` shared-memory image: the New 3DS ZL/ZR buttons and C-stick.
//!
//! The 0x98-byte layout is a header (two u64 tick stamps, the index of the
//! newest entry) followed by an eight-entry ring of
//! `{current, additions, removals, c_stick_x, c_stick_y}` records.

use crate::input::pad;

/// Size of the documented shared-memory layout.
pub const IR_RST_LAYOUT_SIZE: usize = 0x98;
const ENTRIES: usize = 8;
const ENTRIES_OFFSET: usize = 0x18;
const ENTRY_SIZE: usize = 0x10;

/// Largest C-stick deflection per axis.
pub const C_STICK_RADIUS: i32 = 0x9C;
const THRESHOLD_SQUARE: i32 = 40 * 40;

const ZL: u32 = 1 << 14;
const ZR: u32 = 1 << 15;
const RIGHT: u32 = 1 << 24;
const LEFT: u32 = 1 << 25;
const UP: u32 = 1 << 26;
const DOWN: u32 = 1 << 27;

/// Direction bits for a stick position, using 30°/60° angular sectors and a
/// radius threshold of 40 as the HID service does for the Circle Pad.
fn stick_direction_bits(x: i16, y: i16) -> u32 {
    let (x, y) = (i32::from(x), i32::from(y));
    if x * x + y * y <= THRESHOLD_SQUARE {
        return 0;
    }
    const TAN30: f32 = 0.577_350_3;
    const TAN60: f32 = 1.0 / TAN30;
    let t = if x == 0 {
        f32::INFINITY
    } else {
        (y as f32 / x as f32).abs()
    };
    let mut bits = 0;
    if x != 0 && t < TAN60 {
        bits |= if x > 0 { RIGHT } else { LEFT };
    }
    if x == 0 || t > TAN30 {
        bits |= if y > 0 { UP } else { DOWN };
    }
    bits
}

/// In-memory copy of the `ir:rst` shared memory plus ring bookkeeping.
#[derive(Clone, Debug)]
pub struct IrRstMemory {
    image: [u8; IR_RST_LAYOUT_SIZE],
    next_index: u32,
    index: u32,
}

impl Default for IrRstMemory {
    fn default() -> Self {
        Self {
            image: [0; IR_RST_LAYOUT_SIZE],
            next_index: 0,
            index: 0,
        }
    }
}

impl IrRstMemory {
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    /// Restarts the ring, as `Initialize` does.
    pub fn restart(&mut self) {
        self.next_index = 0;
    }

    fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.image[offset..offset + 4].try_into().unwrap())
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) {
        self.image[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// Appends one entry from the held buttons (`pad::ZL`/`pad::ZR` are read)
    /// and the C-stick position (each axis ±[`C_STICK_RADIUS`]).
    pub fn update(&mut self, held: u32, c_stick: (i16, i16), tick: u64) {
        let limit = C_STICK_RADIUS as i16;
        let (x, y) = (
            c_stick.0.clamp(-limit, limit),
            c_stick.1.clamp(-limit, limit),
        );
        let mut state = stick_direction_bits(x, y);
        if held & pad::ZL != 0 {
            state |= ZL;
        }
        if held & pad::ZR != 0 {
            state |= ZR;
        }

        let last = self.index as usize;
        self.index = self.next_index;
        self.next_index = (self.next_index + 1) % ENTRIES as u32;
        let old = self.read_u32(ENTRIES_OFFSET + last * ENTRY_SIZE);
        let changed = state ^ old;
        let entry = ENTRIES_OFFSET + self.index as usize * ENTRY_SIZE;
        self.write(entry, &state.to_le_bytes());
        self.write(entry + 4, &(changed & state).to_le_bytes());
        self.write(entry + 8, &(changed & old).to_le_bytes());
        self.write(entry + 12, &x.to_le_bytes());
        self.write(entry + 14, &y.to_le_bytes());
        self.write(0x10, &self.index.to_le_bytes());
        // A new timestamp is provided whenever entry 0 is rewritten.
        if self.index == 0 {
            let previous = self.image[0..8].to_vec();
            self.write(8, &previous);
            self.write(0, &tick.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(memory: &IrRstMemory, index: usize) -> [u32; 3] {
        let base = ENTRIES_OFFSET + index * ENTRY_SIZE;
        [
            memory.read_u32(base),
            memory.read_u32(base + 4),
            memory.read_u32(base + 8),
        ]
    }

    #[test]
    fn idle_input_leaves_a_zero_state() {
        let mut memory = IrRstMemory::default();
        memory.update(0, (0, 0), 1);
        assert_eq!(entry(&memory, 0), [0, 0, 0]);
    }

    #[test]
    fn buttons_report_additions_and_removals() {
        let mut memory = IrRstMemory::default();
        memory.update(pad::ZL, (0, 0), 1);
        assert_eq!(entry(&memory, 0), [ZL, ZL, 0]);
        memory.update(pad::ZL | pad::ZR, (0, 0), 2);
        assert_eq!(entry(&memory, 1), [ZL | ZR, ZR, 0]);
        memory.update(pad::ZR, (0, 0), 3);
        assert_eq!(entry(&memory, 2), [ZR, 0, ZL]);
        assert_eq!(memory.read_u32(0x10), 2, "index names the newest entry");
    }

    #[test]
    fn c_stick_directions_use_sectors_and_a_radius_threshold() {
        assert_eq!(stick_direction_bits(30, 0), 0);
        assert_eq!(stick_direction_bits(100, 0), RIGHT);
        assert_eq!(stick_direction_bits(-100, 0), LEFT);
        assert_eq!(stick_direction_bits(0, 100), UP);
        assert_eq!(stick_direction_bits(0, -100), DOWN);
        assert_eq!(stick_direction_bits(100, 100), RIGHT | UP);
        assert_eq!(stick_direction_bits(100, 10), RIGHT);
    }

    #[test]
    fn stick_position_is_clamped_and_ring_wraps_with_a_new_timestamp() {
        let mut memory = IrRstMemory::default();
        memory.update(0, (1000, -1000), 7);
        let x = i16::from_le_bytes(memory.image[ENTRIES_OFFSET + 12..][..2].try_into().unwrap());
        assert_eq!(i32::from(x), C_STICK_RADIUS);
        for tick in 8..16 {
            memory.update(0, (0, 0), tick);
        }
        assert_eq!(memory.read_u32(0x10), 0, "ring wrapped to entry 0");
        assert_eq!(
            u64::from_le_bytes(memory.image[0..8].try_into().unwrap()),
            15
        );
        assert_eq!(
            u64::from_le_bytes(memory.image[8..16].try_into().unwrap()),
            7
        );
    }
}
