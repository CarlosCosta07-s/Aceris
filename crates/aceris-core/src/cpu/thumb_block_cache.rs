//! Bounded cache of straight-line Thumb blocks from immutable executable text.
//!
//! Only common arithmetic encodings already supported by the Thumb fast
//! interpreter are cached. Branches, memory operations and all generic
//! instructions remain on the existing per-instruction path.

use super::thumb::{ThumbDecodeCache, ThumbFastOp};
use crate::memory::Bus;

const CACHE_ENTRIES: usize = 4096;
const BLOCK_MAX_INSTRUCTIONS: usize = 32;

#[derive(Clone, Copy, Debug)]
pub(super) struct ThumbBlock {
    start_pc: u32,
    backing_id: u64,
    backing_offset: u64,
    mode: u32,
    len: u8,
    operations: [ThumbFastOp; BLOCK_MAX_INSTRUCTIONS],
}

impl ThumbBlock {
    pub(super) fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub(super) fn operation(&self, index: usize) -> Option<ThumbFastOp> {
        (index < self.len()).then_some(self.operations[index])
    }
}

/// Counters for the immutable-text Thumb block cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThumbBlockCacheStats {
    pub lookups: u64,
    pub hits: u64,
    pub misses: u64,
    pub compiled_blocks: u64,
    pub compiled_instructions: u64,
    pub non_cacheable_fallbacks: u64,
}

/// Direct-mapped Thumb block cache tied to a bus-certified immutable backing.
#[derive(Clone)]
pub(super) struct ThumbBlockCache {
    entries: Box<[Option<ThumbBlock>]>,
    stats: ThumbBlockCacheStats,
}

impl Default for ThumbBlockCache {
    fn default() -> Self {
        Self {
            entries: vec![None; CACHE_ENTRIES].into_boxed_slice(),
            stats: ThumbBlockCacheStats::default(),
        }
    }
}

impl std::fmt::Debug for ThumbBlockCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbBlockCache").finish_non_exhaustive()
    }
}

impl ThumbBlockCache {
    #[inline]
    fn slot(pc: u32, mode: u32) -> usize {
        ((pc >> 1) as usize ^ mode as usize) & (CACHE_ENTRIES - 1)
    }

    /// Returns a cached block or compiles one from a proven immutable range.
    ///
    /// Every halfword is checked for executable backing identity and contiguous
    /// offset. The first unsupported encoding ends the block and is executed by
    /// the normal fast-interpreter fallback.
    pub(super) fn lookup_slot<B: Bus + ?Sized>(
        &mut self,
        pc: u32,
        mode: u32,
        bus: &mut B,
        decode_cache: &mut ThumbDecodeCache,
    ) -> Option<usize> {
        self.stats.lookups = self.stats.lookups.saturating_add(1);
        if pc & 1 != 0 {
            self.record_fallback();
            return None;
        }

        let slot = Self::slot(pc, mode);
        if let Some(block) = self.entries[slot].as_ref() {
            if block.start_pc == pc && block.mode == mode {
                let cached_size = u32::from(block.len) * 2;
                let valid = bus
                    .immutable_instruction_location(pc, cached_size)
                    .is_some_and(|location| {
                        location.backing_id == block.backing_id
                            && location.offset == block.backing_offset
                    });
                if valid {
                    self.stats.hits = self.stats.hits.saturating_add(1);
                    return Some(slot);
                }
            }
        }

        let Some(first_location) = bus.immutable_instruction_location(pc, 2) else {
            self.record_fallback();
            return None;
        };

        self.stats.misses = self.stats.misses.saturating_add(1);
        let mut operations = [ThumbFastOp::Generic; BLOCK_MAX_INSTRUCTIONS];
        let mut len = 0usize;

        for index in 0..BLOCK_MAX_INSTRUCTIONS {
            let byte_offset = u32::try_from(index.checked_mul(2)?).ok()?;
            let address = pc.checked_add(byte_offset)?;
            let Some(location) = bus.immutable_instruction_location(address, 2) else {
                break;
            };
            if location.backing_id != first_location.backing_id
                || location.offset != first_location.offset.checked_add(u64::from(byte_offset))?
            {
                break;
            }

            let Some(encoding) = bus.fetch16_speculative(address) else {
                break;
            };
            let operation = decode_cache.lookup(encoding);
            if operation == ThumbFastOp::Generic {
                break;
            }
            operations[len] = operation;
            len += 1;
        }

        if len == 0 {
            self.record_fallback();
            return None;
        }

        let block = ThumbBlock {
            start_pc: pc,
            backing_id: first_location.backing_id,
            backing_offset: first_location.offset,
            mode,
            len: u8::try_from(len).ok()?,
            operations,
        };
        self.entries[slot] = Some(block);
        self.stats.compiled_blocks = self.stats.compiled_blocks.saturating_add(1);
        self.stats.compiled_instructions = self
            .stats
            .compiled_instructions
            .saturating_add(block.len() as u64);
        Some(slot)
    }

