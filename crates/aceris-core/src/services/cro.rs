//! CRO0 relocatable-module logic for the `ldr:ro` HLE service.
//!
//! The format facts (header word order, table entry layouts, relocation
//! semantics) were taken from the public 3dbrew `CRO0` documentation and
//! observed emulator behaviour; the code here is an independent
//! implementation. Memory is abstracted behind [`CroMemory`] so the logic is
//! testable without a process image.
//!
//! Supported relocation types are `Nothing`, absolute (2, 38) and relative
//! (3). Branch-style relocations (10, 28, 29, 42) are reported as a format
//! error instead of being applied.

use std::collections::HashMap;

pub const CRO_HEADER_SIZE: u32 = 0x138;
pub const CRO_HASH_SIZE: u32 = 0x80;
pub const MAGIC_CRO0: u32 = 0x304F_5243;

pub const ERROR_ILLEGAL_ADDRESS: u32 = 0xE161_2C0F;
pub const ERROR_BUFFER_TOO_SMALL: u32 = 0xE0E1_2C1F;

/// Result code used for malformed CRO content.
pub const fn format_error(description: u32) -> u32 {
    0xD901_2C00 | description
}

pub type CroResult<T> = Result<T, u32>;

/// Word-granular access to the address space the modules live in.
pub trait CroMemory {
    fn read_u8(&self, address: u32) -> Option<u8>;
    fn read_u32(&self, address: u32) -> Option<u32>;
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()>;
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()>;
}

/// Header word indices (the header starts `CRO_HASH_SIZE` bytes into the file).
mod field {
    pub const MAGIC: u32 = 0;
    pub const NAME_OFFSET: u32 = 1;
    pub const NEXT: u32 = 2;
    pub const PREVIOUS: u32 = 3;
    pub const FILE_SIZE: u32 = 4;
    pub const BSS_SIZE: u32 = 5;
    pub const FIXED_SIZE: u32 = 6;
    pub const ON_UNRESOLVED: u32 = 11;
    pub const CODE_OFFSET: u32 = 12;
    #[cfg(test)]
    pub const DATA_OFFSET: u32 = 14;
    pub const MODULE_NAME_OFFSET: u32 = 16;
    pub const MODULE_NAME_SIZE: u32 = 17;
    pub const SEGMENT_TABLE_OFFSET: u32 = 18;
    pub const SEGMENT_NUM: u32 = 19;
    pub const EXPORT_NAMED_OFFSET: u32 = 20;
    pub const EXPORT_NAMED_NUM: u32 = 21;
    pub const EXPORT_INDEXED_OFFSET: u32 = 22;
    pub const EXPORT_STRINGS_OFFSET: u32 = 24;
    pub const EXPORT_STRINGS_SIZE: u32 = 25;
    pub const EXPORT_TREE_OFFSET: u32 = 26;
    pub const EXPORT_TREE_NUM: u32 = 27;
    pub const IMPORT_MODULE_OFFSET: u32 = 28;
    pub const IMPORT_MODULE_NUM: u32 = 29;
    pub const EXTERNAL_RELOC_OFFSET: u32 = 30;
    pub const EXTERNAL_RELOC_NUM: u32 = 31;
    pub const IMPORT_NAMED_OFFSET: u32 = 32;
    pub const IMPORT_NAMED_NUM: u32 = 33;
    pub const IMPORT_INDEXED_OFFSET: u32 = 34;
    pub const IMPORT_INDEXED_NUM: u32 = 35;
    pub const IMPORT_ANON_OFFSET: u32 = 36;
    pub const IMPORT_ANON_NUM: u32 = 37;
    pub const IMPORT_STRINGS_OFFSET: u32 = 38;
    pub const IMPORT_STRINGS_SIZE: u32 = 39;
    pub const INTERNAL_RELOC_OFFSET: u32 = 42;
    pub const INTERNAL_RELOC_NUM: u32 = 43;
    /// Number of header words (the end of the unfixed header).
    pub const END: u32 = 46;
}

/// Entry size for each (offset, size) pair from `CODE_OFFSET` onwards.
const ENTRY_SIZES: [u32; 17] = [1, 1, 1, 12, 8, 4, 1, 8, 20, 12, 8, 8, 8, 1, 8, 12, 12];
/// Offset-field order that the file layout requires to be non-decreasing.
const OFFSET_ORDER: [u32; 18] = [
    12, 16, 18, 20, 26, 22, 24, 28, 30, 32, 34, 36, 38, 40, 42, 44, 14, 4,
];

const SEGMENT_DATA: u32 = 2;
const SEGMENT_BSS: u32 = 3;
const RELOC_NOTHING: u8 = 0;
const RELOC_ABSOLUTE: u8 = 2;
const RELOC_RELATIVE: u8 = 3;
const RELOC_THUMB_BRANCH: u8 = 10;
const RELOC_ARM_BRANCH: u8 = 28;
const RELOC_ABSOLUTE2: u8 = 38;

fn mem_u32<M: CroMemory>(m: &M, a: u32) -> CroResult<u32> {
    m.read_u32(a).ok_or(ERROR_ILLEGAL_ADDRESS)
}
fn put_u32<M: CroMemory>(m: &mut M, a: u32, v: u32) -> CroResult<()> {
    m.write_u32(a, v).ok_or(ERROR_ILLEGAL_ADDRESS)
}

