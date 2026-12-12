//! Pre-decoded execution of the most frequent A32 instruction forms for the
//! fast dispatch loop.
//!
//! The cache is direct-mapped and keyed by the instruction word itself, not by
//! its address. Decoding depends only on the 32 encoding bits, so the cache
//! never needs invalidation when code is written, remapped or unmapped: a
//! changed instruction simply has a different key. This mirrors the "decode
//! once, dispatch many times" idea of PPSSPP's IR interpreter (studied
//! read-only, GPLv2+) without its block structure; the design and code are
//! Aceris's own.
//!
//! Only forms whose architectural behaviour is shared with the precise
//! interpreter are decoded. Unsupported encodings and register combinations
//! still fall back to [`Arm11Core::execute_arm`]. Complex memory operations
//! share their architectural helper with the generic path; the cache removes
//! repeated opcode/operand extraction without changing memory semantics.

use super::shifter::{ShiftKind, add_with_carry, shift_imm, shift_reg};
use super::{Arm11Core, Condition, PC, StepEvent};
use crate::memory::Bus;
use aceris_common::Result;

/// Number of cache entries (power of two).
const ENTRIES: usize = 4096;

/// A decoded instruction body (the condition is stored beside it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FastOp {
    /// Not decoded: run through `execute_arm`.
    Generic,
    /// Data processing with a rotated immediate operand. `imm_carry` is the
    /// shifter carry-out, or `None` when the rotation is zero (carry kept).
    DpImm {
        opcode: u8,
        set_flags: bool,
        rn: u8,
        rd: u8,
        imm: u32,
        imm_carry: Option<bool>,
    },
    /// Data processing with an immediate-shifted register operand.
    DpReg {
        opcode: u8,
        set_flags: bool,
        rn: u8,
        rd: u8,
        rm: u8,
        kind: ShiftKind,
        amount: u8,
    },
    /// Data processing with a register-shifted register operand (shift by Rs).
    DpRegShiftReg {
        opcode: u8,
        set_flags: bool,
        rn: u8,
        rd: u8,
        rm: u8,
        rs: u8,
        kind: ShiftKind,
    },
    /// LDR/STR/LDRB/STRB with a 12-bit immediate offset.
    TransferImm {
        load: bool,
        byte: bool,
        pre_index: bool,
        writeback: bool,
        rn: u8,
        rd: u8,
        /// Signed byte offset (already negated for U=0).
        offset: i32,
    },
    /// LDR/STR/LDRB/STRB with an immediate-shifted register offset.
    TransferReg {
        load: bool,
        byte: bool,
        pre_index: bool,
        up: bool,
        writeback: bool,
        rn: u8,
        rd: u8,
        rm: u8,
        kind: ShiftKind,
        amount: u8,
    },
    /// LDRH/STRH/LDRSB/LDRSH with an immediate offset.
    HalfwordTransfer {
        pre_index: bool,
        up: bool,
        writeback: bool,
        load: bool,
        rn: u8,
        rd: u8,
        offset: u8,
        transfer_kind: u8,
    },
    /// LDRH/STRH/LDRSB/LDRSH with a register offset.
    HalfwordTransferReg {
        pre_index: bool,
        up: bool,
        writeback: bool,
        load: bool,
        rn: u8,
        rd: u8,
        rm: u8,
        transfer_kind: u8,
    },
    /// LDM/STM register lists.
    BlockTransfer {
        pre_index: bool,
        up: bool,
        writeback: bool,
        load: bool,
        s_bit: bool,
        rn: u8,
        list: u16,
    },
    /// MUL / MLA.
    Multiply {
        rd: u8,
        rn: u8,
        rs: u8,
        rm: u8,
        accumulate: bool,
        set_flags: bool,
    },
    /// UMULL / UMLAL / SMULL / SMLAL.
    MultiplyLong {
        rd_hi: u8,
        rd_lo: u8,
        rs: u8,
        rm: u8,
        signed: bool,
        accumulate: bool,
        set_flags: bool,
    },
    /// SMLAxy / SMLAWy / SMULWy / SMLALxy / SMULxy.
    HalfwordMultiply {
        class: u32,
        rd: u8,
        rn: u8,
        rs: u8,
        rm: u8,
        x: bool,
        y: bool,
    },
    /// SMLAD/SMLSD, SMLALD/SMLSLD and SMMLA/SMMLS/SMMUL families.
    DspMultiply {
        class: u32,
        rd: u8,
        ra: u8,
        rs: u8,
        rm: u8,
        bit7: bool,
        subtract: bool,
        exchange_or_round: bool,
    },
    /// B / BL.
    Branch,
    /// BX Rm (Rm is never pc).
    BranchExchange { rm: u8 },
    /// VFP (cp10/cp11) instruction executed by the shared VFP unit.
    Vfp,
    /// ARMv6 media instruction (REV, extend, pack, ...) with no pc operand.
    Media,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    pub(super) word: u32,
    pub(super) condition: u8,
    pub(super) op: FastOp,
}