    /// Copying lookup kept for callers and tests that want an owned block.
    #[allow(dead_code)]
    pub(super) fn block_for<B: Bus + ?Sized>(
        &mut self,
        pc: u32,
        mode: u32,
        bus: &mut B,
        decode_cache: &mut ThumbDecodeCache,
    ) -> Option<ThumbBlock> {
        let slot = self.lookup_slot(pc, mode, bus, decode_cache)?;
        self.entries[slot]
    }

    /// Instruction count of the block in `slot`.
    #[inline]
    pub(super) fn len_at(&self, slot: usize) -> usize {
        self.entries[slot].as_ref().map_or(0, |block| block.len())
    }

    /// Copies a single entry of the block in `slot` (no whole-block copy).
    #[inline]
    pub(super) fn operation_at(&self, slot: usize, index: usize) -> Option<ThumbFastOp> {
        self.entries[slot]
            .as_ref()
            .and_then(|block| block.operation(index))
    }

    fn record_fallback(&mut self) {
        self.stats.non_cacheable_fallbacks = self.stats.non_cacheable_fallbacks.saturating_add(1);
    }

    pub(super) fn stats(&self) -> ThumbBlockCacheStats {
        self.stats
    }

    pub(super) fn take_stats(&mut self) -> ThumbBlockCacheStats {
        std::mem::take(&mut self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{Arm11Core, FastRunExit, Psr};
    use crate::memory::{Bus, FlatMemory, ImmutableCodeLocation};
    use aceris_common::Result;

    const CODE_BASE: u32 = 0x2000;
    const CODE: [u16; 7] = [
        0x2001, // MOVS r0, #1
        0x3001, // ADDS r0, #1
        0x2880, // CMP r0, #0x80
        0x4008, // ANDS r0, r1
        0x4048, // EORS r0, r1
        0x4308, // ORRS r0, r1
        0xE7F8, // B back to CODE_BASE
    ];

    struct ImmutableThumbTextBus {
        memory: FlatMemory,
        base: u32,
        size: u32,
        backing_id: u64,
        expose_immutable_text: bool,
    }

    impl ImmutableThumbTextBus {
        fn new(expose_immutable_text: bool) -> Self {
            let size = (CODE.len() * 2) as u32;
            let mut memory = FlatMemory::new(CODE_BASE, size as usize);
            for (index, encoding) in CODE.iter().copied().enumerate() {
                Bus::write16(&mut memory, CODE_BASE + (index as u32 * 2), encoding).unwrap();
            }
            Self {
                memory,
                base: CODE_BASE,
                size,
                backing_id: 17,
                expose_immutable_text,
            }
        }
    }

    impl Bus for ImmutableThumbTextBus {
        fn read8(&mut self, address: u32) -> Result<u8> {
            Bus::read8(&mut self.memory, address)
        }

        fn write8(&mut self, address: u32, value: u8) -> Result<()> {
            Bus::write8(&mut self.memory, address, value)
        }

        fn immutable_instruction_location(
            &mut self,
            address: u32,
            size: u32,
        ) -> Option<ImmutableCodeLocation> {
            if !self.expose_immutable_text || size == 0 {
                return None;
            }
            let offset = address.checked_sub(self.base)?;
            let end = offset.checked_add(size)?;
            (end <= self.size).then_some(ImmutableCodeLocation {
                backing_id: self.backing_id,
                offset: u64::from(offset),
            })
        }
    }

    fn thumb_cpu() -> Arm11Core {
        let mut cpu = Arm11Core::new();
        cpu.regs[15] = CODE_BASE;
        cpu.regs[1] = 0x0F;
        cpu.cpsr.set_thumb(true);
        cpu
    }

    #[test]
    fn compiles_and_reuses_a_straight_line_immutable_thumb_block() {
        let mut bus = ImmutableThumbTextBus::new(true);
        let mut cache = ThumbBlockCache::default();
        let mut decode = ThumbDecodeCache::default();

        let block = cache
            .block_for(CODE_BASE, Psr::SUPERVISOR_MODE, &mut bus, &mut decode)
            .expect("the common arithmetic and register-ALU instructions should compile");
        assert_eq!(block.len(), 6);
        assert!(matches!(
            block.operation(0),
            Some(ThumbFastOp::Immediate { operation: 0, .. })
        ));
        assert!(matches!(
            block.operation(1),
            Some(ThumbFastOp::Immediate { operation: 2, .. })
        ));
        assert!(matches!(
            block.operation(2),
            Some(ThumbFastOp::Immediate { operation: 1, .. })
        ));
        assert!(matches!(
            block.operation(3),
            Some(ThumbFastOp::AluRegister { operation: 0, .. })
        ));
        assert!(matches!(
            block.operation(4),
            Some(ThumbFastOp::AluRegister { operation: 1, .. })
        ));
        assert!(matches!(
            block.operation(5),
            Some(ThumbFastOp::AluRegister { operation: 12, .. })
        ));

        let reused = cache
            .block_for(CODE_BASE, Psr::SUPERVISOR_MODE, &mut bus, &mut decode)
            .expect("the second lookup should reuse the cached block");
        assert_eq!(reused.len(), 6);
        let stats = cache.stats();
        assert_eq!(stats.compiled_blocks, 1);
        assert_eq!(stats.compiled_instructions, 6);
        assert_eq!(stats.hits, 1);
    }

    #[test]
    fn fast_loop_matches_precise_thumb_execution_across_cached_branches() {
        let mut fast_bus = ImmutableThumbTextBus::new(true);
        let mut precise_bus = ImmutableThumbTextBus::new(true);
        let mut fast_cpu = thumb_cpu();
        let mut precise_cpu = thumb_cpu();

        for _ in 0..32 {
            precise_cpu.step(&mut precise_bus).unwrap();
        }
        let (executed, exit) = fast_cpu.run_fast(&mut fast_bus, 32).unwrap();

        assert_eq!(executed, 32);
        assert_eq!(exit, FastRunExit::Budget);
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert_eq!(fast_cpu.pc(), precise_cpu.pc());

        let stats = fast_cpu.thumb_block_cache_stats();
        assert_eq!(stats.compiled_blocks, 1);
        assert_eq!(stats.compiled_instructions, 6);
        assert!(stats.hits >= 1);
    }

    #[test]
    fn writable_or_unidentified_text_never_enters_the_thumb_block_cache() {
        let mut bus = ImmutableThumbTextBus::new(false);
        let mut cpu = thumb_cpu();
        let (executed, exit) = cpu.run_fast(&mut bus, 3).unwrap();

        assert_eq!(executed, 3);
        assert_eq!(exit, FastRunExit::Budget);
        let stats = cpu.thumb_block_cache_stats();
        assert_eq!(stats.compiled_blocks, 0);
        assert_eq!(stats.compiled_instructions, 0);
        assert!(stats.non_cacheable_fallbacks > 0);
    }
}