/// Reads a NUL-terminated string of at most `max` bytes.
pub fn read_c_string<M: CroMemory>(m: &M, address: u32, max: u32) -> CroResult<String> {
    let mut bytes = Vec::new();
    for i in 0..max {
        let b = m
            .read_u8(address.wrapping_add(i))
            .ok_or(ERROR_ILLEGAL_ADDRESS)?;
        if b == 0 {
            break;
        }
        bytes.push(b);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A handle onto a CRO loaded (or being loaded) at `base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cro {
    pub base: u32,
}

impl Cro {
    pub const fn new(base: u32) -> Self {
        Self { base }
    }

    fn field_address(self, field: u32) -> u32 {
        self.base + CRO_HASH_SIZE + field * 4
    }
    pub fn get<M: CroMemory>(self, m: &M, field: u32) -> CroResult<u32> {
        mem_u32(m, self.field_address(field))
    }
    fn set<M: CroMemory>(self, m: &mut M, field: u32, value: u32) -> CroResult<()> {
        put_u32(m, self.field_address(field), value)
    }
    fn entry<M: CroMemory>(
        self,
        m: &M,
        table: u32,
        index: u32,
        size: u32,
        word: u32,
    ) -> CroResult<u32> {
        mem_u32(m, self.get(m, table)? + index * size + word * 4)
    }
    fn set_entry<M: CroMemory>(
        self,
        m: &mut M,
        table: u32,
        index: u32,
        size: u32,
        word: u32,
        value: u32,
    ) -> CroResult<()> {
        let base = self.get(m, table)?;
        put_u32(m, base + index * size + word * 4, value)
    }

    pub fn module_name<M: CroMemory>(self, m: &M) -> CroResult<String> {
        read_c_string(
            m,
            self.get(m, field::MODULE_NAME_OFFSET)?,
            self.get(m, field::MODULE_NAME_SIZE)?,
        )
    }
    pub fn file_size<M: CroMemory>(self, m: &M) -> CroResult<u32> {
        self.get(m, field::FILE_SIZE)
    }
    pub fn next<M: CroMemory>(self, m: &M) -> CroResult<u32> {
        self.get(m, field::NEXT)
    }
    pub fn previous<M: CroMemory>(self, m: &M) -> CroResult<u32> {
        self.get(m, field::PREVIOUS)
    }

    /// Converts a segment tag (4-bit index, 28-bit offset) to an address; 0 if invalid.
    pub fn segment_tag_address<M: CroMemory>(self, m: &M, tag: u32) -> CroResult<u32> {
        let index = tag & 0xF;
        let offset = tag >> 4;
        if index >= self.get(m, field::SEGMENT_NUM)? {
            return Ok(0);
        }
        let size = self.entry(m, field::SEGMENT_TABLE_OFFSET, index, 12, 1)?;
        if offset >= size {
            return Ok(0);
        }
        Ok(self.entry(m, field::SEGMENT_TABLE_OFFSET, index, 12, 0)? + offset)
    }

    fn unresolved_address<M: CroMemory>(self, m: &M) -> CroResult<u32> {
        let tag = self.get(m, field::ON_UNRESOLVED)?;
        self.segment_tag_address(m, tag)
    }

    // ---- relocation primitives -------------------------------------------------

    fn apply_relocation<M: CroMemory>(
        m: &mut M,
        target: u32,
        kind: u8,
        addend: u32,
        symbol: u32,
        future_target: u32,
    ) -> CroResult<()> {
        match kind {
            RELOC_NOTHING => Ok(()),
            RELOC_ABSOLUTE | RELOC_ABSOLUTE2 => put_u32(m, target, symbol.wrapping_add(addend)),
            RELOC_RELATIVE => put_u32(
                m,
                target,
                symbol.wrapping_add(addend).wrapping_sub(future_target),
            ),
            RELOC_ARM_BRANCH => {
                // ARM B/BL: signed word offset to the target in bits 23:0.
                let delta = symbol.wrapping_add(addend).wrapping_sub(future_target) as i32;
                if delta & 3 != 0 || !(-(1 << 25)..(1 << 25)).contains(&delta) {
                    return Err(format_error(0x22));
                }
                let old = m.read_u32(target).ok_or(ERROR_ILLEGAL_ADDRESS)?;
                put_u32(
                    m,
                    target,
                    (old & 0xFF00_0000) | ((delta >> 2) as u32 & 0x00FF_FFFF),
                )
            }
            RELOC_THUMB_BRANCH => {
                // Thumb BL pair: 22 bits of halfword offset split over two
                // halfwords, each keeping its 5-bit opcode prefix.
                let delta = symbol.wrapping_add(addend).wrapping_sub(future_target) as i32;
                if delta & 1 != 0 || !(-(1 << 22)..(1 << 22)).contains(&delta) {
                    return Err(format_error(0x22));
                }
                let offset = (delta >> 1) as u32;
                let high = 0xF000 | ((offset >> 11) & 0x7FF);
                let low = 0xF800 | (offset & 0x7FF);
                for (index, value) in [(0u32, high), (2, low)] {
                    let address = target.wrapping_add(index);
                    m.write_u8(address, value as u8)
                        .ok_or(ERROR_ILLEGAL_ADDRESS)?;
                    m.write_u8(address.wrapping_add(1), (value >> 8) as u8)
                        .ok_or(ERROR_ILLEGAL_ADDRESS)?;
                }
                Ok(())
            }
            _ => Err(format_error(0x22)),
        }
    }

    fn clear_relocation<M: CroMemory>(m: &mut M, target: u32, kind: u8) -> CroResult<()> {
        match kind {
            RELOC_NOTHING => Ok(()),
            RELOC_ABSOLUTE | RELOC_ABSOLUTE2 | RELOC_RELATIVE => put_u32(m, target, 0),
            // Branch instructions are left as they are: the previous encoding
            // is not recorded, so there is nothing to restore.
            RELOC_ARM_BRANCH | RELOC_THUMB_BRANCH => Ok(()),
            _ => Err(format_error(0x22)),
        }
    }

    /// External relocation entries are `{tag, type|batch_end<<8|resolved<<16, addend}`.
    fn read_external<M: CroMemory>(
        self,
        m: &M,
        address: u32,
    ) -> CroResult<(u32, u8, bool, bool, u32)> {
        let tag = mem_u32(m, address)?;
        let word = mem_u32(m, address + 4)?;
        let addend = mem_u32(m, address + 8)?;
        Ok((
            tag,
            word as u8,
            (word >> 8) & 0xFF != 0,
            (word >> 16) & 0xFF != 0,
            addend,
        ))
    }

    fn batch_resolved<M: CroMemory>(self, m: &M, batch: u32) -> CroResult<bool> {
        Ok((mem_u32(m, batch + 4)? >> 16) & 0xFF != 0)
    }

    fn set_batch_resolved<M: CroMemory>(
        self,
        m: &mut M,
        batch: u32,
        resolved: bool,
    ) -> CroResult<()> {
        let word = mem_u32(m, batch + 4)?;
        put_u32(
            m,
            batch + 4,
            (word & !0x00FF_0000) | (u32::from(resolved) << 16),
        )
    }

    /// Applies (or, with `reset`, un-applies) every relocation in a batch.
    pub fn apply_relocation_batch<M: CroMemory>(
        self,
        m: &mut M,
        batch: u32,
        symbol: u32,
        reset: bool,
    ) -> CroResult<()> {
        if symbol == 0 && !reset {
            return Err(format_error(0x10));
        }
        let mut address = batch;
        loop {
            let (tag, kind, end, _, addend) = self.read_external(m, address)?;
            let target = self.segment_tag_address(m, tag)?;
            if target == 0 {
                return Err(format_error(0x12));
            }
            Self::apply_relocation(m, target, kind, addend, symbol, target)?;
            if end {
                break;
            }
            address += 12;
        }
        self.set_batch_resolved(m, batch, !reset)
    }

    // ---- rebase ------------------------------------------------------------------

    fn rebase_header<M: CroMemory>(self, m: &mut M, cro_size: u32) -> CroResult<()> {
        let bad = format_error(0x11);
        if self.get(m, field::MAGIC)? != MAGIC_CRO0
            || self.get(m, field::NEXT)? != 0
            || self.get(m, field::PREVIOUS)? != 0
            || self.get(m, field::FILE_SIZE)? > 0x1000_0000
            || self.get(m, field::BSS_SIZE)? > 0x1000_0000
            || self.get(m, field::FIXED_SIZE)? != 0
            || self.get(m, field::CODE_OFFSET)? < CRO_HEADER_SIZE
        {
            return Err(bad);
        }
        let mut previous = self.get(m, OFFSET_ORDER[0])?;
        for &f in &OFFSET_ORDER[1..] {
            let current = self.get(m, f)?;
            if current < previous {
                return Err(bad);
            }
            previous = current;
        }
        let name = self.get(m, field::NAME_OFFSET)?;
        if name != 0 {
            self.set(m, field::NAME_OFFSET, name.wrapping_add(self.base))?;
        }
        let mut f = field::CODE_OFFSET;
        while f < field::END {
            let v = self.get(m, f)?;
            if v != 0 {
                self.set(m, f, v.wrapping_add(self.base))?;
            }
            f += 2;
        }
        let file_end = u64::from(self.base) + u64::from(cro_size);
        let mut f = field::CODE_OFFSET;
        for size in ENTRY_SIZES {
            let end = u64::from(self.get(m, f)?) + u64::from(self.get(m, f + 1)?) * u64::from(size);
            if end > file_end {
                return Err(bad);
            }
            f += 2;
        }
        Ok(())
    }

    fn verify_string_table<M: CroMemory>(
        self,
        m: &M,
        offset_field: u32,
        size_field: u32,
    ) -> CroResult<()> {
        let size = self.get(m, size_field)?;
        if size != 0 {
            let last = m
                .read_u8(self.get(m, offset_field)? + size - 1)
                .ok_or(ERROR_ILLEGAL_ADDRESS)?;
            if last != 0 {
                return Err(format_error(0x0B));
            }
        }
        Ok(())
    }

    /// Returns the previous `.data` segment address.
    fn rebase_segments<M: CroMemory>(
        self,
        m: &mut M,
        cro_size: u32,
        data: (u32, u32),
        bss: (u32, u32),
    ) -> CroResult<u32> {
        let mut previous_data = 0;
        for i in 0..self.get(m, field::SEGMENT_NUM)? {
            let offset = self.entry(m, field::SEGMENT_TABLE_OFFSET, i, 12, 0)?;
            let size = self.entry(m, field::SEGMENT_TABLE_OFFSET, i, 12, 1)?;
            let kind = self.entry(m, field::SEGMENT_TABLE_OFFSET, i, 12, 2)?;
            let new_offset = if kind == SEGMENT_DATA {
                if size == 0 {
                    offset
                } else if size > data.1 {
                    return Err(ERROR_BUFFER_TOO_SMALL);
                } else {
                    previous_data = offset;
                    data.0
                }
            } else if kind == SEGMENT_BSS {
                if size == 0 {
                    offset
                } else if size > bss.1 {
                    return Err(ERROR_BUFFER_TOO_SMALL);
                } else {
                    bss.0
                }
            } else if offset != 0 {
                let rebased = offset.wrapping_add(self.base);
                if rebased > self.base.wrapping_add(cro_size) {
                    return Err(format_error(0x19));
                }
                rebased
            } else {
                offset
            };
            self.set_entry(m, field::SEGMENT_TABLE_OFFSET, i, 12, 0, new_offset)?;
        }
        Ok(previous_data.wrapping_add(self.base))
    }

    /// Rebases `word` of every entry in a table, range-checking against `[lo, hi]`.
    #[allow(clippy::too_many_arguments)]
    fn rebase_table_word<M: CroMemory>(
        self,
        m: &mut M,
        table: u32,
        count: u32,
        size: u32,
        word: u32,
        lo: u32,
        hi: u32,
        inclusive_end: bool,
        error: u32,
    ) -> CroResult<()> {
        for i in 0..self.get(m, count)? {
            let value = self.entry(m, table, i, size, word)?;
            if value == 0 {
                continue;
            }
            let rebased = value.wrapping_add(self.base);
            let out = rebased < lo
                || if inclusive_end {
                    rebased > hi
                } else {
                    rebased >= hi
                };
            if out {
                return Err(format_error(error));
            }
            self.set_entry(m, table, i, size, word, rebased)?;
        }
        Ok(())
    }

    fn table_end<M: CroMemory>(self, m: &M, offset: u32, num: u32, size: u32) -> CroResult<u32> {
        Ok(self
            .get(m, offset)?
            .wrapping_add(self.get(m, num)?.wrapping_mul(size)))
    }

    fn reset_external_relocations<M: CroMemory>(self, m: &mut M) -> CroResult<()> {
        let unresolved = self.unresolved_address(m)?;
        let num = self.get(m, field::EXTERNAL_RELOC_NUM)?;
        let table = self.get(m, field::EXTERNAL_RELOC_OFFSET)?;
        if num == 0 {
            return Ok(());
        }
        let (_, _, last_end, _, _) = self.read_external(m, table + (num - 1) * 12)?;
        if !last_end {
            return Err(format_error(0x12));
        }
        let mut batch_begin = true;
        for i in 0..num {
            let address = table + i * 12;
            let (tag, kind, end, _, addend) = self.read_external(m, address)?;
            let target = self.segment_tag_address(m, tag)?;
            if target == 0 {
                return Err(format_error(0x12));
            }
            Self::apply_relocation(m, target, kind, addend, unresolved, target)?;
            if batch_begin {
                self.set_batch_resolved(m, address, false)?;
            }
            batch_begin = end;
        }
        Ok(())
    }

    fn apply_internal_relocations<M: CroMemory>(self, m: &mut M) -> CroResult<()> {
        let segments = self.get(m, field::SEGMENT_NUM)?;
        let table = self.get(m, field::INTERNAL_RELOC_OFFSET)?;
        for i in 0..self.get(m, field::INTERNAL_RELOC_NUM)? {
            let address = table + i * 12;
            let tag = mem_u32(m, address)?;
            let word = mem_u32(m, address + 4)?;
            let addend = mem_u32(m, address + 8)?;
            let (kind, symbol_segment) = (word as u8, (word >> 8) & 0xFF);
            let future = self.segment_tag_address(m, tag)?;
            if future == 0 {
                return Err(format_error(0x15));
            }
            // The loader copies the file's `.data` into the user buffer before
            // rebasing, so relocations land directly in the final location.
            let target = future;
            if symbol_segment >= segments {
                return Err(format_error(0x15));
            }
            let symbol = self.entry(m, field::SEGMENT_TABLE_OFFSET, symbol_segment, 12, 0)?;
            Self::apply_relocation(m, target, kind, addend, symbol, future)?;
        }
        Ok(())
    }

    /// Rebases a freshly copied CRO image placed at `self.base`.
    ///
    /// `crs` is the static module (`None` when this module is the CRS itself).
    pub fn rebase<M: CroMemory>(
        self,
        m: &mut M,
        cro_size: u32,
        data: (u32, u32),
        bss: (u32, u32),
        is_crs: bool,
    ) -> CroResult<()> {
        self.rebase_header(m, cro_size)?;
        self.verify_string_table(m, field::MODULE_NAME_OFFSET, field::MODULE_NAME_SIZE)?;
        if !is_crs {
            self.rebase_segments(m, cro_size, data, bss)?;
        }

        let strings_lo = self.get(m, field::EXPORT_STRINGS_OFFSET)?;
        let strings_hi = strings_lo.wrapping_add(self.get(m, field::EXPORT_STRINGS_SIZE)?);
        self.rebase_table_word(
            m,
            field::EXPORT_NAMED_OFFSET,
            field::EXPORT_NAMED_NUM,
            8,
            0,
            strings_lo,
            strings_hi,
            false,
            0x11,
        )?;
        let tree_num = self.get(m, field::EXPORT_TREE_NUM)?;
        for i in 0..tree_num {
            let left = (self.entry(m, field::EXPORT_TREE_OFFSET, i, 8, 0)? >> 16) & 0x7FFF;
            let right = self.entry(m, field::EXPORT_TREE_OFFSET, i, 8, 1)? & 0x7FFF;
            if left >= tree_num || right >= tree_num {
                return Err(format_error(0x11));
            }
        }
        self.verify_string_table(m, field::EXPORT_STRINGS_OFFSET, field::EXPORT_STRINGS_SIZE)?;

        let import_strings_lo = self.get(m, field::IMPORT_STRINGS_OFFSET)?;
        let import_strings_hi =
            import_strings_lo.wrapping_add(self.get(m, field::IMPORT_STRINGS_SIZE)?);
        let indexed_lo = self.get(m, field::IMPORT_INDEXED_OFFSET)?;
        let indexed_hi = self.table_end(
            m,
            field::IMPORT_INDEXED_OFFSET,
            field::IMPORT_INDEXED_NUM,
            8,
        )?;
        let anon_lo = self.get(m, field::IMPORT_ANON_OFFSET)?;
        let anon_hi = self.table_end(m, field::IMPORT_ANON_OFFSET, field::IMPORT_ANON_NUM, 8)?;
        let reloc_lo = self.get(m, field::EXTERNAL_RELOC_OFFSET)?;
        let reloc_hi = self.table_end(
            m,
            field::EXTERNAL_RELOC_OFFSET,
            field::EXTERNAL_RELOC_NUM,
            12,
        )?;

        let t = field::IMPORT_MODULE_OFFSET;
        let n = field::IMPORT_MODULE_NUM;
        self.rebase_table_word(
            m,
            t,
            n,
            20,
            0,
            import_strings_lo,
            import_strings_hi,
            false,
            0x18,
        )?;
        self.rebase_table_word(m, t, n, 20, 1, indexed_lo, indexed_hi, true, 0x18)?;
        self.rebase_table_word(m, t, n, 20, 3, anon_lo, anon_hi, true, 0x18)?;

        self.reset_external_relocations(m)?;

        let (t, n) = (field::IMPORT_NAMED_OFFSET, field::IMPORT_NAMED_NUM);
        self.rebase_table_word(
            m,
            t,
            n,
            8,
            0,
            import_strings_lo,
            import_strings_hi,
            false,
            0x1B,
        )?;
        self.rebase_table_word(m, t, n, 8, 1, reloc_lo, reloc_hi, true, 0x1B)?;
        self.rebase_table_word(
            m,
            field::IMPORT_INDEXED_OFFSET,
            field::IMPORT_INDEXED_NUM,
            8,
            1,
            reloc_lo,
            reloc_hi,
            true,
            0x14,
        )?;
        self.rebase_table_word(
            m,
            field::IMPORT_ANON_OFFSET,
            field::IMPORT_ANON_NUM,
            8,
            1,
            reloc_lo,
            reloc_hi,
            true,
            0x17,
        )?;
        self.verify_string_table(m, field::IMPORT_STRINGS_OFFSET, field::IMPORT_STRINGS_SIZE)?;

        self.apply_internal_relocations(m)
    }

    // ---- symbols -------------------------------------------------------------------

    /// Looks up an exported named symbol through the module's export tree.
    pub fn find_export_named<M: CroMemory>(self, m: &M, name: &str) -> CroResult<u32> {
        if self.get(m, field::EXPORT_TREE_NUM)? == 0 {
            return Ok(0);
        }
        let bytes = name.as_bytes();
        let tree = |index: u32, word: u32| self.entry(m, field::EXPORT_TREE_OFFSET, index, 8, word);
        let mut next = tree(0, 0)? >> 16 & 0xFFFF;
        let mut steps = 0u32;
        let found = loop {
            steps += 1;
            if steps > self.get(m, field::EXPORT_TREE_NUM)? + 1 {
                return Ok(0);
            }
            let index = next & 0x7FFF;
            let node = tree(index, 0)?;
            if next & 0x8000 != 0 {
                break tree(index, 1)? >> 16;
            }
            let test_bit = node & 0xFFFF;
            let (byte, bit) = ((test_bit >> 3) as usize, test_bit & 7);
            let children = tree(index, 0)?;
            let (left, right) = ((children >> 16) & 0xFFFF, tree(index, 1)? & 0xFFFF);
            next = if byte >= bytes.len() || (bytes[byte] >> bit) & 1 == 0 {
                left
            } else {
                right
            };
        };
        if found >= self.get(m, field::EXPORT_NAMED_NUM)? {
            return Ok(0);
        }
        let name_offset = self.entry(m, field::EXPORT_NAMED_OFFSET, found, 8, 0)?;
        let tag = self.entry(m, field::EXPORT_NAMED_OFFSET, found, 8, 1)?;
        if read_c_string(m, name_offset, self.get(m, field::EXPORT_STRINGS_SIZE)?)? != name {
            return Ok(0);
        }
        self.segment_tag_address(m, tag)
    }

    /// Linear export lookup that does not depend on the export tree.
    pub fn find_export_linear<M: CroMemory>(self, m: &M, name: &str) -> CroResult<u32> {
        for i in 0..self.get(m, field::EXPORT_NAMED_NUM)? {
            let name_offset = self.entry(m, field::EXPORT_NAMED_OFFSET, i, 8, 0)?;
            if read_c_string(m, name_offset, self.get(m, field::EXPORT_STRINGS_SIZE)?)? == name {
                let tag = self.entry(m, field::EXPORT_NAMED_OFFSET, i, 8, 1)?;
                return self.segment_tag_address(m, tag);
            }
        }
        Ok(0)
    }

    // ---- registration and linking --------------------------------------------------

    /// Appends the module to the auto-link chain (via `next`) of `crs`, or to the
    /// manually linked chain (via `previous`) otherwise.
    pub fn register<M: CroMemory>(self, m: &mut M, crs: u32, auto_link: bool) -> CroResult<()> {
        let link = if auto_link {
            field::NEXT
        } else {
            field::PREVIOUS
        };
        let mut tail = Cro::new(crs);
        loop {
            let next = tail.get(m, link)?;
            if next == 0 {
                break;
            }
            tail = Cro::new(next);
        }
        tail.set(m, link, self.base)
    }

    pub fn unregister<M: CroMemory>(self, m: &mut M, crs: u32) -> CroResult<()> {
        for link in [field::NEXT, field::PREVIOUS] {
            let mut current = Cro::new(crs);
            loop {
                let next = current.get(m, link)?;
                if next == 0 {
                    break;
                }
                if next == self.base {
                    let after = self.get(m, link)?;
                    current.set(m, link, after)?;
                    self.set(m, link, 0)?;
                    break;
                }
                current = Cro::new(next);
            }
        }
        Ok(())
    }

    fn chain<M: CroMemory>(m: &M, crs: u32) -> CroResult<Vec<Cro>> {
        let mut chain = Vec::new();
        let mut current = crs;
        while current != 0 && chain.len() < 4096 {
            chain.push(Cro::new(current));
            current = Cro::new(current).next(m)?;
        }
        Ok(chain)
    }

    /// Resolves this module's imports from the auto-link chain and exports its
    /// symbols to modules that were waiting for them.
    pub fn link<M: CroMemory>(self, m: &mut M, crs: u32) -> CroResult<()> {
        let chain = Self::chain(m, crs)?;
        let strings = self.get(m, field::IMPORT_STRINGS_SIZE)?;
        for i in 0..self.get(m, field::IMPORT_NAMED_NUM)? {
            let name_offset = self.entry(m, field::IMPORT_NAMED_OFFSET, i, 8, 0)?;
            let batch = self.entry(m, field::IMPORT_NAMED_OFFSET, i, 8, 1)?;
            if self.batch_resolved(m, batch)? {
                continue;
            }
            let name = read_c_string(m, name_offset, strings)?;
            for source in &chain {
                let address = source.find_export_named(m, &name)?;
                if address != 0 {
                    self.apply_relocation_batch(m, batch, address, false)?;
                    break;
                }
            }
        }
        for i in 0..self.get(m, field::IMPORT_MODULE_NUM)? {
            let name_offset = self.entry(m, field::IMPORT_MODULE_OFFSET, i, 20, 0)?;
            let wanted = read_c_string(m, name_offset, strings)?;
            let indexed_table = self.entry(m, field::IMPORT_MODULE_OFFSET, i, 20, 1)?;
            let indexed_num = self.entry(m, field::IMPORT_MODULE_OFFSET, i, 20, 2)?;
            let anon_table = self.entry(m, field::IMPORT_MODULE_OFFSET, i, 20, 3)?;
            let anon_num = self.entry(m, field::IMPORT_MODULE_OFFSET, i, 20, 4)?;
            for source in &chain {
                if source.module_name(m)? != wanted {
                    continue;
                }
                for j in 0..indexed_num {
                    let index = mem_u32(m, indexed_table + j * 8)?;
                    let batch = mem_u32(m, indexed_table + j * 8 + 4)?;
                    let tag = source.entry(m, field::EXPORT_INDEXED_OFFSET, index, 4, 0)?;
                    let address = source.segment_tag_address(m, tag)?;
                    self.apply_relocation_batch(m, batch, address, false)?;
                }
                for j in 0..anon_num {
                    let tag = mem_u32(m, anon_table + j * 8)?;
                    let batch = mem_u32(m, anon_table + j * 8 + 4)?;
                    let address = source.segment_tag_address(m, tag)?;
                    self.apply_relocation_batch(m, batch, address, false)?;
                }
                break;
            }
        }
        // Export named symbols to modules that imported them before this one loaded.
        for target in &chain {
            if *target == self {
                continue;
            }
            let target_strings = target.get(m, field::IMPORT_STRINGS_SIZE)?;
            for i in 0..target.get(m, field::IMPORT_NAMED_NUM)? {
                let name_offset = target.entry(m, field::IMPORT_NAMED_OFFSET, i, 8, 0)?;
                let batch = target.entry(m, field::IMPORT_NAMED_OFFSET, i, 8, 1)?;
                if target.batch_resolved(m, batch)? {
                    continue;
                }
                let name = read_c_string(m, name_offset, target_strings)?;
                let address = self.find_export_named(m, &name)?;
                if address != 0 {
                    target.apply_relocation_batch(m, batch, address, false)?;
                }
            }
        }
        Ok(())
    }

    /// Resets every import this module resolved and every import of other
    /// modules that resolved to symbols exported by this one.
    pub fn unlink<M: CroMemory>(self, m: &mut M, crs: u32) -> CroResult<()> {
        let unresolved = self.unresolved_address(m)?;
        let mut batches = Vec::new();
        for (table, num) in [
            (field::IMPORT_NAMED_OFFSET, field::IMPORT_NAMED_NUM),
            (field::IMPORT_INDEXED_OFFSET, field::IMPORT_INDEXED_NUM),
            (field::IMPORT_ANON_OFFSET, field::IMPORT_ANON_NUM),
        ] {
            for i in 0..self.get(m, num)? {
                batches.push(self.entry(m, table, i, 8, 1)?);
            }
        }
        for batch in batches {
            self.apply_relocation_batch(m, batch, unresolved, true)?;
        }
        for target in Self::chain(m, crs)? {
            if target == self {
                continue;
            }
            let target_unresolved = target.unresolved_address(m)?;
            let strings = target.get(m, field::IMPORT_STRINGS_SIZE)?;
            for i in 0..target.get(m, field::IMPORT_NAMED_NUM)? {
                let name_offset = target.entry(m, field::IMPORT_NAMED_OFFSET, i, 8, 0)?;
                let batch = target.entry(m, field::IMPORT_NAMED_OFFSET, i, 8, 1)?;
                if !target.batch_resolved(m, batch)? {
                    continue;
                }
                let name = read_c_string(m, name_offset, strings)?;
                if self.find_export_named(m, &name)? != 0 {
                    target.apply_relocation_batch(m, batch, target_unresolved, true)?;
                }
            }
        }
        Ok(())
    }

    /// Clears all relocated words back to zero before the module is unloaded.
    pub fn clear_relocations<M: CroMemory>(self, m: &mut M) -> CroResult<()> {
        let table = self.get(m, field::EXTERNAL_RELOC_OFFSET)?;
        for i in 0..self.get(m, field::EXTERNAL_RELOC_NUM)? {
            let (tag, kind, ..) = self.read_external(m, table + i * 12)?;
            let target = self.segment_tag_address(m, tag)?;
            if target == 0 {
                return Err(format_error(0x12));
            }
            Self::clear_relocation(m, target, kind)?;
            self.set_batch_resolved(m, table + i * 12, false)?;
        }
        let table = self.get(m, field::INTERNAL_RELOC_OFFSET)?;
        for i in 0..self.get(m, field::INTERNAL_RELOC_NUM)? {
            let tag = mem_u32(m, table + i * 12)?;
            let kind = mem_u32(m, table + i * 12 + 4)? as u8;
            let target = self.segment_tag_address(m, tag)?;
            if target == 0 {
                return Err(format_error(0x15));
            }
            Self::clear_relocation(m, target, kind)?;
        }
        Ok(())
    }
}

/// Sparse byte memory used by the unit tests and by service-level glue.
#[derive(Default, Clone)]
pub struct SparseMemory {
    pub bytes: HashMap<u32, u8>,
}

impl SparseMemory {
    pub fn write_bytes(&mut self, address: u32, data: &[u8]) {
        for (i, b) in data.iter().enumerate() {
            self.bytes.insert(address + i as u32, *b);
        }
    }
}

impl CroMemory for SparseMemory {
    fn read_u8(&self, address: u32) -> Option<u8> {
        Some(self.bytes.get(&address).copied().unwrap_or(0))
    }
    fn read_u32(&self, address: u32) -> Option<u32> {
        Some(u32::from_le_bytes([
            self.read_u8(address)?,
            self.read_u8(address + 1)?,
            self.read_u8(address + 2)?,
            self.read_u8(address + 3)?,
        ]))
    }
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()> {
        self.bytes.insert(address, value);
        Some(())
    }
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()> {
        self.write_bytes(address, &value.to_le_bytes());
        Some(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a minimal synthetic CRO image with file-relative offsets.
    struct Builder {
        data: Vec<u8>,
        words: [u32; 48],
    }

    fn put(buf: &mut Vec<u8>, at: usize, v: u32) {
        if buf.len() < at + 4 {
            buf.resize(at + 4, 0);
        }
        buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    impl Builder {
        fn new() -> Self {
            Self {
                data: vec![0; 0x138],
                words: [0; 48],
            }
        }
        fn w(&mut self, f: u32, v: u32) {
            self.words[f as usize] = v;
        }
        fn append(&mut self, bytes: &[u8]) -> u32 {
            let at = self.data.len() as u32;
            self.data.extend_from_slice(bytes);
            while self.data.len() % 4 != 0 {
                self.data.push(0);
            }
            at
        }
        fn finish(mut self) -> Vec<u8> {
            let mut previous = self.words[OFFSET_ORDER[0] as usize];
            for &f in &OFFSET_ORDER[1..16] {
                if self.words[f as usize] == 0 {
                    self.words[f as usize] = previous;
                }
                previous = self.words[f as usize];
            }
            if self.words[field::DATA_OFFSET as usize] == 0 {
                self.words[field::DATA_OFFSET as usize] = self.data.len() as u32;
            }
            let size = self.data.len() as u32;
            self.w(field::FILE_SIZE, size);
            self.w(field::MAGIC, MAGIC_CRO0);
            for f in 0..46u32 {
                let v = self.words[f as usize];
                put(&mut self.data, 0x80 + f as usize * 4, v);
            }
            self.data
        }
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// Module "lib" exporting `Func` (code offset 4) with one internal absolute reloc.
    pub(crate) fn build_lib() -> Vec<u8> {
        let mut b = Builder::new();
        let code = b.append(&[0u8; 16]);
        let name = b.append(b"lib\0");
        let seg = b.append(&words(&[code, 16, 0]));
        // export_named placeholder, tree, (empty indexed), strings: the layout order matters.
        let exp_named = b.append(&words(&[0, 4 << 4]));
        // node0 {test_bit 0, left = leaf 1, right 0}, node1 {leaf, export index 0}
        let tree = b.append(&words(&[0x8001u32 << 16, 0, 0, 0]));
        let exp_strings = b.append(b"Func\0");
        let at = exp_named as usize;
        b.data[at..at + 4].copy_from_slice(&exp_strings.to_le_bytes());
        let internal = b.append(&words(&[0, 2, 0x10]));
        b.w(field::CODE_OFFSET, code);
        b.w(field::CODE_OFFSET + 1, 16);
        b.w(field::MODULE_NAME_OFFSET, name);
        b.w(field::MODULE_NAME_SIZE, 4);
        b.w(field::SEGMENT_TABLE_OFFSET, seg);
        b.w(field::SEGMENT_NUM, 1);
        b.w(field::EXPORT_NAMED_OFFSET, exp_named);
        b.w(field::EXPORT_NAMED_NUM, 1);
        b.w(field::EXPORT_TREE_OFFSET, tree);
        b.w(field::EXPORT_TREE_NUM, 2);
        b.w(field::EXPORT_STRINGS_OFFSET, exp_strings);
        b.w(field::EXPORT_STRINGS_SIZE, 5);
        b.w(field::INTERNAL_RELOC_OFFSET, internal);
        b.w(field::INTERNAL_RELOC_NUM, 1);
        b.finish()
    }

    /// A minimal static module image (no tables), one page long.
    pub(crate) fn build_crs() -> Vec<u8> {
        let mut b = Builder::new();
        b.w(field::CODE_OFFSET, 0x138);
        let mut image = b.finish();
        image.resize(0x1000, 0);
        image
    }

    #[test]
    fn rebase_applies_internal_relocation_and_resolves_segment_tags() {
        let image = build_lib();
        let base = 0x0700_0000;
        let mut mem = SparseMemory::default();
        mem.write_bytes(base, &image);
        let cro = Cro::new(base);
        cro.rebase(&mut mem, image.len() as u32, (0, 0), (0, 0), false)
            .unwrap();
        assert_eq!(cro.module_name(&mem).unwrap(), "lib");
        let code = cro.get(&mem, field::CODE_OFFSET).unwrap();
        assert_eq!(code, base + 0x138);
        // Internal absolute relocation: code[0] = segment0 base + addend 0x10.
        assert_eq!(mem.read_u32(code).unwrap(), code + 0x10);
        assert_eq!(cro.find_export_linear(&mem, "Func").unwrap(), code + 4);
        assert_eq!(cro.find_export_linear(&mem, "Nope").unwrap(), 0);
    }

    #[test]
    fn rebase_rejects_bad_magic_registered_and_misordered_modules() {
        let image = build_lib();
        for (offset, value) in [(0x80usize, 0u32), (0x80 + 8, 0x1234), (0x80 + 4 * 14, 0)] {
            let mut bad = image.clone();
            put(&mut bad, offset, value);
            let mut mem = SparseMemory::default();
            mem.write_bytes(0x0700_0000, &bad);
            let err = Cro::new(0x0700_0000)
                .rebase(&mut mem, bad.len() as u32, (0, 0), (0, 0), false)
                .unwrap_err();
            assert_eq!(err, format_error(0x11));
        }
    }

    #[test]
    fn register_and_unregister_maintain_the_auto_link_chain() {
        let mut mem = SparseMemory::default();
        let (crs, a, b) = (0x0600_0000u32, 0x0700_0000u32, 0x0710_0000u32);
        for base in [crs, a, b] {
            mem.write_bytes(base, &vec![0u8; 0x138]);
        }
        Cro::new(a).register(&mut mem, crs, true).unwrap();
        Cro::new(b).register(&mut mem, crs, true).unwrap();
        assert_eq!(Cro::new(crs).next(&mem).unwrap(), a);
        assert_eq!(Cro::new(a).next(&mem).unwrap(), b);
        Cro::new(a).unregister(&mut mem, crs).unwrap();
        assert_eq!(Cro::new(crs).next(&mem).unwrap(), b);
        assert_eq!(Cro::new(a).next(&mem).unwrap(), 0);
    }

    #[test]
    fn relocation_batches_apply_and_reset() {
        let image = build_lib();
        let base = 0x0700_0000;
        let mut mem = SparseMemory::default();
        mem.write_bytes(base, &image);
        let cro = Cro::new(base);
        cro.rebase(&mut mem, image.len() as u32, (0, 0), (0, 0), false)
            .unwrap();
        let code = cro.get(&mem, field::CODE_OFFSET).unwrap();
        // One-entry batch targeting code+8: absolute, batch end.
        let batch = base + 0x2000;
        mem.write_bytes(batch, &words(&[8 << 4, 2 | (1 << 8), 0x20]));
        cro.apply_relocation_batch(&mut mem, batch, 0x1000, false)
            .unwrap();
        assert_eq!(mem.read_u32(code + 8).unwrap(), 0x1020);
        assert!(cro.batch_resolved(&mem, batch).unwrap());
        assert_eq!(
            cro.apply_relocation_batch(&mut mem, batch, 0, false),
            Err(format_error(0x10))
        );
        cro.apply_relocation_batch(&mut mem, batch, 0x2000, true)
            .unwrap();
        assert!(!cro.batch_resolved(&mem, batch).unwrap());
    }

    #[test]
    fn branch_relocations_encode_arm_and_thumb_offsets() {
        let image = build_lib();
        let base = 0x0700_0000;
        let mut mem = SparseMemory::default();
        mem.write_bytes(base, &image);
        let cro = Cro::new(base);
        cro.rebase(&mut mem, image.len() as u32, (0, 0), (0, 0), false)
            .unwrap();
        let code = cro.get(&mem, field::CODE_OFFSET).unwrap();
        // ARM BL with condition AL, branching 0x1000 bytes ahead of its own address.
        mem.write_u32(code, 0xEB00_0000).unwrap();
        Cro::apply_relocation(&mut mem, code, RELOC_ARM_BRANCH, 0, code + 0x1000, code).unwrap();
        assert_eq!(mem.read_u32(code).unwrap(), 0xEB00_0400);
        // Backward branch keeps the condition byte and sign-extends.
        Cro::apply_relocation(&mut mem, code, RELOC_ARM_BRANCH, 0, code - 8, code).unwrap();
        assert_eq!(mem.read_u32(code).unwrap(), 0xEBFF_FFFE);
        // Misaligned and out-of-range targets are refused.
        assert_eq!(
            Cro::apply_relocation(&mut mem, code, RELOC_ARM_BRANCH, 0, code + 2, code),
            Err(format_error(0x22))
        );
        assert_eq!(
            Cro::apply_relocation(&mut mem, code, RELOC_ARM_BRANCH, 0, code + (1 << 26), code),
            Err(format_error(0x22))
        );
        // Thumb BL pair, 0x2002 bytes ahead: halfword offset 0x1001.
        Cro::apply_relocation(
            &mut mem,
            code + 8,
            RELOC_THUMB_BRANCH,
            0,
            code + 0x200A,
            code + 8,
        )
        .unwrap();
        assert_eq!(mem.read_u32(code + 8).unwrap(), 0xF801_F002);
    }

    #[test]
    fn data_segment_larger_than_buffer_is_rejected() {
        let mut b = Builder::new();
        let seg = b.append(&words(&[0, 0x100, 2]));
        b.w(field::SEGMENT_TABLE_OFFSET, seg);
        b.w(field::SEGMENT_NUM, 1);
        b.w(field::CODE_OFFSET, 0x138);
        let image = b.finish();
        let mut mem = SparseMemory::default();
        mem.write_bytes(0x0700_0000, &image);
        let result = Cro::new(0x0700_0000).rebase(
            &mut mem,
            image.len() as u32,
            (0x0800_0000, 0x10),
            (0, 0),
            false,
        );
        assert_eq!(result, Err(ERROR_BUFFER_TOO_SMALL));
    }
}