const EMPTY: Entry = Entry {
    // 0xFFFF_FFFF is never decoded (condition 0xF stays generic), so an
    // empty slot can never be mistaken for a hit.
    word: u32::MAX,
    condition: 0xF,
    op: FastOp::Generic,
};

/// Direct-mapped cache of decoded A32 instructions.
#[derive(Clone)]
pub(super) struct DecodeCache {
    entries: Box<[Entry]>,
}

impl Default for DecodeCache {
    fn default() -> Self {
        Self {
            entries: vec![EMPTY; ENTRIES].into_boxed_slice(),
        }
    }
}

impl std::fmt::Debug for DecodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodeCache").finish_non_exhaustive()
    }
}

impl DecodeCache {
    #[inline]
    fn slot(word: u32) -> usize {
        (word.wrapping_mul(0x9E37_79B1) >> 20) as usize & (ENTRIES - 1)
    }

    #[inline]
    pub(super) fn lookup(&mut self, word: u32) -> Entry {
        let slot = Self::slot(word);
        let entry = self.entries[slot];
        if entry.word == word {
            return entry;
        }
        let decoded = Entry {
            word,
            condition: (word >> 28) as u8,
            op: decode(word),
        };
        self.entries[slot] = decoded;
        decoded
    }
}

#[inline]
fn bit(word: u32, n: u32) -> bool {
    word >> n & 1 != 0
}

#[inline]
fn field(word: u32, high: u32, low: u32) -> u32 {
    (word >> low) & ((1 << (high - low + 1)) - 1)
}

/// Decodes the supported forms; anything else is `Generic`.
fn decode(word: u32) -> FastOp {
    let condition = word >> 28;
    if condition == 0xF {
        return FastOp::Generic;
    }
    let pc = PC as u32;
    let halfword_multiply_class = word & 0x0FF0_0090;
    if matches!(
        halfword_multiply_class,
        0x0100_0080 | 0x0120_0080 | 0x0140_0080 | 0x0160_0080
    ) {
        return FastOp::HalfwordMultiply {
            class: halfword_multiply_class,
            rd: field(word, 19, 16) as u8,
            rn: field(word, 15, 12) as u8,
            rs: field(word, 11, 8) as u8,
            rm: field(word, 3, 0) as u8,
            x: bit(word, 5),
            y: bit(word, 6),
        };
    }
    if matches!((word >> 8) & 0xF, 10 | 11)
        && ((word >> 25) & 7 == 0b110 || (word >> 24) & 0xF == 0xE)
    {
        return FastOp::Vfp;
    }
    if word & 0x0FFF_FFF0 == 0x012F_FF10 && word & 0xF != PC as u32 {
        return FastOp::BranchExchange {
            rm: (word & 0xF) as u8,
        };
    }
    match field(word, 27, 25) {
        0b000 | 0b001 => {
            let immediate = bit(word, 25);
            // Register forms with bit 4 set share this encoding space with
            // multiply and halfword-transfer instructions.
            if !immediate && bit(word, 4) {
                if field(word, 7, 4) == 0b1001 {
                    if field(word, 27, 22) == 0 {
                        return FastOp::Multiply {
                            rd: field(word, 19, 16) as u8,
                            rn: field(word, 15, 12) as u8,
                            rs: field(word, 11, 8) as u8,
                            rm: field(word, 3, 0) as u8,
                            accumulate: bit(word, 21),
                            set_flags: bit(word, 20),
                        };
                    }
                    if field(word, 27, 23) == 0b00001 {
                        return FastOp::MultiplyLong {
                            rd_hi: field(word, 19, 16) as u8,
                            rd_lo: field(word, 15, 12) as u8,
                            rs: field(word, 11, 8) as u8,
                            rm: field(word, 3, 0) as u8,
                            signed: bit(word, 22),
                            accumulate: bit(word, 21),
                            set_flags: bit(word, 20),
                        };
                    }
                    return FastOp::Generic;
                }

                if !bit(word, 7) {
                    // Data processing with the shift amount taken from Rs.
                    let opcode = field(word, 24, 21);
                    let set_flags = bit(word, 20);
                    let rn = field(word, 19, 16);
                    let rd = field(word, 15, 12);
                    let rm = field(word, 3, 0);
                    let rs = field(word, 11, 8);
                    let compare = (0x8..=0xB).contains(&opcode);
                    if (compare && !set_flags)
                        || (compare && rd != 0)
                        || (matches!(opcode, 0xD | 0xF) && rn != 0)
                        || rd == pc
                        || rn == pc
                        || rm == pc
                        || rs == pc
                    {
                        return FastOp::Generic;
                    }
                    return FastOp::DpRegShiftReg {
                        opcode: opcode as u8,
                        set_flags,
                        rn: rn as u8,
                        rd: rd as u8,
                        rm: rm as u8,
                        rs: rs as u8,
                        kind: ShiftKind::from_bits(field(word, 6, 5)),
                    };
                }

                // Single-register halfword/signed-byte transfers. Immediate
                // offsets are split across bits[11:8] and [3:0]; register
                // offsets require bits[11:8] == 0 and use Rm.
                if bit(word, 7) {
                    let load = bit(word, 20);
                    let transfer_kind = field(word, 6, 5) as u8;
                    let single_transfer =
                        (load && matches!(transfer_kind, 1..=3)) || (!load && transfer_kind == 1);
                    let pre_index = bit(word, 24);
                    let writeback = !pre_index || bit(word, 21);
                    let rn = field(word, 19, 16);
                    let rd = field(word, 15, 12);
                    if single_transfer && rn != pc && rd != pc && !(writeback && rn == rd) {
                        if bit(word, 22) {
                            return FastOp::HalfwordTransfer {
                                pre_index,
                                up: bit(word, 23),
                                writeback,
                                load,
                                rn: rn as u8,
                                rd: rd as u8,
                                offset: ((field(word, 11, 8) << 4) | field(word, 3, 0)) as u8,
                                transfer_kind,
                            };
                        }
                        let rm = field(word, 3, 0);
                        if field(word, 11, 8) == 0 && rm != pc {
                            return FastOp::HalfwordTransferReg {
                                pre_index,
                                up: bit(word, 23),
                                writeback,
                                load,
                                rn: rn as u8,
                                rd: rd as u8,
                                rm: rm as u8,
                                transfer_kind,
                            };
                        }
                    }
                }
                return FastOp::Generic;
            }
            let opcode = field(word, 24, 21);
            let set_flags = bit(word, 20);
            let rn = field(word, 19, 16);
            let rd = field(word, 15, 12);
            let compare = (0x8..=0xB).contains(&opcode);
            // TST/TEQ/CMP/CMN without S are MRS/MSR/BX/CLZ/hints.
            if compare && !set_flags {
                return FastOp::Generic;
            }
            // Encodings the generic path rejects, and every R15 operand.
            if (compare && rd != 0) || (matches!(opcode, 0xD | 0xF) && rn != 0) {
                return FastOp::Generic;
            }
            if rd == pc || rn == pc {
                return FastOp::Generic;
            }
            if immediate {
                let rotation = field(word, 11, 8) * 2;
                let imm = field(word, 7, 0).rotate_right(rotation);
                FastOp::DpImm {
                    opcode: opcode as u8,
                    set_flags,
                    rn: rn as u8,
                    rd: rd as u8,
                    imm,
                    imm_carry: (rotation != 0).then_some(imm >> 31 != 0),
                }
            } else {
                let rm = field(word, 3, 0);
                if rm == pc {
                    return FastOp::Generic;
                }
                FastOp::DpReg {
                    opcode: opcode as u8,
                    set_flags,
                    rn: rn as u8,
                    rd: rd as u8,
                    rm: rm as u8,
                    kind: ShiftKind::from_bits(field(word, 6, 5)),
                    amount: field(word, 11, 7) as u8,
                }
            }
        }
        0b011 if bit(word, 4) => {
            // Dual-halfword and most-significant-word multiply instructions.
            // Other ARMv6 media instructions remain on the shared generic path.
            let class = word & 0x0FF0_0010;
            if matches!(class, 0x0700_0010 | 0x0740_0010 | 0x0750_0010) {
                FastOp::DspMultiply {
                    class,
                    rd: field(word, 19, 16) as u8,
                    ra: field(word, 15, 12) as u8,
                    rs: field(word, 11, 8) as u8,
                    rm: field(word, 3, 0) as u8,
                    bit7: bit(word, 7),
                    subtract: bit(word, 6),
                    exchange_or_round: bit(word, 5),
                }
            } else if (field(word, 27, 24) != 0x7 || field(word, 19, 16) != PC as u32)
                && field(word, 15, 12) != PC as u32
                && field(word, 3, 0) != PC as u32
            {
                FastOp::Media
            } else {
                FastOp::Generic
            }
        }
        0b011 => {
            // Register-offset LDR/STR (bit 4 clear; bit 4 set is the media group above).
            let pre_index = bit(word, 24);
            let writeback_bit = bit(word, 21);
            if !pre_index && writeback_bit {
                return FastOp::Generic;
            }
            let writeback = !pre_index || writeback_bit;
            let rn = field(word, 19, 16);
            let rd = field(word, 15, 12);
            let rm = field(word, 3, 0);
            if rn == pc || rd == pc || rm == pc || (writeback && (rn == rd || rn == rm)) {
                return FastOp::Generic;
            }
            FastOp::TransferReg {
                load: bit(word, 20),
                byte: bit(word, 22),
                pre_index,
                up: bit(word, 23),
                writeback,
                rn: rn as u8,
                rd: rd as u8,
                rm: rm as u8,
                kind: ShiftKind::from_bits(field(word, 6, 5)),
                amount: field(word, 11, 7) as u8,
            }
        }
        0b010 => {
            let pre_index = bit(word, 24);
            let writeback_bit = bit(word, 21);
            // P=0,W=1 are the unprivileged LDRT/STRT forms.
            if !pre_index && writeback_bit {
                return FastOp::Generic;
            }
            let writeback = !pre_index || writeback_bit;
            let rn = field(word, 19, 16);
            let rd = field(word, 15, 12);
            if rn == pc || rd == pc || (writeback && rn == rd) {
                return FastOp::Generic;
            }
            let magnitude = field(word, 11, 0) as i32;
            FastOp::TransferImm {
                load: bit(word, 20),
                byte: bit(word, 22),
                pre_index,
                writeback,
                rn: rn as u8,
                rd: rd as u8,
                offset: if bit(word, 23) { magnitude } else { -magnitude },
            }
        }
        0b100 => {
            let rn = field(word, 19, 16);
            let list = field(word, 15, 0);
            if rn == pc || list == 0 {
                FastOp::Generic
            } else {
                FastOp::BlockTransfer {
                    pre_index: bit(word, 24),
                    up: bit(word, 23),
                    writeback: bit(word, 21),
                    load: bit(word, 20),
                    s_bit: bit(word, 22),
                    rn: rn as u8,
                    list: list as u16,
                }
            }
        }
        0b101 => FastOp::Branch,
        _ => FastOp::Generic,
    }
}

impl Entry {
    /// Branches and block transfers may change the fetch address; all generic
    /// encodings are also handled outside cached straight-line blocks.
    pub(super) const fn ends_block(self) -> bool {
        matches!(
            self.op,
            FastOp::Branch
                | FastOp::BranchExchange { .. }
                | FastOp::BlockTransfer { .. }
                | FastOp::Generic
        )
    }
}

impl Arm11Core {
    /// Executes one A32 instruction through the decode cache. Behaviour is
    /// identical to [`Self::execute_arm`].
    #[inline]
    pub(super) fn execute_arm_cached<B: Bus + ?Sized>(
        &mut self,
        bus: &mut B,
        word: u32,
    ) -> Result<StepEvent> {
        let entry = self.decode_cache.lookup(word);
        self.execute_arm_decoded(bus, word, entry)
    }

    /// Executes an instruction whose decode-cache entry has already been
    /// obtained by the current block dispatcher.
    #[inline]
    pub(super) fn execute_arm_decoded<B: Bus + ?Sized>(
        &mut self,
        bus: &mut B,
        word: u32,
        entry: Entry,
    ) -> Result<StepEvent> {
        if entry.op == FastOp::Generic {
            return self.execute_arm(bus, word);
        }
        if !Condition::from_bits(entry.condition).passes(self.cpsr) {
            return Ok(StepEvent::Executed);
        }
        match entry.op {
            FastOp::DpImm {
                opcode,
                set_flags,
                rn,
                rd,
                imm,
                imm_carry,
            } => {
                let carry = imm_carry.unwrap_or_else(|| self.cpsr.c());
                self.execute_alu(opcode, set_flags, rn, rd, imm, carry);
            }
            FastOp::DpReg {
                opcode,
                set_flags,
                rn,
                rd,
                rm,
                kind,
                amount,
            } => {
                let (operand, carry) = shift_imm(
                    kind,
                    self.regs[usize::from(rm)],
                    u32::from(amount),
                    self.cpsr.c(),
                );
                self.execute_alu(opcode, set_flags, rn, rd, operand, carry);
            }
            FastOp::DpRegShiftReg {
                opcode,
                set_flags,
                rn,
                rd,
                rm,
                rs,
                kind,
            } => {
                let (operand, carry) = shift_reg(
                    kind,
                    self.regs[usize::from(rm)],
                    self.regs[usize::from(rs)] & 0xFF,
                    self.cpsr.c(),
                );
                self.execute_alu(opcode, set_flags, rn, rd, operand, carry);
            }
            FastOp::TransferImm {
                load,
                byte,
                pre_index,
                writeback,
                rn,
                rd,
                offset,
            } => {
                let base = self.regs[usize::from(rn)];
                let offset_address = base.wrapping_add_signed(offset);
                let address = if pre_index { offset_address } else { base };
                if load {
                    let value = if byte {
                        u32::from(bus.read8(address)?)
                    } else {
                        self.read_armv6_single_word(bus, address, false, word)?
                    };
                    if writeback {
                        self.regs[usize::from(rn)] = offset_address;
                    }
                    self.regs[usize::from(rd)] = value;
                } else {
                    let value = self.regs[usize::from(rd)];
                    if byte {
                        bus.write8(address, value as u8)?;
                    } else {
                        self.write_armv6_single_word(bus, address, value, false, word)?;
                    }
                    if writeback {
                        self.regs[usize::from(rn)] = offset_address;
                    }
                }
            }
            FastOp::TransferReg {
                load,
                byte,
                pre_index,
                up,
                writeback,
                rn,
                rd,
                rm,
                kind,
                amount,
            } => {
                let (magnitude, _) = shift_imm(
                    kind,
                    self.regs[usize::from(rm)],
                    u32::from(amount),
                    self.cpsr.c(),
                );
                let base = self.regs[usize::from(rn)];
                let offset_address = if up {
                    base.wrapping_add(magnitude)
                } else {
                    base.wrapping_sub(magnitude)
                };
                let address = if pre_index { offset_address } else { base };
                if load {
                    let value = if byte {
                        u32::from(bus.read8(address)?)
                    } else {
                        self.read_armv6_single_word(bus, address, false, word)?
                    };
                    if writeback {
                        self.regs[usize::from(rn)] = offset_address;
                    }
                    self.regs[usize::from(rd)] = value;
                } else {
                    let value = self.regs[usize::from(rd)];
                    if byte {
                        bus.write8(address, value as u8)?;
                    } else {
                        self.write_armv6_single_word(bus, address, value, false, word)?;
                    }
                    if writeback {
                        self.regs[usize::from(rn)] = offset_address;
                    }
                }
            }
            FastOp::HalfwordTransfer {
                pre_index,
                up,
                writeback,
                load,
                rn,
                rd,
                offset,
                transfer_kind,
            } => {
                return self.execute_cached_halfword_transfer(
                    bus,
                    word,
                    pre_index,
                    up,
                    writeback,
                    load,
                    rn,
                    rd,
                    u32::from(offset),
                    transfer_kind,
                );
            }
            FastOp::HalfwordTransferReg {
                pre_index,
                up,
                writeback,
                load,
                rn,
                rd,
                rm,
                transfer_kind,
            } => {
                return self.execute_cached_halfword_transfer(
                    bus,
                    word,
                    pre_index,
                    up,
                    writeback,
                    load,
                    rn,
                    rd,
                    self.regs[usize::from(rm)],
                    transfer_kind,
                );
            }
            FastOp::BlockTransfer {
                pre_index,
                up,
                writeback,
                load,
                s_bit,
                rn,
                list,
            } => {
                return self.execute_block_transfer_decoded(
                    bus,
                    word,
                    pre_index,
                    up,
                    writeback,
                    load,
                    s_bit,
                    u32::from(rn),
                    u32::from(list),
                );
            }
            FastOp::Multiply {
                rd,
                rn,
                rs,
                rm,
                accumulate,
                set_flags,
            } => self.execute_cached_multiply(word, rd, rn, rs, rm, accumulate, set_flags)?,
            FastOp::MultiplyLong {
                rd_hi,
                rd_lo,
                rs,
                rm,
                signed,
                accumulate,
                set_flags,
            } => self.execute_cached_multiply_long(
                word, signed, accumulate, set_flags, rd_hi, rd_lo, rs, rm,
            )?,
            FastOp::HalfwordMultiply {
                class,
                rd,
                rn,
                rs,
                rm,
                x,
                y,
            } => {
                return self.execute_cached_halfword_multiply(word, class, rd, rn, rs, rm, x, y);
            }
            FastOp::DspMultiply {
                class,
                rd,
                ra,
                rs,
                rm,
                bit7,
                subtract,
                exchange_or_round,
            } => {
                return self.execute_cached_signed_dsp_multiply_instruction(
                    word,
                    class,
                    rd,
                    ra,
                    rs,
                    rm,
                    bit7,
                    subtract,
                    exchange_or_round,
                );
            }
            FastOp::Branch => self.branch_with_link(word),
            FastOp::Vfp => return self.execute_vfp(bus, word),
            FastOp::Media => return self.execute_media_instruction(word),
            FastOp::BranchExchange { rm } => {
                let target = self.regs[rm as usize];
                self.branch_exchange(target);
            }
            FastOp::Generic => unreachable!("handled above"),
        }
        Ok(StepEvent::Executed)
    }

    /// ALU core shared by the decoded data-processing forms. `rd` and `rn`
    /// are never R15 here.
    #[inline]
    pub(super) fn execute_alu(
        &mut self,
        opcode: u8,
        set_flags: bool,
        rn: u8,
        rd: u8,
        operand: u32,
        shifter_carry: bool,
    ) {
        let a = self.regs[usize::from(rn)];
        let carry_in = self.cpsr.c();
        // (result, Some((carry, overflow))) for arithmetic, None for logical.
        let (result, arithmetic) = match opcode {
            0x0 | 0x8 => (a & operand, None),
            0x1 | 0x9 => (a ^ operand, None),
            0x2 | 0xA => {
                let (v, c, o) = add_with_carry(a, !operand, true);
                (v, Some((c, o)))
            }
            0x3 => {
                let (v, c, o) = add_with_carry(operand, !a, true);
                (v, Some((c, o)))
            }
            0x4 | 0xB => {
                let (v, c, o) = add_with_carry(a, operand, false);
                (v, Some((c, o)))
            }
            0x5 => {
                let (v, c, o) = add_with_carry(a, operand, carry_in);
                (v, Some((c, o)))
            }
            0x6 => {
                let (v, c, o) = add_with_carry(a, !operand, carry_in);
                (v, Some((c, o)))
            }
            0x7 => {
                let (v, c, o) = add_with_carry(operand, !a, carry_in);
                (v, Some((c, o)))
            }
            0xC => (a | operand, None),
            0xD => (operand, None),
            0xE => (a & !operand, None),
            _ => (!operand, None),
        };
        if set_flags {
            let (carry, overflow) = arithmetic.unwrap_or((shifter_carry, self.cpsr.v()));
            self.cpsr
                .set_flags(result >> 31 != 0, result == 0, carry, overflow);
        }
        if !(0x8..=0xB).contains(&opcode) {
            self.regs[usize::from(rd)] = result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::FlatMemory;

    const MEMORY_SIZE: u32 = 0x2000;

    /// Small deterministic generator (xorshift) for the differential test.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as u32
        }
    }

    fn fresh_core(rng: &mut Rng) -> Arm11Core {
        let mut core = Arm11Core::default();
        for register in &mut core.regs[..15] {
            // Keep base registers inside the 64 KiB test memory most of the time.
            *register = if rng.next() & 1 == 0 {
                0x800 + (rng.next() & 0xFFC)
            } else {
                rng.next()
            };
        }
        core.regs[PC] = 0x100;
        let flags = rng.next() & 0xF000_0000;
        core.cpsr = super::super::Psr((core.cpsr.0 & 0x0FFF_FFFF) | flags);
        core
    }

    /// Generates words biased toward the decoded classes.
    fn random_word(rng: &mut Rng) -> u32 {
        let raw = rng.next();
        let class = match rng.next() % 4 {
            0 => 0b000,
            1 => 0b001,
            2 => 0b010,
            _ => 0b101,
        };
        let condition = if rng.next().is_multiple_of(3) {
            rng.next() >> 28
        } else {
            0xE
        };
        (condition << 28) | (class << 25) | (raw & 0x01FF_FFFF)
    }

    #[test]
    fn decoded_execution_matches_the_generic_interpreter() {
        let mut rng = Rng(0x0123_4567_89AB_CDEF);
        let mut decoded_hits = 0;
        let mut template = FlatMemory::new(0, MEMORY_SIZE as usize);
        for index in (0..MEMORY_SIZE).step_by(4) {
            template.write32(index, rng.next()).unwrap();
        }
        for _ in 0..60_000 {
            let word = random_word(&mut rng);
            let seed_core = fresh_core(&mut rng);
            let mut memory_a = template.clone();
            let mut memory_b = memory_a.clone();
            let mut generic = seed_core.clone();
            let mut cached = seed_core;
            generic.branch_taken = false;
            cached.branch_taken = false;

            let expected = generic.execute_arm(&mut memory_a, word);
            let actual = cached.execute_arm_cached(&mut memory_b, word);
            if decode(word) != FastOp::Generic {
                decoded_hits += 1;
            }
            assert_eq!(
                format!("{expected:?}"),
                format!("{actual:?}"),
                "result for {word:#010X}"
            );
            assert_eq!(generic.regs, cached.regs, "registers for {word:#010X}");
            assert_eq!(generic.cpsr, cached.cpsr, "CPSR for {word:#010X}");
            assert_eq!(
                generic.branch_taken, cached.branch_taken,
                "branch for {word:#010X}"
            );
            for index in (0..MEMORY_SIZE).step_by(4) {
                assert_eq!(
                    memory_a.read32(index).unwrap(),
                    memory_b.read32(index).unwrap(),
                    "memory at {index:#X} for {word:#010X}"
                );
            }
        }
        assert!(
            decoded_hits > 15_000,
            "decoded forms exercised: {decoded_hits}"
        );
    }

    fn assert_cached_matches_generic(word: u32, mut generic: Arm11Core, template: &FlatMemory) {
        assert_ne!(
            decode(word),
            FastOp::Generic,
            "instruction should be cached: {word:#010X}"
        );
        let mut cached = generic.clone();
        let mut generic_memory = template.clone();
        let mut cached_memory = template.clone();
        generic.branch_taken = false;
        cached.branch_taken = false;

        let expected = generic.execute_arm(&mut generic_memory, word);
        let actual = cached.execute_arm_cached(&mut cached_memory, word);
        assert_eq!(
            format!("{expected:?}"),
            format!("{actual:?}"),
            "execution result for {word:#010X}",
        );
        assert_eq!(generic.regs, cached.regs, "registers for {word:#010X}");
        assert_eq!(generic.cpsr, cached.cpsr, "CPSR for {word:#010X}");
        assert_eq!(
            generic.branch_taken, cached.branch_taken,
            "branch state for {word:#010X}",
        );
        for address in (0..MEMORY_SIZE).step_by(4) {
            assert_eq!(
                generic_memory.read32(address).unwrap(),
                cached_memory.read32(address).unwrap(),
                "memory at {address:#X} for {word:#010X}",
            );
        }
    }

    #[test]
    fn cached_block_transfers_match_the_generic_interpreter() {
        let mut memory = FlatMemory::new(0, MEMORY_SIZE as usize);
        for address in (0..MEMORY_SIZE).step_by(4) {
            memory
                .write32(address, address.wrapping_mul(0x1020_4081) ^ 0xA55A_3CC3)
                .unwrap();
        }

        let mut core = Arm11Core::default();
        core.regs[PC] = 0x100;
        core.regs[0] = 0x800;
        core.regs[1] = 0x1122_3344;
        core.regs[2] = 0x5566_7788;
        core.regs[3] = 0x99AA_BBCC;
        core.regs[4] = 0x850;

        for word in [
            0xE8B0_000E, // LDMIA r0!, {r1-r3}
            0xE8A0_000E, // STMIA r0!, {r1-r3}
            0xE934_0006, // LDMDB r4!, {r1-r2}
        ] {
            assert_cached_matches_generic(word, core.clone(), &memory);
        }
    }

    #[test]
    fn cached_immediate_halfword_transfers_match_the_generic_interpreter() {
        let mut memory = FlatMemory::new(0, MEMORY_SIZE as usize);
        for address in (0..MEMORY_SIZE).step_by(4) {
            memory
                .write32(address, address.wrapping_mul(0x0101_0101) ^ 0x89AB_CDEF)
                .unwrap();
        }

        let mut core = Arm11Core::default();
        core.regs[PC] = 0x100;
        core.regs[0] = 0x800;
        core.regs[1] = 0x1234_5678;
        core.regs[2] = 0x8765_4321;

        for word in [
            0xE1D0_10B4, // LDRH r1, [r0, #4]
            0xE1C0_10B4, // STRH r1, [r0, #4]
            0xE1D0_20D1, // LDRSB r2, [r0, #1]
            0xE1D0_20F4, // LDRSH r2, [r0, #4]
        ] {
            assert_cached_matches_generic(word, core.clone(), &memory);
        }

        // Use a small in-range Rm value so the register-offset forms exercise
        // successful data accesses and write-back semantics, not only faults.
        let mut register_offset_core = core;
        register_offset_core.regs[2] = 4;
        for word in [
            0xE190_10B2, // LDRH r1, [r0, r2]
            0xE180_10B2, // STRH r1, [r0, r2]
            0xE190_30D2, // LDRSB r3, [r0, r2]
            0xE190_30F2, // LDRSH r3, [r0, r2]
            0xE110_10B2, // LDRH r1, [r0, -r2]
            0xE090_10B2, // LDRH r1, [r0], r2
        ] {
            assert_cached_matches_generic(word, register_offset_core.clone(), &memory);
        }
    }

    #[test]
    fn cached_multiply_families_match_the_generic_interpreter() {
        let memory = FlatMemory::new(0, MEMORY_SIZE as usize);
        let mut core = Arm11Core::default();
        core.regs[PC] = 0x100;
        core.regs[1] = 0x1234_5678;
        core.regs[2] = 0x8765_4321;
        core.regs[3] = 0x0102_0304;
        core.regs[4] = 0xF123_4567;
        core.regs[5] = 0xFEDC_BA98;
        core.regs[6] = 0x7654_3210;

        for word in [
            0xE003_0291, // MUL r3, r1, r2
            0xE023_4291, // MLA r3, r1, r2, r4
            0xE086_5291, // UMULL r5, r6, r1, r2
            0xE0C6_5291, // SMULL r5, r6, r1, r2
            0xE0A6_5291, // UMLAL r5, r6, r1, r2
            0xE105_42A1, // SMLAxy r5, r1, r2, r4
            0xE125_42C1, // SMLAWy r5, r1, r2, r4
            0xE125_02E1, // SMULWy r5, r1, r2
            0xE145_62C1, // SMLALxy r5, r6, r1, r2
            0xE165_02E1, // SMULxy r5, r1, r2
            0xE704_5211, // SMLAD r4, r1, r2, r5
            0xE704_F211, // SMUAD r4, r1, r2
            0xE704_5271, // SMLSDX r4, r1, r2, r5
            0xE744_5211, // SMLALD r4, r5, r1, r2
            0xE754_5211, // SMMLA r4, r1, r2, r5
            0xE754_F231, // SMMULR r4, r1, r2
            0xE754_52D1, // SMMLS r4, r1, r2, r5
        ] {
            assert_cached_matches_generic(word, core.clone(), &memory);
        }
    }

    #[test]
    fn cache_hits_reuse_the_decoded_entry_and_never_alias_empty_slots() {
        let mut cache = DecodeCache::default();
        let add = 0xE280_0001; // add r0, r0, #1
        assert_ne!(cache.lookup(add).op, FastOp::Generic);
        assert_eq!(cache.lookup(add).word, add);
        assert_eq!(cache.lookup(u32::MAX).op, FastOp::Generic);
    }
}
