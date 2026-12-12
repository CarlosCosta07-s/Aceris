//! ARMv6 short-descriptor MMU: virtual-to-physical translation for the core.
//!
//! When SCTLR.M is set, every instruction fetch and data access made by the
//! core goes through [`MmuBus`], which walks the two-level page tables
//! (TTBR0/TTBR1 split by TTBCR.N), applies domain and access-permission checks
//! and forwards the physical access to the underlying bus.
//!
//! Supported: ARMv6 XP=1 sections/supersections and coarse-table large/small
//! pages with AP/APX/XN; legacy XP=0 sections and coarse-table large/small
//! pages with AP subpages and SCTLR.S/R rules; and XP=0 extended-small pages
//! in coarse tables. FCSE PID remapping happens before TLB lookup and walking.
//! The XP=1 L2 type 0b11 descriptor is reserved and faults. Fine page tables
//! and tiny pages are obsolete in VMSAv6 and are not implemented.
//!
//! The unified software TLB supports ASID/global matching, eight ARM11
//! lockdown slots, and CP15 c8 invalidation operations. Set-associative
//! replacement remains a bounded software approximation. Resolved TEX/C/B/S
//! and PRRR/NMRR attributes are retained in TLB entries and select the modeled
//! inner D-cache policy on data accesses. Outer-cache behavior and buffered
//! write timing remain incomplete. Translation faults is reported as `Error::InvalidAccess` with the virtual
//! address, and DFSR/DFAR (or IFSR/IFAR) are latched in CP15.

use super::arm::{bit, bits};
use super::cp15::TlbMaintenance;
use super::{ARM_INSTRUCTION_SIZE, Arm11Core, FastRunExit, PC, StepEvent, THUMB_INSTRUCTION_SIZE};
use crate::memory::{Bus, CachePolicy};
use aceris_common::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Write,
    Execute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fault {
    pub address: u32,
    /// FSR status bits including the domain field (without the WnR bit).
    pub status: u32,
    pub access: Access,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Params {
    pub ttbr0: u32,
    pub ttbr1: u32,
    pub n: u32,
    pub dacr: u32,
    pub asid: u8,
    pub fcse_pid: u32,
    pub xp: bool,
    pub sctlr_s: bool,
    pub sctlr_r: bool,
    pub tre: bool,
    pub data_cache_enabled: bool,
    pub smp_enabled: bool,
    pub scu_enabled: bool,
    pub primary_remap: u32,
    pub normal_remap: u32,
    pub tlb_preserve: bool,
    pub tlb_victim: usize,
    pub privileged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Walk {
    Mapped(u32),
    Fault(Fault),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaTranslation {
    Mapped {
        physical_address: u32,
        attributes: MemoryAttributes,
    },
    Fault(Fault),
}

/// ARM11 memory type reported by the VA-to-PA Physical Address Register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum MemoryType {
    StronglyOrdered = 0,
    Device = 1,
    Normal = 2,
    Reserved = 3,
}

/// Resolved attributes retained by a TLB entry and exposed through PAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MemoryAttributes {
    pub memory_type: MemoryType,
    pub shareable: bool,
    pub inner: u8,
    pub outer: u8,
}

impl MemoryAttributes {
    /// Resolves the inner ARM11 MPCore L1 D-cache behavior from the effective
    /// memory attributes and the current cluster mode. Shared Normal WBWA is
    /// cacheable only when ACTLR.SMP and the SCU enable bit are both set.
    ///
    /// The MP11 cache is write-back/write-allocate only: inner write-through
    /// is treated as non-cacheable and inner write-back without allocate is
    /// treated as write-allocate. This gate does not implement tag RAM or
    /// cache-to-cache snooping; it only selects the architecturally permitted
    /// L1 cache policy for the current platform state.
    fn data_cache_policy(self, enabled: bool, smp_enabled: bool, scu_enabled: bool) -> CachePolicy {
        if self.memory_type != MemoryType::Normal {
            return CachePolicy::NonCacheable;
        }
        // The MP11 L1 D-cache supports write-back/write-allocate only.
        // Inner write-through (10) is treated as non-cacheable; write-back
        // no-write-allocate (11) is treated as write-allocate by this core.
        if !enabled || matches!(self.inner, 0 | 2) {
            return CachePolicy::NormalNonCacheable;
        }
        if self.shareable && (!smp_enabled || !scu_enabled) {
            return CachePolicy::NormalNonCacheable;
        }
        match self.inner {
            1 | 3 => CachePolicy::WriteBack,
            _ => CachePolicy::NormalNonCacheable,
        }
    }

    fn strongly_ordered() -> Self {
        Self {
            memory_type: MemoryType::StronglyOrdered,
            shareable: true,
            inner: 0,
            outer: 0,
        }
    }

    /// Encodes the successful ARM11 MPCore Physical Address Register.
    fn to_pa_register(self, physical_address: u32) -> u32 {
        (physical_address & 0xFFFF_F000)
            | (u32::from(self.shareable) << 8)
            | ((self.memory_type as u32) << 6)
            | (u32::from(self.inner & 3) << 4)
            | (u32::from(self.outer & 3) << 2)
    }
}

/// Raw TEX/C/B/S fields captured from one page-table descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DescriptorMemoryAttributes {
    tex: u8,
    cacheable: bool,
    bufferable: bool,
    shareable: bool,
}

impl DescriptorMemoryAttributes {
    fn resolve(self, params: &Params) -> MemoryAttributes {
        // With TEX remapping enabled, TEX[0], C and B select one of eight
        // PRRR/NMRR entries; TEX[2:1] are OS-defined page-table bits.
        let index = (u32::from(self.tex & 1) << 2)
            | (u32::from(self.cacheable) << 1)
            | u32::from(self.bufferable);

        if params.tre {
            let primary_type = (params.primary_remap >> (index * 2)) & 3;
            let memory_type = match primary_type {
                0 => MemoryType::StronglyOrdered,
                1 => MemoryType::Device,
                2 => MemoryType::Normal,
                _ => MemoryType::Reserved,
            };
            let shareable = match memory_type {
                MemoryType::StronglyOrdered => true,
                MemoryType::Device => {
                    let bit = if self.shareable { 17 } else { 16 };
                    params.primary_remap & (1 << bit) != 0
                }
                MemoryType::Normal => {
                    let bit = if self.shareable { 19 } else { 18 };
                    params.primary_remap & (1 << bit) != 0
                }
                MemoryType::Reserved => false,
            };
            let (inner, outer) = if memory_type == MemoryType::Normal {
                (
                    ((params.normal_remap >> (index * 2)) & 3) as u8,
                    ((params.normal_remap >> (16 + index * 2)) & 3) as u8,
                )
            } else {
                (0, 0)
            };
            return MemoryAttributes {
                memory_type,
                shareable,
                inner,
                outer,
            };
        }

        let cache_policy = (u8::from(self.cacheable) << 1) | u8::from(self.bufferable);
        let (memory_type, shareable, inner, outer) = match (self.tex, cache_policy) {
            (0, 0) => (MemoryType::StronglyOrdered, true, 0, 0),
            (0, 1) => (MemoryType::Device, true, 0, 0),
            (0, 2) => (MemoryType::Normal, self.shareable, 2, 2),
            (0, 3) => (MemoryType::Normal, self.shareable, 3, 3),
            (1, 0) => (MemoryType::Normal, self.shareable, 0, 0),
            (1, 3) => (MemoryType::Normal, self.shareable, 1, 1),
            (2, 0) => (MemoryType::Device, false, 0, 0),
            (4..=7, policy) => (MemoryType::Normal, self.shareable, policy, self.tex & 3),
            _ => (MemoryType::Reserved, false, 0, 0),
        };
        MemoryAttributes {
            memory_type,
            shareable,
            inner,
            outer,
        }
    }
}

#[derive(Clone, Copy)]
enum FaultKind {
    Translation,
    Domain,
    Permission,
}

fn fault(kind: FaultKind, section: bool, domain: u32, address: u32, access: Access) -> Walk {
    let code = match (kind, section) {
        (FaultKind::Translation, true) => 0x5,
        (FaultKind::Translation, false) => 0x7,
        (FaultKind::Domain, true) => 0x9,
        (FaultKind::Domain, false) => 0xB,
        (FaultKind::Permission, true) => 0xD,
        (FaultKind::Permission, false) => 0xF,
    };
    Walk::Fault(Fault {
        address,
        status: code | (domain << 4),
        access,
    })
}

/// Whether (APX, AP) grants the requested access to the requesting privilege level.
fn permission_allows(apx: u32, ap: u32, privileged: bool, write: bool) -> bool {
    // (privileged access, user access) as 0 = none, 1 = read-only, 2 = read/write
    let (privileged_level, user_level) = match (apx, ap) {
        (0, 1) => (2, 0),
        (0, 2) => (2, 1),
        (0, 3) => (2, 2),
        (1, 1) => (1, 0),
        (1, 2) | (1, 3) => (1, 1),
        _ => (0, 0),
    };
    let level = if privileged {
        privileged_level
    } else {
        user_level
    };
    if write { level == 2 } else { level >= 1 }
}

/// Legacy AP[1:0] permission rules used when SCTLR.XP is clear.
fn legacy_permission_allows(
    ap: u8,
    sctlr_s: bool,
    sctlr_r: bool,
    privileged: bool,
    write: bool,
) -> bool {
    let (privileged_level, user_level) = match ap {
        0 => match (sctlr_s, sctlr_r) {
            (false, false) => (0, 0),
            (false, true) => (1, 1),
            (true, false) => (1, 0),
            // S=1,R=1 is reserved; deny access rather than invent behavior.
            (true, true) => (0, 0),
        },
        1 => (2, 0),
        2 => (2, 1),
        3 => (2, 2),
        _ => (0, 0),
    };
    let level = if privileged {
        privileged_level
    } else {
        user_level
    };
    if write { level == 2 } else { level >= 1 }
}

/// One cached short-descriptor translation. Entries retain their original
/// mapping size so MVA invalidation removes a complete section/large page,
/// rather than only an arbitrary 4 KiB subpage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TlbEntry {
    virtual_base: u32,
    physical_base: u32,
    address_mask: u32,
    asid: u8,
    global: bool,
    domain: u8,
    ap: [u8; 4],
    subpage_shift: u8,
    legacy: bool,
    sctlr_s: bool,
    sctlr_r: bool,
    apx: bool,
    xn: bool,
    section: bool,
    memory_attributes: MemoryAttributes,
}

impl TlbEntry {
    fn matches_address(&self, address: u32) -> bool {
        address & self.address_mask == self.virtual_base
    }

    fn matches_context(&self, params: &Params, address: u32) -> bool {
        self.matches_address(address) && (self.global || self.asid == params.asid)
    }

    fn resolve_with_privilege(
        &self,
        params: &Params,
        address: u32,
        access: Access,
        privileged: bool,
    ) -> Walk {
        let physical = self.physical_base | (address & !self.address_mask);
        let subpage = if self.subpage_shift == 0 {
            0
        } else {
            ((address >> self.subpage_shift) & 3) as usize
        };
        let allowed = if self.legacy {
            legacy_permission_allows(
                self.ap[subpage],
                self.sctlr_s,
                self.sctlr_r,
                privileged,
                access == Access::Write,
            )
        } else {
            permission_allows(
                u32::from(self.apx),
                u32::from(self.ap[subpage]),
                privileged,
                access == Access::Write,
            )
        };
        match (params.dacr >> (2 * u32::from(self.domain))) & 3 {
            0b11 => Walk::Mapped(physical),
            0b01 => {
                let allowed = allowed && !(access == Access::Execute && self.xn);
                if allowed {
                    Walk::Mapped(physical)
                } else {
                    fault(
                        FaultKind::Permission,
                        self.section,
                        u32::from(self.domain),
                        address,
                        access,
                    )
                }
            }
            _ => fault(
                FaultKind::Domain,
                self.section,
                u32::from(self.domain),
                address,
                access,
            ),
        }
    }
}

const TLB_CAPACITY: usize = 64;
const TLB_WAYS: usize = 2;
const TLB_SET_COUNT: usize = TLB_CAPACITY / TLB_WAYS;
const TLB_PAGE_SHIFTS: [u32; 4] = [12, 16, 20, 24];

/// Bounded unified software TLB. The ARM11 MPCore TRM specifies a 64-entry,
/// two-way main TLB plus eight fully-associative lockable entries.
///
/// The TRM does not publish the set-index hash or a victim algorithm. Aceris
/// deterministically indexes each mapping by its region number (MVA / region
/// size) modulo 32 and uses round-robin replacement within that set. This
/// models the documented capacity/associativity without claiming undocumented
/// hardware timing or victim-selection behavior.
#[derive(Clone, Debug, Default)]
pub(super) struct TranslationLookasideBuffer {
    sets: [[Option<TlbEntry>; TLB_WAYS]; TLB_SET_COUNT],
    lockdown_entries: [Option<TlbEntry>; 8],
    next_victim: [usize; TLB_SET_COUNT],
    /// Changes whenever a mapping is inserted or the TLB is maintained.
    /// MmuBus uses it to invalidate its one-entry hot lookup safely.
    generation: u64,
}

impl TranslationLookasideBuffer {
    fn write_entry(
        entry: Option<TlbEntry>,
        writer: &mut super::state::StateWriter,
    ) -> std::result::Result<(), super::state::CpuStateError> {
        let Some(entry) = entry else {
            writer.write_bool(false)?;
            return Ok(());
        };
        writer.write_bool(true)?;
        writer.write_u32(entry.virtual_base)?;
        writer.write_u32(entry.physical_base)?;
        writer.write_u32(entry.address_mask)?;
        writer.write_u8(entry.asid)?;
        writer.write_bool(entry.global)?;
        writer.write_u8(entry.domain)?;
        for value in entry.ap {
            writer.write_u8(value)?;
        }
        writer.write_u8(entry.subpage_shift)?;
        writer.write_bool(entry.legacy)?;
        writer.write_bool(entry.sctlr_s)?;
        writer.write_bool(entry.sctlr_r)?;
        writer.write_bool(entry.apx)?;
        writer.write_bool(entry.xn)?;
        writer.write_bool(entry.section)?;
        writer.write_u8(entry.memory_attributes.memory_type as u8)?;
        writer.write_bool(entry.memory_attributes.shareable)?;
        writer.write_u8(entry.memory_attributes.inner)?;
        writer.write_u8(entry.memory_attributes.outer)?;
        Ok(())
    }

    fn read_entry(
        reader: &mut super::state::StateReader<'_>,
    ) -> std::result::Result<Option<TlbEntry>, super::state::CpuStateError> {
        use super::state::CpuStateError;

        if !reader.read_bool()? {
            return Ok(None);
        }
        let virtual_base = reader.read_u32()?;
        let physical_base = reader.read_u32()?;
        let address_mask = reader.read_u32()?;
        let asid = reader.read_u8()?;
        let global = reader.read_bool()?;
        let domain = reader.read_u8()?;
        let mut ap = [0u8; 4];
        for value in &mut ap {
            *value = reader.read_u8()?;
        }
        let subpage_shift = reader.read_u8()?;
        let legacy = reader.read_bool()?;
        let sctlr_s = reader.read_bool()?;
        let sctlr_r = reader.read_bool()?;
        let apx = reader.read_bool()?;
        let xn = reader.read_bool()?;
        let section = reader.read_bool()?;
        let memory_type = match reader.read_u8()? {
            0 => MemoryType::StronglyOrdered,
            1 => MemoryType::Device,
            2 => MemoryType::Normal,
            3 => MemoryType::Reserved,
            _ => return Err(CpuStateError::InvalidTlbEntry),
        };
        let shareable = reader.read_bool()?;
        let inner = reader.read_u8()?;
        let outer = reader.read_u8()?;
        let valid_mask = [12u32, 16, 20, 24]
            .into_iter()
            .any(|shift| u32::MAX << shift == address_mask);
        if !valid_mask
            || virtual_base & address_mask != virtual_base
            || physical_base & address_mask != physical_base
            || domain > 15
            || ap.iter().any(|value| *value > 3)
            || !matches!(subpage_shift, 0 | 10 | 14)
            || inner > 3
            || outer > 3
        {
            return Err(CpuStateError::InvalidTlbEntry);
        }

        Ok(Some(TlbEntry {
            virtual_base,
            physical_base,
            address_mask,
            asid,
            global,
            domain,
            ap,
            subpage_shift,
            legacy,
            sctlr_s,
            sctlr_r,
            apx,
            xn,
            section,
            memory_attributes: MemoryAttributes {
                memory_type,
                shareable,
                inner,
                outer,
            },
        }))
    }

    pub(super) fn write_save_state(
        &self,
        writer: &mut super::state::StateWriter,
    ) -> std::result::Result<(), super::state::CpuStateError> {
        for set in &self.sets {
            for entry in set {
                Self::write_entry(*entry, writer)?;
            }
        }
        for entry in &self.lockdown_entries {
            Self::write_entry(*entry, writer)?;
        }
        for victim in self.next_victim {
            writer.write_u8(victim as u8)?;
        }
        writer.write_u64(self.generation)?;
        Ok(())
    }

    pub(super) fn read_save_state(
        reader: &mut super::state::StateReader<'_>,
    ) -> std::result::Result<Self, super::state::CpuStateError> {
        use super::state::CpuStateError;

        let mut sets = [[None; TLB_WAYS]; TLB_SET_COUNT];
        for set in &mut sets {
            for entry in set {
                *entry = Self::read_entry(reader)?;
            }
        }
        let mut lockdown_entries = [None; 8];
        for entry in &mut lockdown_entries {
            *entry = Self::read_entry(reader)?;
        }
        let mut next_victim = [0usize; TLB_SET_COUNT];
        for victim in &mut next_victim {
            let value = reader.read_u8()?;
            if usize::from(value) >= TLB_WAYS {
                return Err(CpuStateError::InvalidTlbVictim(value));
            }
            *victim = usize::from(value);
        }
        let generation = reader.read_u64()?;
        Ok(Self {
            sets,
            lockdown_entries,
            next_victim,
            generation,
        })
    }

    fn set_index_for_entry(entry: &TlbEntry) -> usize {
        let page_shift = entry.address_mask.trailing_zeros();
        ((entry.virtual_base >> page_shift) as usize) & (TLB_SET_COUNT - 1)
    }

    fn set_indices_for_address(address: u32) -> [usize; TLB_PAGE_SHIFTS.len()] {
        TLB_PAGE_SHIFTS.map(|shift| ((address >> shift) as usize) & (TLB_SET_COUNT - 1))
    }

    fn lookup(&self, params: &Params, address: u32) -> Option<TlbEntry> {
        if let Some(entry) = self
            .lockdown_entries
            .iter()
            .rev()
            .filter_map(|slot| *slot)
            .find(|entry| entry.matches_context(params, address))
        {
            return Some(entry);
        }

        for set_index in Self::set_indices_for_address(address) {
            if let Some(entry) = self.sets[set_index]
                .iter()
                .rev()
                .filter_map(|slot| *slot)
                .find(|entry| entry.matches_context(params, address))
            {
                return Some(entry);
            }
        }
        None
    }

    fn insert(&mut self, entry: TlbEntry, preserve: bool, victim: usize) {
        self.generation = self.generation.wrapping_add(1);
        let same_mapping = |existing: &TlbEntry| {
            existing.virtual_base == entry.virtual_base
                && existing.address_mask == entry.address_mask
                && (entry.global || existing.global || existing.asid == entry.asid)
        };

        // A page-table walk must not leave a stale duplicate in another set
        // when the same mapping is reloaded under the current ASID/global rules.
        for set in &mut self.sets {
            for slot in set {
                if slot.is_some_and(|existing| same_mapping(&existing)) {
                    *slot = None;
                }
            }
        }

        if preserve {
            self.lockdown_entries[victim % self.lockdown_entries.len()] = Some(entry);
            return;
        }

        let set_index = Self::set_index_for_entry(&entry);
        let start_way = self.next_victim[set_index] % TLB_WAYS;
        let way = (0..TLB_WAYS)
            .map(|offset| (start_way + offset) % TLB_WAYS)
            .find(|&way| self.sets[set_index][way].is_none())
            .unwrap_or(start_way);
        self.sets[set_index][way] = Some(entry);
        self.next_victim[set_index] = (way + 1) % TLB_WAYS;
    }

    pub(super) fn maintain(&mut self, operation: TlbMaintenance) {
        self.generation = self.generation.wrapping_add(1);
        for set in &mut self.sets {
            for entry in set {
                let Some(cached) = entry else {
                    continue;
                };
                let invalidate = match operation {
                    TlbMaintenance::All => true,
                    TlbMaintenance::MvaAsid { mva, asid } => {
                        cached.matches_address(mva) && (cached.global || cached.asid == asid)
                    }
                    TlbMaintenance::Asid { asid } => !cached.global && cached.asid == asid,
                    TlbMaintenance::MvaAllAsids { mva } => cached.matches_address(mva),
                };
                if invalidate {
                    *entry = None;
                }
            }
        }

        for entry in &mut self.lockdown_entries {
            let Some(cached) = entry else {
                continue;
            };
            let invalidate = match operation {
                TlbMaintenance::All => false,
                TlbMaintenance::MvaAsid { mva, asid } => {
                    cached.matches_address(mva) && (cached.global || cached.asid == asid)
                }
                TlbMaintenance::Asid { asid } => !cached.global && cached.asid == asid,
                TlbMaintenance::MvaAllAsids { mva } => cached.matches_address(mva),
            };
            if invalidate {
                *entry = None;
            }
        }
    }

    #[cfg(test)]
    fn normal_entries(&self) -> impl Iterator<Item = &TlbEntry> {
        self.sets.iter().flat_map(|set| set.iter().flatten())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.normal_entries().count() + self.lockdown_entries.iter().flatten().count()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageWalk {
    Mapped(TlbEntry),
    Fault(Fault),
}

/// Walks the ARMv6 short-descriptor tables and returns attributes retained by
/// the TLB. Translation faults are not cached.
fn walk_page_tables<B: Bus + ?Sized>(
    bus: &mut B,
    params: &Params,
    va: u32,
    access: Access,
) -> Result<PageWalk> {
    let n = params.n;
    let l1_index = (va >> 20) << 2;
    let l1_address = if n == 0 || va >> (32 - n) == 0 {
        (params.ttbr0 & !((1u32 << (14 - n)) - 1)) | l1_index
    } else {
        (params.ttbr1 & !0x3FFF) | l1_index
    };
    let l1 = bus.read32(l1_address)?;

    let (
        domain,
        ap,
        subpage_shift,
        apx,
        xn,
        physical,
        global,
        address_mask,
        section,
        legacy,
        descriptor_attributes,
    ) = match l1 & 3 {
        0b10 if params.xp => {
            let supersection = bit(l1, 18);
            let address_mask = if supersection {
                0xFF00_0000
            } else {
                0xFFF0_0000
            };
            let physical = if supersection {
                (l1 & 0xFF00_0000) | (va & 0x00FF_FFFF)
            } else {
                (l1 & 0xFFF0_0000) | (va & 0x000F_FFFF)
            };
            (
                if supersection { 0 } else { bits(l1, 8, 5) },
                [bits(l1, 11, 10) as u8; 4],
                0,
                bits(l1, 15, 15) != 0,
                bit(l1, 4),
                physical,
                !bit(l1, 17),
                address_mask,
                true,
                false,
                DescriptorMemoryAttributes {
                    tex: bits(l1, 14, 12) as u8,
                    cacheable: bit(l1, 3),
                    bufferable: bit(l1, 2),
                    shareable: bit(l1, 16),
                },
            )
        }
        0b10 => {
            // Legacy section descriptors have one AP field for the full 1 MiB.
            let ap = bits(l1, 11, 10) as u8;
            let address_mask = 0xFFF0_0000;
            (
                bits(l1, 8, 5),
                [ap; 4],
                0,
                false,
                false,
                (l1 & address_mask) | (va & !address_mask),
                true,
                address_mask,
                true,
                true,
                DescriptorMemoryAttributes {
                    tex: bits(l1, 14, 12) as u8,
                    cacheable: bit(l1, 3),
                    bufferable: bit(l1, 2),
                    shareable: false,
                },
            )
        }
        0b01 => {
            let domain = bits(l1, 8, 5);
            let l2_address = (l1 & 0xFFFF_FC00) | (((va >> 12) & 0xFF) << 2);
            let l2 = bus.read32(l2_address)?;
            let descriptor_type = l2 & 3;

            // In the ARMv6 XP=1 format, L2 type 0b11 is reserved.
            // It is an extended-small-page descriptor only in the
            // backwards-compatible XP=0 format handled below.
            if descriptor_type == 0 || (params.xp && descriptor_type == 0b11) {
                let page_fault = match fault(FaultKind::Translation, false, domain, va, access) {
                    Walk::Fault(value) => value,
                    Walk::Mapped(_) => unreachable!(),
                };
                return Ok(PageWalk::Fault(page_fault));
            }

            if params.xp {
                if descriptor_type == 0b01 {
                    (
                        domain,
                        [bits(l2, 5, 4) as u8; 4],
                        0,
                        bits(l2, 9, 9) != 0,
                        bit(l2, 15),
                        (l2 & 0xFFFF_0000) | (va & 0xFFFF),
                        !bit(l2, 11),
                        0xFFFF_0000,
                        false,
                        false,
                        DescriptorMemoryAttributes {
                            tex: bits(l2, 14, 12) as u8,
                            cacheable: bit(l2, 3),
                            bufferable: bit(l2, 2),
                            shareable: bit(l2, 10),
                        },
                    )
                } else {
                    (
                        domain,
                        [bits(l2, 5, 4) as u8; 4],
                        0,
                        bits(l2, 9, 9) != 0,
                        descriptor_type == 0b11,
                        (l2 & 0xFFFF_F000) | (va & 0xFFF),
                        !bit(l2, 11),
                        0xFFFF_F000,
                        false,
                        false,
                        DescriptorMemoryAttributes {
                            tex: bits(l2, 8, 6) as u8,
                            cacheable: bit(l2, 3),
                            bufferable: bit(l2, 2),
                            shareable: bit(l2, 10),
                        },
                    )
                }
            } else if descriptor_type == 0b11 {
                // Backwards-compatible extended-small-page descriptor.
                // In a coarse table this maps one 4 KiB page and uses a
                // single AP field; the 1 KiB extended subpage form requires
                // a fine table, which is not implemented by this MMU yet.
                let ap = bits(l2, 5, 4) as u8;
                (
                    domain,
                    [ap; 4],
                    0,
                    false,
                    false,
                    (l2 & 0xFFFF_F000) | (va & 0xFFF),
                    true,
                    0xFFFF_F000,
                    false,
                    true,
                    DescriptorMemoryAttributes {
                        tex: bits(l2, 8, 6) as u8,
                        cacheable: bit(l2, 3),
                        bufferable: bit(l2, 2),
                        shareable: false,
                    },
                )
            } else {
                // Legacy large/small pages each have four independent AP fields.
                let ap = [
                    bits(l2, 5, 4) as u8,
                    bits(l2, 7, 6) as u8,
                    bits(l2, 9, 8) as u8,
                    bits(l2, 11, 10) as u8,
                ];
                if descriptor_type == 0b01 {
                    (
                        domain,
                        ap,
                        14,
                        false,
                        false,
                        (l2 & 0xFFFF_0000) | (va & 0xFFFF),
                        true,
                        0xFFFF_0000,
                        false,
                        true,
                        DescriptorMemoryAttributes {
                            tex: bits(l2, 14, 12) as u8,
                            cacheable: bit(l2, 3),
                            bufferable: bit(l2, 2),
                            shareable: false,
                        },
                    )
                } else {
                    (
                        domain,
                        ap,
                        10,
                        false,
                        false,
                        (l2 & 0xFFFF_F000) | (va & 0xFFF),
                        true,
                        0xFFFF_F000,
                        false,
                        true,
                        DescriptorMemoryAttributes {
                            tex: 0,
                            cacheable: bit(l2, 3),
                            bufferable: bit(l2, 2),
                            shareable: false,
                        },
                    )
                }
            }
        }
        _ => {
            let page_fault = match fault(FaultKind::Translation, true, 0, va, access) {
                Walk::Fault(value) => value,
                Walk::Mapped(_) => unreachable!(),
            };
            return Ok(PageWalk::Fault(page_fault));
        }
    };

    Ok(PageWalk::Mapped(TlbEntry {
        virtual_base: va & address_mask,
        physical_base: physical & address_mask,
        address_mask,
        asid: params.asid,
        global,
        domain: domain as u8,
        ap,
        subpage_shift,
        legacy,
        sctlr_s: params.sctlr_s,
        sctlr_r: params.sctlr_r,
        apx,
        xn,
        section,
        memory_attributes: descriptor_attributes.resolve(params),
    }))
}

/// Performs one page-table walk without retaining the result in the TLB.
#[cfg(test)]
fn translate<B: Bus + ?Sized>(
    bus: &mut B,
    params: &Params,
    va: u32,
    access: Access,
) -> Result<Walk> {
    match walk_page_tables(bus, params, va, access)? {
        PageWalk::Mapped(entry) => {
            Ok(entry.resolve_with_privilege(params, va, access, params.privileged))
        }
        PageWalk::Fault(fault) => Ok(Walk::Fault(fault)),
    }
}

/// A bus adapter that translates every access before forwarding it.
pub(super) struct MmuBus<'a, B: Bus + ?Sized> {
    inner: &'a mut B,
    tlb: &'a mut TranslationLookasideBuffer,
    params: Params,
    fetching: bool,
    fault: Option<Fault>,
    last_entry: Option<TlbEntry>,
    tlb_generation: u64,
}

impl<'a, B: Bus + ?Sized> MmuBus<'a, B> {
    pub(super) fn new(
        inner: &'a mut B,
        params: Params,
        tlb: &'a mut TranslationLookasideBuffer,
    ) -> Self {
        let tlb_generation = tlb.generation;
        Self {
            inner,
            tlb,
            params,
            fetching: false,
            fault: None,
            last_entry: None,
            tlb_generation,
        }
    }

    /// Returns the most recently used translation when it is still present in
    /// the architectural TLB. The generation check prevents using an entry
    /// after a TLB insertion, replacement, or maintenance operation.
    #[inline]
    fn lookup_entry(&mut self, address: u32) -> Option<TlbEntry> {
        if self.tlb_generation != self.tlb.generation {
            self.last_entry = None;
            self.tlb_generation = self.tlb.generation;
        }

        if let Some(entry) = self
            .last_entry
            .filter(|entry| entry.matches_context(&self.params, address))
        {
            return Some(entry);
        }

        let entry = self.tlb.lookup(&self.params, address)?;
        self.last_entry = Some(entry);
        Some(entry)
    }

    #[inline]
    fn insert_entry(&mut self, entry: TlbEntry) {
        self.tlb
            .insert(entry, self.params.tlb_preserve, self.params.tlb_victim);
        self.last_entry = Some(entry);
        self.tlb_generation = self.tlb.generation;
    }

    fn map(&mut self, va: u32, access: Access) -> Result<u32> {
        self.map_with_privilege(va, access, self.params.privileged)
            .map(|(physical, _)| physical)
    }

    fn map_with_privilege(
        &mut self,
        va: u32,
        access: Access,
        privileged: bool,
    ) -> Result<(u32, MemoryAttributes)> {
        let access = if self.fetching && access == Access::Read {
            Access::Execute
        } else {
            access
        };

        // FCSE remaps the low 32 MiB into a process-specific 32 MiB
        // window before the address reaches the MMU and the unified TLB.
        let mva = if va < 0x0200_0000 {
            self.params.fcse_pid | va
        } else {
            va
        };

        let (page_walk, cached) = if let Some(entry) = self.lookup_entry(mva) {
            (PageWalk::Mapped(entry), true)
        } else {
            (
                walk_page_tables(self.inner, &self.params, mva, access)?,
                false,
            )
        };

        match page_walk {
            PageWalk::Mapped(entry) => {
                let result = entry.resolve_with_privilege(&self.params, mva, access, privileged);
                if !cached {
                    self.insert_entry(entry);
                }
                match result {
                    Walk::Mapped(physical) => Ok((physical, entry.memory_attributes)),
                    Walk::Fault(fault) => {
                        self.fault.get_or_insert(fault);
                        Err(Error::InvalidAccess { addr: va })
                    }
                }
            }
            PageWalk::Fault(fault) => {
                self.fault.get_or_insert(fault);
                Err(Error::InvalidAccess { addr: va })
            }
        }
    }

    /// Translates a true virtual address for a CP15 c7,c8 VA-to-PA request.
    ///
    /// Unlike a normal access, a permission fault is returned to the caller so
    /// it can be encoded in PAR; it does not become the instruction's Data Abort.
    pub(super) fn translate_for_pa_register(
        &mut self,
        va: u32,
        access: Access,
        privileged: bool,
    ) -> Result<PaTranslation> {
        // The architectural register accepts a true VA. FCSE is applied here,
        // immediately before the lookup/walk, just as it is for ordinary MMU
        // accesses.
        let mva = if va < 0x0200_0000 {
            self.params.fcse_pid | va
        } else {
            va
        };

        let page_walk = if let Some(entry) = self.lookup_entry(mva) {
            PageWalk::Mapped(entry)
        } else {
            walk_page_tables(self.inner, &self.params, mva, access)?
        };

        match page_walk {
            PageWalk::Mapped(entry) => {
                let result = entry.resolve_with_privilege(&self.params, mva, access, privileged);
                self.insert_entry(entry);
                match result {
                    Walk::Mapped(physical_address) => Ok(PaTranslation::Mapped {
                        physical_address,
                        attributes: entry.memory_attributes,
                    }),
                    Walk::Fault(fault) => Ok(PaTranslation::Fault(fault)),
                }
            }
            PageWalk::Fault(fault) => Ok(PaTranslation::Fault(fault)),
        }
    }
}

impl<B: Bus + ?Sized> Bus for MmuBus<'_, B> {
    fn fetch16(&mut self, addr: u32) -> Result<u16> {
        let previous = std::mem::replace(&mut self.fetching, true);
        let result = self.read16(addr);
        self.fetching = previous;
        result
    }

    fn fetch32(&mut self, addr: u32) -> Result<u32> {
        let previous = std::mem::replace(&mut self.fetching, true);
        let result = self.read32(addr);
        self.fetching = previous;
        result
    }

    fn fetch16_speculative(&mut self, addr: u32) -> Option<u16> {
        // A future Thumb instruction may be unmapped or XN even when the
        // current instruction is valid. Do not expose its prefetch fault early.
        let previous_fault = self.fault;
        let result = self.fetch16(addr).ok();
        self.fault = previous_fault;
        result
    }

    fn fetch32_speculative(&mut self, addr: u32) -> Option<u32> {
        // A future instruction may be unmapped or XN even when the current
        // instruction is valid. Compilation must not leave its prefetch fault
        // latched before execution reaches that address.
        let previous_fault = self.fault;
        let result = self.fetch32(addr).ok();
        self.fault = previous_fault;
        result
    }

    fn immutable_instruction_location(
        &mut self,
        address: u32,
        size: u32,
    ) -> Option<crate::memory::ImmutableCodeLocation> {
        // This is a speculative block-cache probe. It may inspect upcoming
        // mappings, but must not leave a future translation fault latched for
        // the guest instruction stream to observe prematurely.
        let previous_fault = self.fault;
        let result = (|| {
            let last_offset = size.checked_sub(1)?;
            let last_address = address.checked_add(last_offset)?;
            let (physical_start, _) = self
                .map_with_privilege(address, Access::Execute, self.params.privileged)
                .ok()?;

            // Validate every 4 KiB page start covered by the short block and
            // the last byte, so a remapped page cannot appear contiguous.
            let mut next_page = (address & !0xFFF).checked_add(0x1000);
            while let Some(page_address) = next_page {
                if page_address > last_address {
                    break;
                }
                let expected_offset = page_address.checked_sub(address)?;
                let (physical_page, _) = self
                    .map_with_privilege(page_address, Access::Execute, self.params.privileged)
                    .ok()?;
                if physical_page != physical_start.checked_add(expected_offset)? {
                    return None;
                }
                next_page = page_address.checked_add(0x1000);
            }

            let (physical_end, _) = self
                .map_with_privilege(last_address, Access::Execute, self.params.privileged)
                .ok()?;
            if physical_end != physical_start.checked_add(last_offset)? {
                return None;
            }
            self.inner
                .immutable_instruction_location(physical_start, size)
        })();
        if result.is_none() {
            self.fault = previous_fault;
        }
        result
    }

    fn is_normal_memory(&mut self, addr: u32, write: bool, privileged: bool) -> Result<bool> {
        let access = if write { Access::Write } else { Access::Read };
        let (_, attributes) = self.map_with_privilege(addr, access, privileged)?;
        Ok(attributes.memory_type == MemoryType::Normal)
    }

    fn translate_va_to_pa_for_par(
        &mut self,
        virtual_address: u32,
        write: bool,
        privileged: bool,
    ) -> Option<Result<u32>> {
        let access = if write { Access::Write } else { Access::Read };
        Some(
            self.translate_for_pa_register(virtual_address, access, privileged)
                .map(|translation| match translation {
                    PaTranslation::Mapped {
                        physical_address,
                        attributes,
                    } => attributes.to_pa_register(physical_address),
                    PaTranslation::Fault(fault) => ((fault.status & 0xF) << 1) | 1,
                }),
        )
    }

    fn read8(&mut self, addr: u32) -> Result<u8> {
        let (physical, attributes) =
            self.map_with_privilege(addr, Access::Read, self.params.privileged)?;
        self.inner.read8_with_cache_policy(
            physical,
            attributes.data_cache_policy(
                self.params.data_cache_enabled,
                self.params.smp_enabled,
                self.params.scu_enabled,
            ),
        )
    }

    fn write8(&mut self, addr: u32, value: u8) -> Result<()> {
        let (physical, attributes) =
            self.map_with_privilege(addr, Access::Write, self.params.privileged)?;
        self.inner.write8_with_cache_policy(
            physical,
            value,
            attributes.data_cache_policy(
                self.params.data_cache_enabled,
                self.params.smp_enabled,
                self.params.scu_enabled,
            ),
        )
    }

    fn read8_unprivileged(&mut self, addr: u32) -> Result<u8> {
        let (physical, attributes) = self.map_with_privilege(addr, Access::Read, false)?;
        self.inner.read8_with_cache_policy(
            physical,
            attributes.data_cache_policy(
                self.params.data_cache_enabled,
                self.params.smp_enabled,
                self.params.scu_enabled,
            ),
        )
    }

    fn write8_unprivileged(&mut self, addr: u32, value: u8) -> Result<()> {
        let (physical, attributes) = self.map_with_privilege(addr, Access::Write, false)?;
        self.inner.write8_with_cache_policy(
            physical,
            value,
            attributes.data_cache_policy(
                self.params.data_cache_enabled,
                self.params.smp_enabled,
                self.params.scu_enabled,
            ),
        )
    }

    fn read32_unprivileged(&mut self, addr: u32) -> Result<u32> {
        if addr & 0xFFF <= 0xFFC {
            let (physical, attributes) = self.map_with_privilege(addr, Access::Read, false)?;
            return self.inner.read32_with_cache_policy(
                physical,
                attributes.data_cache_policy(
                    self.params.data_cache_enabled,
                    self.params.smp_enabled,
                    self.params.scu_enabled,
                ),
            );
        }
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8_unprivileged(addr.wrapping_add(index as u32))?;
        }
        Ok(u32::from_le_bytes(bytes))
    }

    fn write32_unprivileged(&mut self, addr: u32, value: u32) -> Result<()> {
        if addr & 0xFFF <= 0xFFC {
            let (physical, attributes) = self.map_with_privilege(addr, Access::Write, false)?;
            return self.inner.write32_with_cache_policy(
                physical,
                value,
                attributes.data_cache_policy(
                    self.params.data_cache_enabled,
                    self.params.smp_enabled,
                    self.params.scu_enabled,
                ),
            );
        }
        for (index, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8_unprivileged(addr.wrapping_add(index as u32), byte)?;
        }
        Ok(())
    }

    fn read16(&mut self, addr: u32) -> Result<u16> {
        if addr & 0xFFF <= 0xFFE {
            let (physical, attributes) =
                self.map_with_privilege(addr, Access::Read, self.params.privileged)?;
            return self.inner.read16_with_cache_policy(
                physical,
                attributes.data_cache_policy(
                    self.params.data_cache_enabled,
                    self.params.smp_enabled,
                    self.params.scu_enabled,
                ),
            );
        }
        let lo = self.read8(addr)?;
        let hi = self.read8(addr.wrapping_add(1))?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    fn read32(&mut self, addr: u32) -> Result<u32> {
        if addr & 0xFFF <= 0xFFC {
            let (physical, attributes) =
                self.map_with_privilege(addr, Access::Read, self.params.privileged)?;
            return self.inner.read32_with_cache_policy(
                physical,
                attributes.data_cache_policy(
                    self.params.data_cache_enabled,
                    self.params.smp_enabled,
                    self.params.scu_enabled,
                ),
            );
        }
        let mut bytes = [0u8; 4];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8(addr.wrapping_add(i as u32))?;
        }
        Ok(u32::from_le_bytes(bytes))
    }

    fn write16(&mut self, addr: u32, value: u16) -> Result<()> {
        if addr & 0xFFF <= 0xFFE {
            let (physical, attributes) =
                self.map_with_privilege(addr, Access::Write, self.params.privileged)?;
            return self.inner.write16_with_cache_policy(
                physical,
                value,
                attributes.data_cache_policy(
                    self.params.data_cache_enabled,
                    self.params.smp_enabled,
                    self.params.scu_enabled,
                ),
            );
        }
        for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8(addr.wrapping_add(i as u32), byte)?;
        }
        Ok(())
    }

    fn write32(&mut self, addr: u32, value: u32) -> Result<()> {
        if addr & 0xFFF <= 0xFFC {
            let (physical, attributes) =
                self.map_with_privilege(addr, Access::Write, self.params.privileged)?;
            return self.inner.write32_with_cache_policy(
                physical,
                value,
                attributes.data_cache_policy(
                    self.params.data_cache_enabled,
                    self.params.smp_enabled,
                    self.params.scu_enabled,
                ),
            );
        }
        for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8(addr.wrapping_add(i as u32), byte)?;
        }
        Ok(())
    }

    fn drain_write_buffer(&mut self) -> Result<()> {
        self.inner.drain_write_buffer()
    }

    fn take_interrupt_state_touched(&mut self) -> bool {
        self.inner.take_interrupt_state_touched()
    }

    fn data_memory_barrier(&mut self) -> Result<()> {
        self.inner.data_memory_barrier()
    }

    fn instruction_sync_barrier(&mut self) -> Result<()> {
        self.inner.instruction_sync_barrier()
    }

    fn exclusive_read(&mut self, addr: u32, size: usize) -> Result<(u64, u64)> {
        let physical = self.map(addr, Access::Read)?;
        self.inner.exclusive_read(physical, size)
    }

    fn exclusive_write(
        &mut self,
        addr: u32,
        size: usize,
        value: u64,
        reservation: Option<u64>,
    ) -> Result<bool> {
        let physical = self.map(addr, Access::Write)?;
        self.inner
            .exclusive_write(physical, size, value, reservation)
    }
}

impl Arm11Core {
    /// Executes the privileged CP15 VA-to-PA operation and updates PAR.
    pub(super) fn translate_va_to_pa_register<B: Bus + ?Sized>(
        &mut self,
        bus: &mut B,
        virtual_address: u32,
        access: Access,
        privileged_access: bool,
    ) -> Result<()> {
        let mut tlb = std::mem::take(&mut self.tlb);
        bus.set_arm11_smp_mode(self.cp15.core_id(), self.cp15.smp_mode_enabled());
        let scu_enabled = bus.arm11_scu_enabled();
        let params = Params {
            ttbr0: self.cp15.ttbr0(),
            ttbr1: self.cp15.ttbr1(),
            n: self.cp15.ttbcr_n(),
            dacr: self.cp15.dacr(),
            asid: self.cp15.asid(),
            fcse_pid: self.cp15.fcse_pid(),
            xp: self.cp15.extended_page_tables(),
            sctlr_s: self.cp15.legacy_sctlr_s(),
            sctlr_r: self.cp15.legacy_sctlr_r(),
            tre: self.cp15.memory_region_remap_enabled(),
            data_cache_enabled: self.cp15.sctlr() & (1 << 2) != 0,
            smp_enabled: self.cp15.smp_mode_enabled(),
            scu_enabled,
            primary_remap: self.cp15.primary_memory_remap(),
            normal_remap: self.cp15.normal_memory_remap(),
            tlb_preserve: self.cp15.tlb_preserve(),
            tlb_victim: self.cp15.tlb_victim(),
            privileged: self.cpsr.privileged(),
        };

        let translation_result = if self.cp15.mmu_enabled() {
            let mut mmu = MmuBus::new(bus, params, &mut tlb);
            mmu.translate_for_pa_register(virtual_address, access, privileged_access)
        } else {
            // With translation disabled, data accesses use a flat address map.
            // The default data-side type is Strongly Ordered before TEX remap.
            let attributes = if params.tre {
                DescriptorMemoryAttributes {
                    tex: 0,
                    cacheable: false,
                    bufferable: false,
                    shareable: true,
                }
                .resolve(&params)
            } else {
                MemoryAttributes::strongly_ordered()
            };
            Ok(PaTranslation::Mapped {
                physical_address: virtual_address,
                attributes,
            })
        };
        // Restore the CPU's TLB even when the page-table bus itself fails.
        self.tlb = tlb;
        let translation = translation_result?;

        let pa_register = match translation {
            PaTranslation::Mapped {
                physical_address,
                attributes,
            } => attributes.to_pa_register(physical_address),
            PaTranslation::Fault(fault) => ((fault.status & 0xF) << 1) | 1,
        };
        self.cp15.set_pa_register(pa_register);
        Ok(())
    }

    /// Runs a translated instruction batch while retaining the software TLB
    /// and MMU adapter for the duration of the batch. CP15 instructions and
    /// observable device-state changes return to the precise single-step path.
    pub(super) fn run_fast_translated<B: Bus + ?Sized>(
        &mut self,
        bus: &mut B,
        budget: u64,
    ) -> Result<(u64, FastRunExit)> {
        if budget == 0 {
            return Ok((0, FastRunExit::Budget));
        }
        if !self.cp15.mmu_enabled() || !self.fast_path_eligible() {
            return Ok((0, FastRunExit::NeedsPreciseStep));
        }

        let mut tlb = std::mem::take(&mut self.tlb);
        bus.set_arm11_smp_mode(self.cp15.core_id(), self.cp15.smp_mode_enabled());
        let scu_enabled = bus.arm11_scu_enabled();
        let params = Params {
            ttbr0: self.cp15.ttbr0(),
            ttbr1: self.cp15.ttbr1(),
            n: self.cp15.ttbcr_n(),
            dacr: self.cp15.dacr(),
            asid: self.cp15.asid(),
            fcse_pid: self.cp15.fcse_pid(),
            xp: self.cp15.extended_page_tables(),
            sctlr_s: self.cp15.legacy_sctlr_s(),
            sctlr_r: self.cp15.legacy_sctlr_r(),
            tre: self.cp15.memory_region_remap_enabled(),
            data_cache_enabled: self.cp15.sctlr() & (1 << 2) != 0,
            smp_enabled: self.cp15.smp_mode_enabled(),
            scu_enabled,
            primary_remap: self.cp15.primary_memory_remap(),
            normal_remap: self.cp15.normal_memory_remap(),
            tlb_preserve: self.cp15.tlb_preserve(),
            tlb_victim: self.cp15.tlb_victim(),
            privileged: self.cpsr.privileged(),
        };

        // Keep the TLB even on an instruction or translation error. In
        // particular, do not use ? while MmuBus owns the temporary TLB.
        let (executed, exit, fault, execution_error) = {
            let mut mmu = MmuBus::new(bus, params, &mut tlb);
            let mut executed = 0u64;
            let mut exit = FastRunExit::Budget;
            let mut execution_error = None;

            while executed < budget {
                // CPSR mode changes (for example, an MSR) affect the
                // privilege check of the next instruction's fetch/data access.
                mmu.params.privileged = self.cpsr.privileged();

                let pc = self.pc();
                let thumb = self.cpsr.thumb();
                if !thumb {
                    let mode = self.cpsr.mode();
                    if let Some(slot) =
                        self.block_cache
                            .lookup_slot(pc, mode, &mut mmu, &mut self.decode_cache)
                    {
                        let remaining = usize::try_from(budget - executed).unwrap_or(usize::MAX);
                        for index in 0..self.block_cache.len_at(slot).min(remaining) {
                            let Some(cached) = self.block_cache.instruction_at(slot, index) else {
                                break;
                            };
                            let instruction_pc = self.pc();
                            if instruction_pc
                                != pc.wrapping_add(index as u32 * ARM_INSTRUCTION_SIZE)
                            {
                                break;
                            }
                            self.branch_taken = false;
                            let mut event = match self.execute_ir(&mut mmu, cached.ir) {
                                Ok(event) => event,
                                Err(error) => {
                                    execution_error = Some(error);
                                    break;
                                }
                            };
                            if !self.branch_taken {
                                self.regs[PC] = instruction_pc.wrapping_add(ARM_INSTRUCTION_SIZE);
                            }
                            if std::mem::take(&mut self.exception_return_wakeup) {
                                event = StepEvent::ExceptionReturn;
                            }
                            if event != StepEvent::Executed {
                                exit = FastRunExit::Event(event);
                                break;
                            }

                            executed += 1;
                            mmu.params.privileged = self.cpsr.privileged();
                            if mmu.take_interrupt_state_touched() || !self.fast_path_eligible() {
                                exit = FastRunExit::Yield;
                                break;
                            }
                            if cached.ends_block {
                                break;
                            }
                        }
                        if execution_error.is_some() || exit != FastRunExit::Budget {
                            break;
                        }
                        continue;
                    }
                }
                if thumb {
                    let mode = self.cpsr.mode();
                    if let Some(slot) = self.thumb_block_cache.lookup_slot(
                        pc,
                        mode,
                        &mut mmu,
                        &mut self.thumb_decode_cache,
                    ) {
                        let remaining = usize::try_from(budget - executed).unwrap_or(usize::MAX);
                        for index in 0..self.thumb_block_cache.len_at(slot).min(remaining) {
                            let Some(operation) = self.thumb_block_cache.operation_at(slot, index)
                            else {
                                break;
                            };
                            let instruction_pc = self.pc();
                            if instruction_pc
                                != pc.wrapping_add(index as u32 * THUMB_INSTRUCTION_SIZE)
                            {
                                break;
                            }
                            self.branch_taken = false;
                            let mut event = match self.execute_thumb_fast_decoded(operation) {
                                Ok(event) => event,
                                Err(error) => {
                                    execution_error = Some(error);
                                    break;
                                }
                            };
                            if !self.branch_taken {
                                self.regs[PC] = instruction_pc.wrapping_add(THUMB_INSTRUCTION_SIZE);
                            }
                            if std::mem::take(&mut self.exception_return_wakeup) {
                                event = StepEvent::ExceptionReturn;
                            }
                            if event != StepEvent::Executed {
                                exit = FastRunExit::Event(event);
                                break;
                            }

                            executed += 1;
                            mmu.params.privileged = self.cpsr.privileged();
                            if mmu.take_interrupt_state_touched() || !self.fast_path_eligible() {
                                exit = FastRunExit::Yield;
                                break;
                            }
                        }
                        if execution_error.is_some() || exit != FastRunExit::Budget {
                            break;
                        }
                        continue;
                    }
                }
                mmu.fetching = true;
                let fetched = if thumb {
                    mmu.read16(pc).map(u32::from)
                } else {
                    mmu.read32(pc)
                };
                mmu.fetching = false;

                let instruction = match fetched {
                    Ok(instruction) => instruction,
                    Err(error) => {
                        execution_error = Some(error);
                        break;
                    }
                };

                if Self::needs_precise_step(instruction, thumb) {
                    exit = FastRunExit::NeedsPreciseStep;
                    break;
                }

                self.branch_taken = false;
                let execution = if thumb {
                    self.execute_thumb_fast(&mut mmu, instruction)
                        .map(|event| (event, THUMB_INSTRUCTION_SIZE))
                } else {
                    self.execute_arm_cached(&mut mmu, instruction)
                        .map(|event| (event, ARM_INSTRUCTION_SIZE))
                };
                let (mut event, size) = match execution {
                    Ok(result) => result,
                    Err(error) => {
                        execution_error = Some(error);
                        break;
                    }
                };

                if !self.branch_taken {
                    self.regs[PC] = pc.wrapping_add(size);
                }
                if std::mem::take(&mut self.exception_return_wakeup) {
                    event = StepEvent::ExceptionReturn;
                }
                if event != StepEvent::Executed {
                    exit = FastRunExit::Event(event);
                    break;
                }

                executed += 1;
                mmu.params.privileged = self.cpsr.privileged();
                if mmu.take_interrupt_state_touched() || !self.fast_path_eligible() {
                    exit = FastRunExit::Yield;
                    break;
                }
            }

            (executed, exit, mmu.fault, execution_error)
        };

        self.tlb = tlb;
        if let Some(fault) = fault {
            self.fault_latched = true;
            self.prefetch_fault = fault.access == Access::Execute;
            match fault.access {
                Access::Execute => self.cp15.latch_prefetch_fault(fault.status, fault.address),
                access => {
                    self.cp15
                        .latch_data_fault(fault.status, fault.address, access == Access::Write)
                }
            }
        }
        if let Some(error) = execution_error {
            return Err(error);
        }

        Ok((executed, exit))
    }

    /// Executes one instruction with address translation enabled.
    pub(super) fn step_translated<B: Bus + ?Sized>(
        &mut self,
        bus: &mut B,
        pc: u32,
    ) -> Result<StepEvent> {
        let mut tlb = std::mem::take(&mut self.tlb);
        bus.set_arm11_smp_mode(self.cp15.core_id(), self.cp15.smp_mode_enabled());
        let scu_enabled = bus.arm11_scu_enabled();

        let params = Params {
            ttbr0: self.cp15.ttbr0(),
            ttbr1: self.cp15.ttbr1(),
            n: self.cp15.ttbcr_n(),
            dacr: self.cp15.dacr(),
            asid: self.cp15.asid(),
            fcse_pid: self.cp15.fcse_pid(),
            xp: self.cp15.extended_page_tables(),
            sctlr_s: self.cp15.legacy_sctlr_s(),
            sctlr_r: self.cp15.legacy_sctlr_r(),
            tre: self.cp15.memory_region_remap_enabled(),
            data_cache_enabled: self.cp15.sctlr() & (1 << 2) != 0,
            smp_enabled: self.cp15.smp_mode_enabled(),
            scu_enabled,
            primary_remap: self.cp15.primary_memory_remap(),
            normal_remap: self.cp15.normal_memory_remap(),
            tlb_preserve: self.cp15.tlb_preserve(),
            tlb_victim: self.cp15.tlb_victim(),
            privileged: self.cpsr.privileged(),
        };
        let (outcome, fault) = {
            let mut mmu = MmuBus::new(bus, params, &mut tlb);
            let outcome = self.fetch_and_execute(&mut mmu, pc);
            (outcome, mmu.fault)
        };
        self.tlb = tlb;

        if let Some(fault) = fault {
            self.fault_latched = true;
            self.prefetch_fault = fault.access == Access::Execute;
            match fault.access {
                Access::Execute => self.cp15.latch_prefetch_fault(fault.status, fault.address),
                access => {
                    self.cp15
                        .latch_data_fault(fault.status, fault.address, access == Access::Write)
                }
            }
        }
        let (event, size) = outcome?;
        if !self.branch_taken {
            self.regs[PC] = pc.wrapping_add(size);
        }
        Ok(event)
    }

    fn fetch_and_execute<B: Bus + ?Sized>(
        &mut self,
        mmu: &mut MmuBus<'_, B>,
        pc: u32,
    ) -> Result<(StepEvent, u32)> {
        mmu.fetching = true;
        let thumb = self.cpsr.thumb();
        let fetched = if thumb {
            mmu.read16(pc).map(u32::from)
        } else {
            mmu.read32(pc)
        };
        mmu.fetching = false;
        let instruction = fetched?;
        if thumb {
            Ok((
                self.execute_thumb(mmu, instruction)?,
                THUMB_INSTRUCTION_SIZE,
            ))
        } else {
            Ok((self.execute_arm(mmu, instruction)?, ARM_INSTRUCTION_SIZE))
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::cpu::{Psr, SP};
    use crate::memory::FlatMemory;

    const L1: u32 = 0x4000;
    const L2: u32 = 0x8000;
    const MEM_SIZE: usize = 0x4_0000;

    pub(super) const SECTION: u32 = 0b10;
    pub(super) const SECTION_AP_RW_ALL: u32 = 0b11 << 10;
    const SECTION_AP_PRIV_RW: u32 = 0b01 << 10;
    const SECTION_APX: u32 = 1 << 15;
    pub(super) const SECTION_XN: u32 = 1 << 4;
    const COARSE: u32 = 0b01;
    const SMALL: u32 = 0b10;
    const SMALL_AP_RW_ALL: u32 = 0b11 << 4;
    const SMALL_APX: u32 = 1 << 9;

    pub(super) fn domain(d: u32) -> u32 {
        d << 5
    }

    /// Memory with an empty L1 table and a CPU with the MMU enabled (XP=1).
    pub(super) fn machine() -> (Arm11Core, FlatMemory) {
        let mem = FlatMemory::new(0, MEM_SIZE);
        let mut cpu = Arm11Core::new();
        cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
        cpu.cp15.write(true, 0, 2, 0, 0, L1).unwrap();
        // Domain 0 = client, domain 1 = manager, domain 2 = no access.
        cpu.cp15
            .write(true, 0, 3, 0, 0, 0b01 | (0b11 << 2))
            .unwrap();
        cpu.cp15.write(true, 0, 1, 0, 0, 1 | (1 << 23)).unwrap();
        (cpu, mem)
    }

    pub(super) fn set_l1(mem: &mut FlatMemory, index: u32, descriptor: u32) {
        mem.write32(L1 + index * 4, descriptor).unwrap();
    }

    pub(super) fn params(cpu: &Arm11Core) -> Params {
        Params {
            ttbr0: cpu.cp15.ttbr0(),
            ttbr1: cpu.cp15.ttbr1(),
            n: cpu.cp15.ttbcr_n(),
            dacr: cpu.cp15.dacr(),
            asid: cpu.cp15.asid(),
            fcse_pid: cpu.cp15.fcse_pid(),
            xp: cpu.cp15.extended_page_tables(),
            sctlr_s: cpu.cp15.legacy_sctlr_s(),
            sctlr_r: cpu.cp15.legacy_sctlr_r(),
            tre: cpu.cp15.memory_region_remap_enabled(),
            data_cache_enabled: cpu.cp15.sctlr() & (1 << 2) != 0,
            smp_enabled: cpu.cp15.smp_mode_enabled(),
            scu_enabled: false,
            primary_remap: cpu.cp15.primary_memory_remap(),
            normal_remap: cpu.cp15.normal_memory_remap(),
            tlb_preserve: cpu.cp15.tlb_preserve(),
            tlb_victim: cpu.cp15.tlb_victim(),
            privileged: cpu.cpsr.privileged(),
        }
    }

    fn walk(cpu: &Arm11Core, mem: &mut FlatMemory, va: u32, access: Access) -> Walk {
        translate(mem, &params(cpu), va, access).unwrap()
    }

    fn entry(cpu: &Arm11Core, mem: &mut FlatMemory, va: u32) -> TlbEntry {
        match walk_page_tables(mem, &params(cpu), va, Access::Read).unwrap() {
            PageWalk::Mapped(entry) => entry,
            PageWalk::Fault(fault) => panic!("expected a mapping, got fault {:#x}", fault.status),
        }
    }

    fn status_of(walk: Walk) -> u32 {
        match walk {
            Walk::Fault(fault) => fault.status,
            Walk::Mapped(pa) => panic!("expected a fault, got {pa:#x}"),
        }
    }

    struct ImmutableCodeBus {
        memory: FlatMemory,
        code_size: u32,
        backing_id: u64,
    }

    impl Bus for ImmutableCodeBus {
        fn read8(&mut self, address: u32) -> Result<u8> {
            self.memory.read8(address)
        }

        fn write8(&mut self, address: u32, value: u8) -> Result<()> {
            self.memory.write8(address, value)
        }

        fn immutable_instruction_location(
            &mut self,
            address: u32,
            size: u32,
        ) -> Option<crate::memory::ImmutableCodeLocation> {
            let end = address.checked_add(size)?;
            if size == 0 || end > self.code_size {
                return None;
            }
            Some(crate::memory::ImmutableCodeLocation {
                backing_id: self.backing_id,
                offset: u64::from(address),
            })
        }
    }

    #[derive(Debug)]
    struct CachePolicyTrackingBus {
        memory: FlatMemory,
        last_read_policy: Option<CachePolicy>,
        last_write_policy: Option<CachePolicy>,
    }

    impl Bus for CachePolicyTrackingBus {
        fn read8(&mut self, address: u32) -> Result<u8> {
            self.memory.read8(address)
        }

        fn write8(&mut self, address: u32, value: u8) -> Result<()> {
            self.memory.write8(address, value)
        }

        fn read8_with_cache_policy(&mut self, address: u32, policy: CachePolicy) -> Result<u8> {
            self.last_read_policy = Some(policy);
            self.memory.read8(address)
        }

        fn write8_with_cache_policy(
            &mut self,
            address: u32,
            value: u8,
            policy: CachePolicy,
        ) -> Result<()> {
            self.last_write_policy = Some(policy);
            self.memory.write8(address, value)
        }
    }

    #[test]
    fn xp_section_retains_tex_cb_and_shareable_attributes() {
        let (cpu, mut mem) = machine();
        let va = 0x1234_5678;
        set_l1(
            &mut mem,
            0x123,
            0x0120_0000 | SECTION | SECTION_AP_RW_ALL | (4 << 12) | (1 << 16) | (1 << 3) | (1 << 2),
        );

        assert_eq!(
            entry(&cpu, &mut mem, va).memory_attributes,
            MemoryAttributes {
                memory_type: MemoryType::Normal,
                shareable: true,
                inner: 3,
                outer: 0,
            }
        );
    }

    #[test]
    fn xp_small_page_uses_its_own_tex_field_and_shareability_bit() {
        let (cpu, mut mem) = machine();
        let va = 0x2000_1000;
        set_l1(&mut mem, 0x200, L2 | COARSE);
        mem.write32(
            L2 + 4,
            0x0002_0000 | SMALL | SMALL_AP_RW_ALL | (5 << 6) | (1 << 10) | (1 << 3) | (1 << 2),
        )
        .unwrap();

        assert_eq!(
            entry(&cpu, &mut mem, va).memory_attributes,
            MemoryAttributes {
                memory_type: MemoryType::Normal,
                shareable: true,
                inner: 3,
                outer: 1,
            }
        );
    }

    #[test]
    fn legacy_small_page_without_tex_uses_device_cb_encoding() {
        let (cpu, mut mem) = legacy_machine();
        let va = 0x2000_0000;
        set_l1(&mut mem, 0x200, L2 | COARSE);
        mem.write32(L2, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL | (1 << 2))
            .unwrap();

        assert_eq!(
            entry(&cpu, &mut mem, va).memory_attributes,
            MemoryAttributes {
                memory_type: MemoryType::Device,
                shareable: true,
                inner: 0,
                outer: 0,
            }
        );
    }

    #[test]
    fn tre_maps_descriptor_type_and_cache_policy_through_prrr_and_nmrr() {
        let (mut cpu, mut mem) = machine();
        let va = 0x2000_0000;
        set_l1(
            &mut mem,
            0x200,
            SECTION | SECTION_AP_RW_ALL | (1 << 16) | (1 << 3) | (1 << 2),
        );

        // Index {TEX[0],C,B}=011 maps to Normal. Remap S=1 as shareable,
        // with Inner=01 and Outer=11.
        cpu.cp15
            .write(true, 0, 10, 2, 0, (1 << 19) | (2 << 6))
            .unwrap();
        cpu.cp15
            .write(true, 0, 10, 2, 1, (1 << 6) | (3 << 22))
            .unwrap();
        cpu.cp15
            .write(true, 0, 1, 0, 0, 1 | (1 << 23) | (1 << 28))
            .unwrap();

        assert_eq!(
            entry(&cpu, &mut mem, va).memory_attributes,
            MemoryAttributes {
                memory_type: MemoryType::Normal,
                shareable: true,
                inner: 1,
                outer: 3,
            }
        );
    }

    #[test]
    fn tre_maps_every_documented_prrr_nmrr_index() {
        let (cpu, _mem) = machine();
        let mut parameters = params(&cpu);
        parameters.tre = true;

        // TR6 is not implemented by ARM11 MPCore: PRRR[13:12] is SBZ/RAZ.
        // Exercise the seven documented entries, including the high NMRR
        // fields for index 7, and keep index 6 out of the expected-value table.
        let primary_types = [0u32, 1, 2, 3, 2, 1, 0, 2];
        let inner_attributes = [0u32, 0, 1, 0, 2, 0, 0, 3];
        let outer_attributes = [0u32, 0, 3, 0, 2, 0, 0, 1];
        let shareable = [false, false, true, true, false, true, false, true];

        let mut primary_remap = (1 << 16) | (1 << 19);
        let mut normal_remap = 0u32;
        for index in [0u32, 1, 2, 3, 4, 5, 7] {
            primary_remap |= primary_types[index as usize] << (index * 2);
            normal_remap |= inner_attributes[index as usize] << (index * 2);
            normal_remap |= outer_attributes[index as usize] << (16 + index * 2);
        }
        parameters.primary_remap = primary_remap;
        parameters.normal_remap = normal_remap;

        let expected = [
            (0, MemoryType::StronglyOrdered, true, 0, 0),
            (1, MemoryType::Device, true, 0, 0),
            (2, MemoryType::Normal, true, 1, 3),
            (3, MemoryType::Reserved, false, 0, 0),
            (4, MemoryType::Normal, false, 2, 2),
            (5, MemoryType::Device, false, 0, 0),
            (7, MemoryType::Normal, true, 3, 1),
        ];

        for (index, memory_type, is_shareable, inner, outer) in expected {
            let descriptor = DescriptorMemoryAttributes {
                tex: (index >> 2) as u8,
                cacheable: index & 0b010 != 0,
                bufferable: index & 0b001 != 0,
                shareable: shareable[index as usize],
            };
            assert_eq!(
                descriptor.resolve(&parameters),
                MemoryAttributes {
                    memory_type,
                    shareable: is_shareable,
                    inner,
                    outer,
                },
                "unexpected remapped attributes for index {index:03b}",
            );
        }
    }

    #[test]
    fn resolved_inner_attributes_select_dcache_policy_and_respect_sctlr_c() {
        let attributes = |memory_type, inner| MemoryAttributes {
            memory_type,
            shareable: false,
            inner,
            outer: 3,
        };

        assert_eq!(
            attributes(MemoryType::Normal, 0).data_cache_policy(true, false, false),
            CachePolicy::NormalNonCacheable
        );
        assert_eq!(
            attributes(MemoryType::Normal, 1).data_cache_policy(true, false, false),
            CachePolicy::WriteBack
        );
        assert_eq!(
            attributes(MemoryType::Normal, 2).data_cache_policy(true, false, false),
            CachePolicy::NormalNonCacheable
        );
        assert_eq!(
            attributes(MemoryType::Normal, 3).data_cache_policy(true, false, false),
            CachePolicy::WriteBack
        );
        assert_eq!(
            attributes(MemoryType::Normal, 3).data_cache_policy(false, false, false),
            CachePolicy::NormalNonCacheable
        );
        assert_eq!(
            attributes(MemoryType::Device, 3).data_cache_policy(true, false, false),
            CachePolicy::NonCacheable
        );
        assert_eq!(
            attributes(MemoryType::StronglyOrdered, 3).data_cache_policy(true, false, false),
            CachePolicy::NonCacheable
        );
    }

    #[test]
    fn mmu_bus_applies_shared_cacheability_gate_to_real_loads_and_stores() {
        let (cpu, mut memory) = machine();
        let virtual_address = 0x0010_0000;
        // Section mapping: Normal WBWA (TEX=001,C=1,B=1), Shareable.
        set_l1(
            &mut memory,
            1,
            SECTION | SECTION_AP_RW_ALL | (1 << 16) | (1 << 12) | (1 << 3) | (1 << 2),
        );
        let mut bus = CachePolicyTrackingBus {
            memory,
            last_read_policy: None,
            last_write_policy: None,
        };

        for (smp_enabled, scu_enabled, expected) in [
            (false, false, CachePolicy::NormalNonCacheable),
            (true, false, CachePolicy::NormalNonCacheable),
            (false, true, CachePolicy::NormalNonCacheable),
            (true, true, CachePolicy::WriteBack),
        ] {
            let mut parameters = params(&cpu);
            parameters.data_cache_enabled = true;
            parameters.smp_enabled = smp_enabled;
            parameters.scu_enabled = scu_enabled;

            let mut tlb = TranslationLookasideBuffer::default();
            {
                let mut mmu = MmuBus::new(&mut bus, parameters, &mut tlb);
                let _ = mmu.read8(virtual_address).unwrap();
                mmu.write8(virtual_address, 0x5A).unwrap();
            }

            assert_eq!(
                bus.last_read_policy,
                Some(expected),
                "read policy mismatch for ACTLR.SMP={smp_enabled}, SCU={scu_enabled}",
            );
            assert_eq!(
                bus.last_write_policy,
                Some(expected),
                "write policy mismatch for ACTLR.SMP={smp_enabled}, SCU={scu_enabled}",
            );
        }
    }

    #[test]
    fn shared_normal_wbwa_requires_both_actlr_smp_and_scu_enable() {
        let shared_wbwa = MemoryAttributes {
            memory_type: MemoryType::Normal,
            shareable: true,
            inner: 1,
            outer: 1,
        };
        let private_wbwa = MemoryAttributes {
            shareable: false,
            ..shared_wbwa
        };

        // Private Normal WBWA can use this CPU's local cache in AMP mode.
        assert_eq!(
            private_wbwa.data_cache_policy(true, false, false),
            CachePolicy::WriteBack
        );
        // A Shared page is bypassed unless both cluster conditions hold.
        assert_eq!(
            shared_wbwa.data_cache_policy(true, false, false),
            CachePolicy::NormalNonCacheable
        );
        assert_eq!(
            shared_wbwa.data_cache_policy(true, true, false),
            CachePolicy::NormalNonCacheable
        );
        assert_eq!(
            shared_wbwa.data_cache_policy(true, false, true),
            CachePolicy::NormalNonCacheable
        );
        assert_eq!(
            shared_wbwa.data_cache_policy(true, true, true),
            CachePolicy::WriteBack
        );
        // Disabling SCTLR.C still bypasses the L1 D-cache in SMP mode.
        assert_eq!(
            shared_wbwa.data_cache_policy(false, true, true),
            CachePolicy::NormalNonCacheable
        );
    }

    #[test]
    fn tre_disabled_tex_cb_encodings_match_the_arm11_attribute_matrix() {
        let (cpu, _mem) = machine();
        let params = params(&cpu);

        // The ARM11 table marks TEX=001,C=1,B=0 as reserved; only
        // TEX=001,C=1,B=1 maps to write-back/write-allocate.
        for tex in 0u8..=7 {
            for cache_bits in 0u8..=3 {
                let descriptor = DescriptorMemoryAttributes {
                    tex,
                    cacheable: cache_bits & 0b10 != 0,
                    bufferable: cache_bits & 0b01 != 0,
                    shareable: true,
                };
                let actual = descriptor.resolve(&params);
                let expected = match (tex, cache_bits) {
                    (0, 0) => MemoryAttributes::strongly_ordered(),
                    (0, 1) => MemoryAttributes {
                        memory_type: MemoryType::Device,
                        shareable: true,
                        inner: 0,
                        outer: 0,
                    },
                    (0, 2) => MemoryAttributes {
                        memory_type: MemoryType::Normal,
                        shareable: true,
                        inner: 2,
                        outer: 2,
                    },
                    (0, 3) => MemoryAttributes {
                        memory_type: MemoryType::Normal,
                        shareable: true,
                        inner: 3,
                        outer: 3,
                    },
                    (1, 0) => MemoryAttributes {
                        memory_type: MemoryType::Normal,
                        shareable: true,
                        inner: 0,
                        outer: 0,
                    },
                    (1, 3) => MemoryAttributes {
                        memory_type: MemoryType::Normal,
                        shareable: true,
                        inner: 1,
                        outer: 1,
                    },
                    (2, 0) => MemoryAttributes {
                        memory_type: MemoryType::Device,
                        shareable: false,
                        inner: 0,
                        outer: 0,
                    },
                    (4..=7, inner) => MemoryAttributes {
                        memory_type: MemoryType::Normal,
                        shareable: true,
                        inner,
                        outer: tex & 0b11,
                    },
                    _ => MemoryAttributes {
                        memory_type: MemoryType::Reserved,
                        shareable: false,
                        inner: 0,
                        outer: 0,
                    },
                };

                assert_eq!(
                    actual,
                    expected,
                    "unexpected attributes for TEX={tex:03b}, C={}, B={}",
                    u8::from(descriptor.cacheable),
                    u8::from(descriptor.bufferable),
                );
            }
        }
    }

    #[test]
    fn mmu_bus_reports_normal_device_and_strongly_ordered_attributes() {
        let (cpu, mut mem) = machine();
        let device_va = 0x0010_0000;
        let ordered_va = 0x0020_0000;
        let normal_va = 0x0030_0000;

        // TEX=0,C=0,B=1 resolves to Device.
        set_l1(&mut mem, 1, SECTION | SECTION_AP_RW_ALL | (1 << 2));
        // TEX=0,C=0,B=0 resolves to Strongly-ordered.
        set_l1(&mut mem, 2, SECTION | SECTION_AP_RW_ALL);
        // TEX=1,C=0,B=0 resolves to Normal.
        set_l1(&mut mem, 3, SECTION | SECTION_AP_RW_ALL | (1 << 12));

        let mut tlb = TranslationLookasideBuffer::default();
        let mut mmu = MmuBus::new(&mut mem, params(&cpu), &mut tlb);

        assert!(!mmu.is_normal_memory(device_va + 1, false, true).unwrap());
        assert!(!mmu.is_normal_memory(device_va + 1, true, true).unwrap());
        assert!(!mmu.is_normal_memory(ordered_va + 1, false, true).unwrap());
        assert!(mmu.is_normal_memory(normal_va + 1, false, true).unwrap());
        assert!(mmu.is_normal_memory(normal_va + 1, true, true).unwrap());
    }

    const UNALIGNED_DATA_VA: u32 = 0x0010_0801;
    const UNALIGNED_DATA_PA: u32 = 0x0000_0801;
    const SCTLR_M_XP_U: u32 = 1 | (1 << 23) | (1 << 22);

    fn a32_unaligned_machine(
        instruction: u32,
        data_descriptor: u32,
        sctlr: u32,
    ) -> (Arm11Core, FlatMemory) {
        let (mut cpu, mut mem) = machine();
        // Instructions execute from a Normal section. The data section maps
        // VA 0x0010_0000 to the same physical 1 MiB window for compact tests.
        set_l1(&mut mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        set_l1(&mut mem, 1, data_descriptor);
        mem.write32(0, instruction).unwrap();
        cpu.cp15.write(true, 0, 1, 0, 0, sctlr).unwrap();
        cpu.regs[1] = UNALIGNED_DATA_VA;
        (cpu, mem)
    }

    #[test]
    fn translated_a32_unaligned_word_and_halfword_accesses_work_on_normal_memory() {
        let normal = SECTION | SECTION_AP_RW_ALL | (1 << 12);

        for big_endian in [false, true] {
            let (mut load_word, mut load_word_mem) =
                a32_unaligned_machine(0xE591_0000, normal, SCTLR_M_XP_U);
            load_word.cpsr.set_big_endian(big_endian);
            load_word_mem
                .write32(UNALIGNED_DATA_PA, 0x4433_2211)
                .unwrap();
            load_word.step(&mut load_word_mem).unwrap();
            assert_eq!(
                load_word.regs[0],
                if big_endian { 0x1122_3344 } else { 0x4433_2211 }
            );

            let (mut store_word, mut store_word_mem) =
                a32_unaligned_machine(0xE581_0000, normal, SCTLR_M_XP_U);
            store_word.cpsr.set_big_endian(big_endian);
            store_word.regs[0] = 0xA1B2_C3D4;
            store_word.step(&mut store_word_mem).unwrap();
            let expected_word = if big_endian {
                [0xA1, 0xB2, 0xC3, 0xD4]
            } else {
                [0xD4, 0xC3, 0xB2, 0xA1]
            };
            for (offset, expected) in expected_word.into_iter().enumerate() {
                assert_eq!(
                    store_word_mem
                        .read8(UNALIGNED_DATA_PA + offset as u32)
                        .unwrap(),
                    expected
                );
            }

            let (mut load_halfword, mut load_halfword_mem) =
                a32_unaligned_machine(0xE1D1_00B0, normal, SCTLR_M_XP_U);
            load_halfword.cpsr.set_big_endian(big_endian);
            load_halfword_mem
                .write16(UNALIGNED_DATA_PA, 0x3412)
                .unwrap();
            load_halfword.step(&mut load_halfword_mem).unwrap();
            assert_eq!(
                load_halfword.regs[0],
                if big_endian { 0x1234 } else { 0x3412 }
            );

            let (mut store_halfword, mut store_halfword_mem) =
                a32_unaligned_machine(0xE1C1_00B0, normal, SCTLR_M_XP_U);
            store_halfword.cpsr.set_big_endian(big_endian);
            store_halfword.regs[0] = 0xA1B2;
            store_halfword.step(&mut store_halfword_mem).unwrap();
            let expected_halfword = if big_endian {
                [0xA1, 0xB2]
            } else {
                [0xB2, 0xA1]
            };
            for (offset, expected) in expected_halfword.into_iter().enumerate() {
                assert_eq!(
                    store_halfword_mem
                        .read8(UNALIGNED_DATA_PA + offset as u32)
                        .unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn translated_a32_unaligned_word_and_halfword_accesses_reject_device_and_ordered_memory() {
        let device = SECTION | SECTION_AP_RW_ALL | (1 << 2);
        let strongly_ordered = SECTION | SECTION_AP_RW_ALL;
        let instructions = [
            0xE591_0000, // LDR r0,[r1]
            0xE581_0000, // STR r0,[r1]
            0xE1D1_00B0, // LDRH r0,[r1]
            0xE1C1_00B0, // STRH r0,[r1]
        ];

        for descriptor in [device, strongly_ordered] {
            for instruction in instructions {
                let (mut cpu, mut mem) =
                    a32_unaligned_machine(instruction, descriptor, SCTLR_M_XP_U);
                cpu.regs[0] = 0xA1B2_C3D4;
                mem.write32(UNALIGNED_DATA_PA - 1, 0x1122_3344).unwrap();
                let before_first = mem.read32(UNALIGNED_DATA_PA - 1).unwrap();
                let before_second = mem.read32(UNALIGNED_DATA_PA + 3).unwrap();

                assert!(matches!(
                    cpu.step(&mut mem),
                    Err(Error::UndefinedInstruction { pc: 0, word }) if word == instruction
                ));
                assert_eq!(cpu.regs[0], 0xA1B2_C3D4);
                assert_eq!(cpu.regs[1], UNALIGNED_DATA_VA);
                assert_eq!(cpu.pc(), 0);
                assert_eq!(mem.read32(UNALIGNED_DATA_PA - 1).unwrap(), before_first);
                assert_eq!(mem.read32(UNALIGNED_DATA_PA + 3).unwrap(), before_second);
            }
        }
    }

    #[test]
    fn translated_alignment_fault_precedes_device_memory_unpredictability() {
        let device = SECTION | SECTION_AP_RW_ALL | (1 << 2);
        let (mut cpu, mut mem) =
            a32_unaligned_machine(0xE591_0000, device, SCTLR_M_XP_U | (1 << 1));
        cpu.regs[0] = 0xA1B2_C3D4;

        assert!(matches!(
            cpu.step(&mut mem),
            Err(Error::InvalidAccess { addr }) if addr == UNALIGNED_DATA_VA
        ));
        assert_eq!(cpu.regs[0], 0xA1B2_C3D4);
        assert_eq!(cpu.pc(), 0);
    }

    #[test]
    fn translated_legacy_swp_rejects_unaligned_device_memory_before_modifying_state() {
        let device = SECTION | SECTION_AP_RW_ALL | (1 << 2);
        let sctlr = 1 | (1 << 23);
        let (mut cpu, mut mem) = a32_unaligned_machine(0xE101_0092, device, sctlr);
        cpu.regs[0] = 0xCAFE_BABE;
        cpu.regs[2] = 0x1122_3344;
        mem.write32(UNALIGNED_DATA_PA - 1, 0xDDCC_BBAA).unwrap();
        let before = mem.read32(UNALIGNED_DATA_PA - 1).unwrap();

        assert!(matches!(
            cpu.step(&mut mem),
            Err(Error::UndefinedInstruction {
                pc: 0,
                word: 0xE101_0092
            })
        ));
        assert_eq!(cpu.regs[0], 0xCAFE_BABE);
        assert_eq!(cpu.regs[2], 0x1122_3344);
        assert_eq!(cpu.regs[1], UNALIGNED_DATA_VA);
        assert_eq!(mem.read32(UNALIGNED_DATA_PA - 1).unwrap(), before);
    }

    #[test]
    fn translated_legacy_block_transfers_align_normal_memory_and_preserve_original_writeback() {
        let normal = SECTION | SECTION_AP_RW_ALL | (1 << 12);
        let sctlr = 1 | (1 << 23);

        let (mut load, mut load_mem) = a32_unaligned_machine(0xE8B0_0006, normal, sctlr); // LDMIA r0!,{r1,r2}
        load.regs[0] = UNALIGNED_DATA_VA;
        load_mem
            .write32(UNALIGNED_DATA_PA - 1, 0x1122_3344)
            .unwrap();
        load_mem
            .write32(UNALIGNED_DATA_PA + 3, 0x5566_7788)
            .unwrap();
        load.step(&mut load_mem).unwrap();
        assert_eq!((load.regs[1], load.regs[2]), (0x1122_3344, 0x5566_7788));
        assert_eq!(load.regs[0], UNALIGNED_DATA_VA + 8);

        let (mut store, mut store_mem) = a32_unaligned_machine(0xE8A0_0006, normal, sctlr); // STMIA r0!,{r1,r2}
        store.regs[0] = UNALIGNED_DATA_VA;
        store.regs[1] = 0xA1B2_C3D4;
        store.regs[2] = 0x5566_7788;
        store.step(&mut store_mem).unwrap();
        assert_eq!(
            store_mem.read32(UNALIGNED_DATA_PA - 1).unwrap(),
            0xA1B2_C3D4
        );
        assert_eq!(
            store_mem.read32(UNALIGNED_DATA_PA + 3).unwrap(),
            0x5566_7788
        );
        assert_eq!(store.regs[0], UNALIGNED_DATA_VA + 8);
    }

    #[test]
    fn translated_legacy_unaligned_block_transfers_reject_device_and_ordered_memory() {
        let device = SECTION | SECTION_AP_RW_ALL | (1 << 2);
        let strongly_ordered = SECTION | SECTION_AP_RW_ALL;
        let sctlr = 1 | (1 << 23);

        for descriptor in [device, strongly_ordered] {
            for instruction in [0xE8B0_0006, 0xE8A0_0006] {
                let (mut cpu, mut mem) = a32_unaligned_machine(instruction, descriptor, sctlr);
                cpu.regs[0] = UNALIGNED_DATA_VA;
                cpu.regs[1] = 0xA1B2_C3D4;
                cpu.regs[2] = 0x5566_7788;
                mem.write32(UNALIGNED_DATA_PA - 1, 0x1122_3344).unwrap();
                mem.write32(UNALIGNED_DATA_PA + 3, 0x99AA_BBCC).unwrap();
                let before = (
                    mem.read32(UNALIGNED_DATA_PA - 1).unwrap(),
                    mem.read32(UNALIGNED_DATA_PA + 3).unwrap(),
                );

                assert!(matches!(
                    cpu.step(&mut mem),
                    Err(Error::UndefinedInstruction { pc: 0, word }) if word == instruction
                ));
                assert_eq!(cpu.regs[0], UNALIGNED_DATA_VA);
                assert_eq!(cpu.regs[1], 0xA1B2_C3D4);
                assert_eq!(cpu.regs[2], 0x5566_7788);
                assert_eq!(
                    (
                        mem.read32(UNALIGNED_DATA_PA - 1).unwrap(),
                        mem.read32(UNALIGNED_DATA_PA + 3).unwrap()
                    ),
                    before
                );
                assert_eq!(cpu.pc(), 0);
            }
        }
    }

    #[test]
    fn translated_legacy_srs_aligns_normal_memory_and_writes_back_the_original_stack_pointer() {
        let normal = SECTION | SECTION_AP_RW_ALL | (1 << 12);
        let sctlr = 1 | (1 << 23);
        let instruction = 0xF84D_0500 | (1 << 23) | (1 << 21) | Psr::IRQ_MODE;
        let (mut cpu, mut mem) = a32_unaligned_machine(instruction, normal, sctlr);

        cpu.regs[crate::cpu::LR] = 0x1122_3344;
        cpu.switch_mode(Psr::IRQ_MODE).unwrap();
        cpu.regs[crate::cpu::SP] = UNALIGNED_DATA_VA;
        cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
        cpu.set_saved_program_status(Psr(Psr::USER_MODE)).unwrap();

        assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
        assert_eq!(mem.read32(UNALIGNED_DATA_PA & !3).unwrap(), 0x1122_3344);
        assert_eq!(
            mem.read32((UNALIGNED_DATA_PA & !3) + 4).unwrap(),
            Psr::USER_MODE
        );
        cpu.switch_mode(Psr::IRQ_MODE).unwrap();
        assert_eq!(cpu.regs[crate::cpu::SP], UNALIGNED_DATA_VA + 8);
    }

    #[test]
    fn translated_legacy_srs_rejects_device_and_ordered_memory_atomically() {
        let descriptors = [
            SECTION | SECTION_AP_RW_ALL | (1 << 2), // Device
            SECTION | SECTION_AP_RW_ALL,            // Strongly-ordered
        ];
        let sctlr = 1 | (1 << 23);
        let instruction = 0xF84D_0500 | (1 << 23) | (1 << 21) | Psr::IRQ_MODE;

        for descriptor in descriptors {
            let (mut cpu, mut mem) = a32_unaligned_machine(instruction, descriptor, sctlr);
            cpu.regs[crate::cpu::LR] = 0x1122_3344;
            cpu.switch_mode(Psr::IRQ_MODE).unwrap();
            cpu.regs[crate::cpu::SP] = UNALIGNED_DATA_VA;
            cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
            cpu.set_saved_program_status(Psr(Psr::USER_MODE)).unwrap();
            mem.write32(UNALIGNED_DATA_PA & !3, 0xAABB_CCDD).unwrap();
            mem.write32((UNALIGNED_DATA_PA & !3) + 4, 0x5566_7788)
                .unwrap();

            assert!(matches!(
                cpu.step(&mut mem),
                Err(Error::UndefinedInstruction { pc: 0, word: found }) if found == instruction
            ));
            assert_eq!(cpu.pc(), 0);
            assert_eq!(mem.read32(UNALIGNED_DATA_PA & !3).unwrap(), 0xAABB_CCDD);
            assert_eq!(
                mem.read32((UNALIGNED_DATA_PA & !3) + 4).unwrap(),
                0x5566_7788
            );
            cpu.switch_mode(Psr::IRQ_MODE).unwrap();
            assert_eq!(cpu.regs[crate::cpu::SP], UNALIGNED_DATA_VA);
        }
    }

    #[test]
    fn translated_legacy_rfe_aligns_normal_memory_and_writes_back_original_base() {
        let normal = SECTION | SECTION_AP_RW_ALL | (1 << 12);
        let sctlr = 1 | (1 << 23);
        let instruction = 0xF8B0_0A00; // RFEIA r0!
        let (mut cpu, mut mem) = a32_unaligned_machine(instruction, normal, sctlr);
        cpu.regs[0] = UNALIGNED_DATA_VA;
        mem.write32(UNALIGNED_DATA_PA & !3, 0x2345).unwrap();
        mem.write32((UNALIGNED_DATA_PA & !3) + 4, Psr::SYSTEM_MODE)
            .unwrap();

        assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
        assert_eq!(cpu.pc(), 0x2344);
        assert_eq!(cpu.cpsr.mode(), Psr::SYSTEM_MODE);
        assert_eq!(cpu.regs[0], UNALIGNED_DATA_VA + 8);
    }

    #[test]
    fn translated_legacy_rfe_rejects_device_and_ordered_memory_atomically() {
        let descriptors = [
            SECTION | SECTION_AP_RW_ALL | (1 << 2), // Device
            SECTION | SECTION_AP_RW_ALL,            // Strongly-ordered
        ];
        let sctlr = 1 | (1 << 23);
        let instruction = 0xF8B0_0A00; // RFEIA r0!

        for descriptor in descriptors {
            let (mut cpu, mut mem) = a32_unaligned_machine(instruction, descriptor, sctlr);
            cpu.regs[0] = UNALIGNED_DATA_VA;
            mem.write32(UNALIGNED_DATA_PA & !3, 0x2345).unwrap();
            mem.write32((UNALIGNED_DATA_PA & !3) + 4, Psr::SYSTEM_MODE)
                .unwrap();

            assert!(matches!(
                cpu.step(&mut mem),
                Err(Error::UndefinedInstruction { pc: 0, word: found }) if found == instruction
            ));
            assert_eq!(cpu.pc(), 0);
            assert_eq!(cpu.cpsr.mode(), Psr::SUPERVISOR_MODE);
            assert_eq!(cpu.regs[0], UNALIGNED_DATA_VA);
        }
    }

    #[test]
    fn va_to_pa_populates_par_with_physical_page_and_resolved_attributes() {
        let (mut cpu, mut mem) = machine();
        let va = 0x1234_5678;
        set_l1(
            &mut mem,
            0x123,
            0x0120_0000 | SECTION | SECTION_AP_RW_ALL | (4 << 12) | (1 << 16) | (1 << 3) | (1 << 2),
        );

        cpu.translate_va_to_pa_register(&mut mem, va, Access::Read, true)
            .unwrap();
        assert_eq!(cpu.cp15.read(true, 0, 7, 4, 0), Ok(0x0124_51B0));

        // A translation fault is reported in PAR, not raised as an instruction abort.
        cpu.translate_va_to_pa_register(&mut mem, 0x5000_0000, Access::Read, true)
            .unwrap();
        assert_eq!(cpu.cp15.read(true, 0, 7, 4, 0), Ok(0x0B));
    }

    #[test]
    fn va_to_pa_applies_the_requested_user_permission_check() {
        let (mut cpu, mut mem) = machine();
        let va = 0x2000_0000;
        set_l1(&mut mem, 0x200, SECTION | SECTION_AP_PRIV_RW);

        // The MCR itself runs privileged, but opc2=3 requests a User write check.
        cpu.translate_va_to_pa_register(&mut mem, va, Access::Write, false)
            .unwrap();
        assert_eq!(cpu.cp15.read(true, 0, 7, 4, 0), Ok(0x1B));
    }

    #[test]
    fn guest_mcr_va_to_pa_uses_the_active_translated_mmu_bus() {
        let (mut cpu, mut mem) = machine();
        let target_va = 0x1234_5678;

        // Map instruction VA 0 to PA 0 and the target VA to a different PA section.
        set_l1(&mut mem, 0, SECTION | SECTION_AP_RW_ALL);
        set_l1(
            &mut mem,
            0x123,
            0x0120_0000 | SECTION | SECTION_AP_RW_ALL | (4 << 12) | (1 << 16) | (1 << 3) | (1 << 2),
        );
        mem.write32(0, 0xEE07_0F18).unwrap(); // MCR p15,0,r0,c7,c8,0
        cpu.regs[0] = target_va;

        assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
        assert_eq!(cpu.cp15.read(true, 0, 7, 4, 0), Ok(0x0124_51B0));
    }

    #[test]
    fn remap_register_changes_take_effect_for_cached_entries_after_tlbi() {
        let (mut cpu, mut mem) = machine();
        let va = 0x2000_0000;
        set_l1(
            &mut mem,
            0x200,
            SECTION | SECTION_AP_RW_ALL | (4 << 12) | (1 << 16) | (1 << 3) | (1 << 2),
        );

        let mut tlb = TranslationLookasideBuffer::default();
        let initial = {
            let mut mmu = MmuBus::new(&mut mem, params(&cpu), &mut tlb);
            mmu.translate_for_pa_register(va, Access::Read, true)
                .unwrap()
        };
        assert!(matches!(
            initial,
            PaTranslation::Mapped {
                attributes: MemoryAttributes {
                    memory_type: MemoryType::Normal,
                    inner: 3,
                    outer: 0,
                    ..
                },
                ..
            }
        ));

        // Reclassify the descriptor's {TEX[0], C, B}=011 region as Device,
        // but an existing TLB entry retains the attributes captured on walk.
        cpu.cp15
            .write(true, 0, 10, 2, 0, (1 << 17) | (1 << 6))
            .unwrap();
        cpu.cp15
            .write(true, 0, 1, 0, 0, 1 | (1 << 23) | (1 << 28))
            .unwrap();

        let before_invalidation = {
            let mut mmu = MmuBus::new(&mut mem, params(&cpu), &mut tlb);
            mmu.translate_for_pa_register(va, Access::Read, true)
                .unwrap()
        };
        assert!(matches!(
            before_invalidation,
            PaTranslation::Mapped {
                attributes: MemoryAttributes {
                    memory_type: MemoryType::Normal,
                    inner: 3,
                    outer: 0,
                    ..
                },
                ..
            }
        ));

        tlb.maintain(TlbMaintenance::All);
        let after_invalidation = {
            let mut mmu = MmuBus::new(&mut mem, params(&cpu), &mut tlb);
            mmu.translate_for_pa_register(va, Access::Read, true)
                .unwrap()
        };
        assert!(matches!(
            after_invalidation,
            PaTranslation::Mapped {
                attributes: MemoryAttributes {
                    memory_type: MemoryType::Device,
                    shareable: true,
                    inner: 0,
                    outer: 0,
                },
                ..
            }
        ));
    }

    #[test]
    fn guest_va_to_pa_checks_all_four_privileged_and_user_access_forms() {
        let target_va = 0x1234_5678;
        let expected_pa = 0x0124_5100;

        for (opc2, expected_par) in [
            (0, expected_pa), // privileged read
            (1, expected_pa), // privileged write
            (2, 0x1B),        // User read denied by AP=01
            (3, 0x1B),        // User write denied by AP=01
        ] {
            let (mut cpu, mut mem) = machine();
            set_l1(&mut mem, 0, SECTION | SECTION_AP_RW_ALL);
            set_l1(&mut mem, 0x123, 0x0120_0000 | SECTION | SECTION_AP_PRIV_RW);
            mem.write32(0, 0xEE07_0F18 | (opc2 << 5)).unwrap();
            mem.write32(4, 0xEE17_1F14).unwrap(); // MRC p15,0,r1,c7,c4,0
            cpu.regs[0] = target_va;

            assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
            assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
            assert_eq!(cpu.regs[1], expected_par, "op2={opc2}");
        }
    }

    #[test]
    fn guest_va_to_pa_applies_fcse_to_the_true_low_virtual_address() {
        let (mut cpu, mut mem) = machine();
        let fcse_pid = 0x0400_0000;
        let target_va = 0x0012_3456;
        set_l1(&mut mem, 0x040, SECTION | SECTION_AP_RW_ALL);
        set_l1(&mut mem, 0x041, 0x0240_0000 | SECTION | SECTION_AP_RW_ALL);
        cpu.cp15.write(true, 0, 13, 0, 0, fcse_pid).unwrap();
        mem.write32(0, 0xEE07_0F18).unwrap(); // MCR p15,0,r0,c7,c8,0
        mem.write32(4, 0xEE17_1F14).unwrap(); // MRC p15,0,r1,c7,c4,0
        cpu.regs[0] = target_va;

        assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
        assert_eq!(cpu.step(&mut mem).unwrap(), StepEvent::Executed);
        assert_eq!(cpu.regs[1], 0x0242_3100);
    }

    #[test]
    fn va_to_pa_is_flat_mapped_when_the_mmu_is_disabled() {
        let mut cpu = Arm11Core::new();
        cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
        let mut mem = FlatMemory::new(0, 16);
        cpu.translate_va_to_pa_register(&mut mem, 0x1234_5678, Access::Read, true)
            .unwrap();
        assert_eq!(cpu.cp15.read(true, 0, 7, 4, 0), Ok(0x1234_5100));
    }

    #[test]
    fn section_translation_keeps_the_offset_within_one_megabyte() {
        let (cpu, mut mem) = machine();
        set_l1(&mut mem, 0x123, SECTION | SECTION_AP_RW_ALL);
        assert_eq!(
            walk(&cpu, &mut mem, 0x1230_4567, Access::Read),
            Walk::Mapped(0x0000_4567)
        );
        // Section base comes from the descriptor.
        set_l1(&mut mem, 0x124, 0x0010_0000 | SECTION | SECTION_AP_RW_ALL);
        assert_eq!(
            walk(&cpu, &mut mem, 0x1240_0010, Access::Read),
            Walk::Mapped(0x0010_0010)
        );
    }

    #[test]
    fn supersection_translation_uses_sixteen_megabyte_granularity() {
        let (cpu, mut mem) = machine();
        for index in 0x300..0x310 {
            set_l1(
                &mut mem,
                index,
                0x0300_0000 | (1 << 18) | SECTION | SECTION_AP_RW_ALL,
            );
        }
        assert_eq!(
            walk(&cpu, &mut mem, 0x3012_3456, Access::Read),
            Walk::Mapped(0x0312_3456)
        );
    }

    #[test]
    fn coarse_tables_map_small_and_large_pages() {
        let (cpu, mut mem) = machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);
        mem.write32(L2 + 4, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL)
            .unwrap();
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_1ABC, Access::Write),
            Walk::Mapped(0x0002_0ABC)
        );
        // Large page: 64 KiB, replicated across sixteen entries.
        let large = 0x0003_0000 | 0b01 | SMALL_AP_RW_ALL;
        for i in 0..16 {
            mem.write32(L2 + (16 + i) * 4, large).unwrap();
        }
        assert_eq!(
            walk(&cpu, &mut mem, 0x2001_2345, Access::Read),
            Walk::Mapped(0x0003_2345)
        );
    }

    #[test]
    fn unmapped_addresses_raise_translation_faults() {
        let (cpu, mut mem) = machine();
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x5000_0000, Access::Read)),
            0x5
        );
        set_l1(&mut mem, 0x200, L2 | COARSE | domain(1));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Read)),
            0x7 | (1 << 4)
        );
    }

    #[test]
    fn domain_no_access_and_manager_override_permissions() {
        let (cpu, mut mem) = machine();
        // Domain 2 has no access; domain 1 is manager and ignores AP/XN.
        set_l1(&mut mem, 1, SECTION | SECTION_AP_RW_ALL | domain(2));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x0010_0000, Access::Read)),
            0x9 | (2 << 4)
        );
        set_l1(&mut mem, 2, SECTION | SECTION_APX | SECTION_XN | domain(1));
        assert_eq!(
            walk(&cpu, &mut mem, 0x0020_0000, Access::Write),
            Walk::Mapped(0)
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x0020_0000, Access::Execute),
            Walk::Mapped(0)
        );
    }

    #[test]
    fn access_permissions_distinguish_privilege_write_and_execute() {
        let (mut cpu, mut mem) = machine();
        set_l1(&mut mem, 1, SECTION | SECTION_AP_PRIV_RW);
        set_l1(&mut mem, 2, SECTION | SECTION_AP_RW_ALL | SECTION_APX);
        set_l1(&mut mem, 3, SECTION | SECTION_AP_RW_ALL | SECTION_XN);

        // Privileged: RW on a privileged-only section, RO when APX is set.
        assert!(matches!(
            walk(&cpu, &mut mem, 0x0010_0000, Access::Write),
            Walk::Mapped(_)
        ));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x0020_0000, Access::Write)),
            0xD
        );
        assert!(matches!(
            walk(&cpu, &mut mem, 0x0020_0000, Access::Read),
            Walk::Mapped(_)
        ));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x0030_0000, Access::Execute)),
            0xD
        );

        // User mode cannot touch the privileged-only section.
        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x0010_0000, Access::Read)),
            0xD
        );
        assert!(matches!(
            walk(&cpu, &mut mem, 0x0030_0000, Access::Write),
            Walk::Mapped(_)
        ));
    }

    #[test]
    fn xp_format_rejects_reserved_extended_small_page_descriptor() {
        let (cpu, mut mem) = machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);

        // L2 type 0b11 is reserved with SCTLR.XP=1. It must not be
        // interpreted as the legacy extended-small-page format.
        mem.write32(L2, 0x0004_0000 | (0b11 << 4) | 0b11).unwrap();
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Read)),
            0x7
        );
    }

    #[test]
    fn small_page_apx_makes_the_page_read_only() {
        let (cpu, mut mem) = machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);
        mem.write32(L2, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL | SMALL_APX)
            .unwrap();
        assert!(matches!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Read),
            Walk::Mapped(_)
        ));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Write)),
            0xF
        );
    }

    #[test]
    fn ttbcr_n_routes_low_addresses_to_ttbr0_and_the_rest_to_ttbr1() {
        let (mut cpu, mut mem) = machine();
        // N = 1: the lower 2 GiB use TTBR0 (a 8 KiB table at 0xC000), the rest TTBR1.
        cpu.cp15.write(true, 0, 2, 0, 2, 1).unwrap();
        cpu.cp15.write(true, 0, 2, 0, 0, 0xC000).unwrap();
        cpu.cp15.write(true, 0, 2, 0, 1, L1).unwrap();
        mem.write32(0xC000 + 4, SECTION | SECTION_AP_RW_ALL)
            .unwrap();
        set_l1(&mut mem, 0x801, 0x0010_0000 | SECTION | SECTION_AP_RW_ALL);
        assert_eq!(
            walk(&cpu, &mut mem, 0x0010_0008, Access::Read),
            Walk::Mapped(8)
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x8010_0008, Access::Read),
            Walk::Mapped(0x0010_0008)
        );
    }

    #[test]
    fn unprivileged_bus_accesses_recheck_user_permissions_on_cached_tlb_entries() {
        let (cpu, mut mem) = machine();
        let address = 0x0020_0100;
        set_l1(&mut mem, 2, SECTION | SECTION_AP_PRIV_RW);
        mem.write32(0x100, 0xCAFE_BABE).unwrap();
        mem.write8(0x104, 0x5A).unwrap();

        let mut tlb = TranslationLookasideBuffer::default();
        let mut bus = MmuBus::new(&mut mem, params(&cpu), &mut tlb);

        // The privileged access fills the TLB and succeeds.
        assert_eq!(bus.read32(address).unwrap(), 0xCAFE_BABE);

        // The cached descriptor must still be checked as User for translated accesses.
        assert!(matches!(
            bus.read32_unprivileged(address),
            Err(Error::InvalidAccess { addr }) if addr == address
        ));
        assert!(matches!(
            bus.read8_unprivileged(address + 4),
            Err(Error::InvalidAccess { addr }) if addr == address + 4
        ));
        assert!(matches!(
            bus.write32_unprivileged(address, 0x1122_3344),
            Err(Error::InvalidAccess { addr }) if addr == address
        ));
        assert!(matches!(
            bus.write8_unprivileged(address + 4, 0xAA),
            Err(Error::InvalidAccess { addr }) if addr == address + 4
        ));
        assert_eq!(mem.read32(0x100).unwrap(), 0xCAFE_BABE);
        assert_eq!(mem.read8(0x104).unwrap(), 0x5A);
    }

    #[test]
    fn a32_ldrt_ldrbt_strt_and_strbt_use_user_memory_permissions() {
        let (mut cpu, mut mem) = machine();
        let data_va = 0x0020_0100;

        // Code remains executable in privileged mode. Data is privileged RW only.
        set_l1(&mut mem, 0x401, SECTION | SECTION_AP_RW_ALL);
        set_l1(&mut mem, 0x002, SECTION | SECTION_AP_PRIV_RW);
        mem.write32(0x100, 0xCAFE_BABE).unwrap();
        mem.write8(0x104, 0x5A).unwrap();

        // LDR r1,[r0] ; LDRT r2,[r0],#4 ; LDRBT r3,[r0],#1 ;
        // STRT r4,[r0],#4 ; STRBT r5,[r0],#1.
        for (offset, instruction) in [
            (0, 0xE590_1000),
            (4, 0xE4B0_2004),
            (8, 0xE4F0_3001),
            (12, 0xE4A0_4004),
            (16, 0xE4E0_5001),
        ] {
            mem.write32(offset, instruction).unwrap();
        }

        cpu.regs[0] = data_va;
        cpu.regs[4] = 0x1122_3344;
        cpu.regs[5] = 0xAA;
        cpu.set_pc(0x4010_0000);

        // Ordinary privileged LDR succeeds on the privileged-only page.
        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[1], 0xCAFE_BABE);

        // The translation variants keep Supervisor mode but apply User AP checks.
        for pc in [0x4010_0004, 0x4010_0008, 0x4010_000C, 0x4010_0010] {
            cpu.set_pc(pc);
            assert!(matches!(
                cpu.step(&mut mem),
                Err(Error::InvalidAccess { addr }) if addr == data_va
            ));
            assert_eq!(cpu.regs[0], data_va, "failed access must not write back");
        }
        assert_eq!(cpu.cpsr.mode(), Psr::SUPERVISOR_MODE);
        assert_eq!(mem.read32(0x100).unwrap(), 0xCAFE_BABE);
        assert_eq!(mem.read8(0x104).unwrap(), 0x5A);
    }

    #[test]
    fn a32_unprivileged_transfers_succeed_with_user_permissions_and_write_back() {
        let (mut cpu, mut mem) = machine();
        let data_va = 0x0020_0100;

        set_l1(&mut mem, 0x401, SECTION | SECTION_AP_RW_ALL);
        set_l1(&mut mem, 0x002, SECTION | SECTION_AP_RW_ALL);
        mem.write32(0x100, 0xCAFE_BABE).unwrap();
        mem.write8(0x104, 0x5A).unwrap();

        // LDRT r1,[r0],#4 ; LDRBT r2,[r0],#1 ;
        // STRT r3,[r0],#4 ; STRBT r4,[r0],#1.
        for (offset, instruction) in [
            (0, 0xE4B0_1004),
            (4, 0xE4F0_2001),
            (8, 0xE4A0_3004),
            (12, 0xE4E0_4001),
        ] {
            mem.write32(offset, instruction).unwrap();
        }

        cpu.regs[0] = data_va;
        cpu.regs[3] = 0x1122_3344;
        cpu.regs[4] = 0xAA;
        cpu.set_pc(0x4010_0000);

        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[1], 0xCAFE_BABE);
        assert_eq!(cpu.regs[0], data_va + 4);

        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[2], 0x5A);
        assert_eq!(cpu.regs[0], data_va + 5);

        cpu.regs[0] = data_va;
        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[0], data_va + 4);
        assert_eq!(mem.read32(0x100).unwrap(), 0x1122_3344);

        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[0], data_va + 5);
        assert_eq!(mem.read8(0x104).unwrap(), 0xAA);
        assert_eq!(cpu.cpsr.mode(), Psr::SUPERVISOR_MODE);
    }

    #[test]
    fn cpu_runs_translated_code_and_data_accesses() {
        let (mut cpu, mut mem) = machine();
        // VA 0x4010_0000 -> PA 0 (code); VA 0x2000_0000 page -> PA 0x20000 (data).
        set_l1(&mut mem, 0x401, SECTION | SECTION_AP_RW_ALL);
        set_l1(&mut mem, 0x200, L2 | COARSE);
        mem.write32(L2, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL)
            .unwrap();
        mem.write32(0x2_0010, 0xCAFE_F00D).unwrap();
        // ldr r1,[r0,#0x10] ; str r1,[r0,#0x14]
        mem.write32(0, 0xE590_1010).unwrap();
        mem.write32(4, 0xE580_1014).unwrap();
        cpu.regs[0] = 0x2000_0000;
        cpu.set_pc(0x4010_0000);
        cpu.step(&mut mem).unwrap();
        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[1], 0xCAFE_F00D);
        assert_eq!(mem.read32(0x2_0014).unwrap(), 0xCAFE_F00D);
        assert_eq!(cpu.pc(), 0x4010_0008);
    }

    #[test]
    fn data_abort_latches_dfsr_and_dfar_and_reports_the_virtual_address() {
        let (mut cpu, mut mem) = machine();
        set_l1(&mut mem, 0x401, SECTION | SECTION_AP_RW_ALL);
        mem.write32(0, 0xE580_1000).unwrap(); // str r1,[r0]
        cpu.regs[0] = 0x7000_0010;
        cpu.set_pc(0x4010_0000);
        assert!(matches!(
            cpu.step(&mut mem),
            Err(Error::InvalidAccess { addr: 0x7000_0010 })
        ));
        assert_eq!(cpu.cp15.dfar(), 0x7000_0010);
        assert_eq!(cpu.cp15.dfsr(), 0x5 | (1 << 11));
    }

    #[test]
    fn execute_never_pages_cause_prefetch_aborts() {
        let (mut cpu, mut mem) = machine();
        set_l1(&mut mem, 0x401, SECTION | SECTION_AP_RW_ALL | SECTION_XN);
        cpu.set_pc(0x4010_0000);
        assert!(matches!(
            cpu.step(&mut mem),
            Err(Error::InvalidAccess { addr: 0x4010_0000 })
        ));
        assert_eq!(cpu.cp15.ifar(), 0x4010_0000);
        assert_eq!(cpu.cp15.ifsr(), 0xD);
    }

    #[test]
    fn accesses_straddling_a_page_boundary_translate_each_page() {
        let (cpu, mut mem) = machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);
        mem.write32(L2, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL)
            .unwrap();
        mem.write32(L2 + 4, 0x0003_0000 | SMALL | SMALL_AP_RW_ALL)
            .unwrap();
        mem.write8(0x2_0FFE, 0x11).unwrap();
        mem.write8(0x2_0FFF, 0x22).unwrap();
        mem.write8(0x3_0000, 0x33).unwrap();
        mem.write8(0x3_0001, 0x44).unwrap();
        let mut tlb = TranslationLookasideBuffer::default();
        let mut bus = MmuBus::new(&mut mem, params(&cpu), &mut tlb);
        assert_eq!(bus.read32(0x2000_0FFE).unwrap(), 0x4433_2211);
        bus.write32(0x2000_0FFE, 0xDDCC_BBAA).unwrap();
        assert_eq!(bus.read16(0x2000_0FFF).unwrap(), 0xCCBB);
        assert_eq!(mem.read8(0x3_0001).unwrap(), 0xDD);
        assert_eq!(mem.read8(0x2_0FFE).unwrap(), 0xAA);
    }

    #[test]
    fn exclusive_accesses_follow_the_physical_address_across_aliases() {
        let (mut cpu, mut mem) = machine();
        set_l1(&mut mem, 0x401, SECTION | SECTION_AP_RW_ALL);
        set_l1(&mut mem, 0x200, L2 | COARSE);
        // Two virtual pages alias the same physical page.
        mem.write32(L2, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL)
            .unwrap();
        mem.write32(L2 + 4, 0x0002_0000 | SMALL | SMALL_AP_RW_ALL)
            .unwrap();
        let program = [
            0xE190_1F9F, // ldrex r1,[r0]
            0xE580_3000, // str r3,[r0]   (store through the other alias)
            0xE180_2F91, // strex r2,r1,[r0]
        ];
        for (i, word) in program.iter().enumerate() {
            mem.write32(i as u32 * 4, *word).unwrap();
        }
        cpu.cp15.write(true, 0, 1, 0, 0, 1 | (1 << 23)).unwrap();

        // Undisturbed pair succeeds and the value lands at the physical address.
        cpu.regs[0] = 0x2000_0000;
        cpu.regs[1] = 0;
        cpu.set_pc(0x4010_0000);
        cpu.step(&mut mem).unwrap();
        cpu.regs[1] = 0xAAAA_0001;
        cpu.set_pc(0x4010_0008);
        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[2], 0);
        assert_eq!(mem.read32(0x2_0000).unwrap(), 0xAAAA_0001);

        // A store through the other virtual alias in between kills the reservation.
        cpu.regs[0] = 0x2000_0000;
        cpu.set_pc(0x4010_0000);
        cpu.step(&mut mem).unwrap();
        cpu.regs[0] = 0x2000_1004; // second alias, same 8-byte granule
        cpu.regs[3] = 0x55;
        cpu.set_pc(0x4010_0004);
        cpu.step(&mut mem).unwrap();
        cpu.regs[0] = 0x2000_0000;
        cpu.regs[1] = 0xBBBB_0002;
        cpu.set_pc(0x4010_0008);
        cpu.step(&mut mem).unwrap();
        assert_eq!(cpu.regs[2], 1);
        assert_eq!(mem.read32(0x2_0000).unwrap(), 0xAAAA_0001);
    }

    #[test]
    fn fcse_pid_remaps_low_virtual_addresses_before_tlb_lookup() {
        let (cpu, mut mem) = machine();
        let va = 0x0012_3456;
        let mva = 0x0212_3456;
        set_l1(
            &mut mem,
            mva >> 20,
            0x0050_0000 | SECTION | SECTION_AP_RW_ALL,
        );

        let mut params = params(&cpu);
        params.fcse_pid = 0x0200_0000;
        let mut tlb = TranslationLookasideBuffer::default();
        {
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert_eq!(mmu.map(va, Access::Read).unwrap(), 0x0052_3456);
        }
        assert_eq!(tlb.len(), 1);
        assert_eq!(
            tlb.normal_entries().next().unwrap().virtual_base,
            mva & 0xFFF0_0000
        );

        // A zero PID uses the unmodified VA and must not alias the process-1 entry.
        params.fcse_pid = 0;
        {
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert!(matches!(
                mmu.map(va, Access::Read),
                Err(Error::InvalidAccess { addr }) if addr == va
            ));
        }
        assert_eq!(tlb.len(), 1);
    }

    #[test]
    fn unified_tlb_keeps_a_section_mapping_until_mva_asid_invalidation() {
        let (cpu, mut mem) = machine();
        let va = 0x1230_4567;
        set_l1(&mut mem, 0x123, SECTION | SECTION_AP_RW_ALL);

        let mut tlb = TranslationLookasideBuffer::default();
        let params = params(&cpu);
        {
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert_eq!(mmu.map(va, Access::Read).unwrap(), 0x0000_4567);
        }
        assert_eq!(tlb.len(), 1);

        set_l1(&mut mem, 0x123, 0x0010_0000 | SECTION | SECTION_AP_RW_ALL);
        {
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert_eq!(mmu.map(va, Access::Read).unwrap(), 0x0000_4567);
        }

        // An MVA from anywhere inside the section invalidates the whole entry.
        tlb.maintain(TlbMaintenance::MvaAsid {
            mva: 0x123F_FFFF,
            asid: params.asid,
        });
        {
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert_eq!(mmu.map(va, Access::Read).unwrap(), 0x0010_4567);
        }
    }

    #[test]
    fn normal_tlb_uses_two_ways_per_region_set() {
        let (cpu, _) = machine();
        let params = params(&cpu);
        let mut tlb = TranslationLookasideBuffer::default();
        let make_entry = |virtual_base, physical_base| TlbEntry {
            virtual_base,
            physical_base,
            address_mask: 0xFFFF_F000,
            asid: 0,
            global: true,
            domain: 0,
            ap: [3; 4],
            subpage_shift: 0,
            legacy: false,
            sctlr_s: false,
            sctlr_r: false,
            apx: false,
            xn: false,
            section: false,
            memory_attributes: MemoryAttributes::strongly_ordered(),
        };

        // These three 4 KiB mappings have the same region-number modulo 32,
        // so they contend for the same two-way set.
        tlb.insert(make_entry(0x0000_1000, 0x0001_1000), false, 0);
        tlb.insert(make_entry(0x0002_1000, 0x0002_1000), false, 0);
        // A mapping in another set is not displaced by that set's conflict.
        tlb.insert(make_entry(0x0000_3000, 0x0003_3000), false, 0);
        assert_eq!(tlb.len(), 3);

        tlb.insert(make_entry(0x0004_1000, 0x0004_1000), false, 0);
        assert_eq!(tlb.len(), 3);

        assert!(tlb.lookup(&params, 0x0000_1000).is_none());
        assert_eq!(
            tlb.lookup(&params, 0x0002_1000).unwrap().physical_base,
            0x0002_1000
        );
        assert_eq!(
            tlb.lookup(&params, 0x0004_1000).unwrap().physical_base,
            0x0004_1000
        );
        assert_eq!(
            tlb.lookup(&params, 0x0000_3000).unwrap().physical_base,
            0x0003_3000
        );
    }

    #[test]
    fn asid_invalidation_preserves_global_entries_and_mva_only_ignores_asid() {
        let mut tlb = TranslationLookasideBuffer::default();
        let make_entry = |virtual_base, physical_base, asid, global| TlbEntry {
            virtual_base,
            physical_base,
            address_mask: 0xFFFF_F000,
            asid,
            global,
            domain: 0,
            ap: [3; 4],
            subpage_shift: 0,
            legacy: false,
            sctlr_s: false,
            sctlr_r: false,
            apx: false,
            xn: false,
            section: false,
            memory_attributes: MemoryAttributes::strongly_ordered(),
        };

        tlb.insert(make_entry(0x1000, 0xA000, 7, true), false, 0);
        tlb.insert(make_entry(0x2000, 0xB000, 7, false), false, 0);
        tlb.insert(make_entry(0x3000, 0xC000, 8, false), false, 0);

        tlb.maintain(TlbMaintenance::Asid { asid: 7 });
        assert_eq!(tlb.len(), 2);
        assert!(
            tlb.normal_entries()
                .any(|entry| entry.virtual_base == 0x1000 && entry.global)
        );
        assert!(
            tlb.normal_entries()
                .any(|entry| entry.virtual_base == 0x3000 && entry.asid == 8)
        );

        tlb.maintain(TlbMaintenance::MvaAsid {
            mva: 0x1000,
            asid: 0xFF,
        });
        assert_eq!(tlb.len(), 1);
        assert_eq!(tlb.normal_entries().next().unwrap().virtual_base, 0x3000);

        tlb.maintain(TlbMaintenance::MvaAllAsids { mva: 0x3004 });
        assert_eq!(tlb.normal_entries().count(), 0);
    }

    #[test]
    fn invalidate_all_clears_the_unified_tlb() {
        let mut tlb = TranslationLookasideBuffer::default();
        tlb.insert(
            TlbEntry {
                virtual_base: 0,
                physical_base: 0,
                address_mask: 0xFFFF_F000,
                asid: 0,
                global: false,
                domain: 0,
                ap: [3; 4],
                subpage_shift: 0,
                legacy: false,
                sctlr_s: false,
                sctlr_r: false,
                apx: false,
                xn: false,
                section: false,
                memory_attributes: MemoryAttributes::strongly_ordered(),
            },
            false,
            0,
        );
        tlb.maintain(TlbMaintenance::All);
        assert_eq!(tlb.len(), 0);
    }

    #[test]
    fn tlbi_all_preserves_lockdown_entries_but_mva_invalidations_remove_them() {
        let mut tlb = TranslationLookasideBuffer::default();
        let make_entry = |virtual_base, physical_base, asid, global| TlbEntry {
            virtual_base,
            physical_base,
            address_mask: 0xFFFF_F000,
            asid,
            global,
            domain: 0,
            ap: [3; 4],
            subpage_shift: 0,
            legacy: false,
            sctlr_s: false,
            sctlr_r: false,
            apx: false,
            xn: false,
            section: false,
            memory_attributes: MemoryAttributes::strongly_ordered(),
        };
        tlb.insert(make_entry(0x1000, 0xA000, 7, false), true, 2);
        tlb.insert(make_entry(0x2000, 0xB000, 7, false), false, 0);
        tlb.insert(make_entry(0x3000, 0xC000, 7, true), true, 3);

        tlb.maintain(TlbMaintenance::All);
        assert_eq!(tlb.len(), 2);
        assert!(tlb.lockdown_entries[2].is_some());
        assert!(tlb.lockdown_entries[3].is_some());

        tlb.maintain(TlbMaintenance::Asid { asid: 7 });
        assert_eq!(tlb.len(), 1);
        assert!(tlb.lockdown_entries[2].is_none());
        assert!(tlb.lockdown_entries[3].is_some());

        tlb.maintain(TlbMaintenance::MvaAllAsids { mva: 0x3004 });
        assert!(tlb.lockdown_entries[3].is_none());
        assert_eq!(tlb.len(), 0);
    }

    #[test]
    fn tlb_lockdown_register_routes_page_walk_fill_to_selected_slot() {
        let (cpu, mut mem) = machine();
        let va = 0x1230_4567;
        set_l1(&mut mem, 0x123, SECTION | SECTION_AP_RW_ALL);
        let mut tlb = TranslationLookasideBuffer::default();
        let mut params = params(&cpu);
        params.tlb_preserve = true;
        params.tlb_victim = 6;
        {
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert_eq!(mmu.map(va, Access::Read).unwrap(), 0x0000_4567);
        }
        assert_eq!(tlb.len(), 1);
        assert!(tlb.lockdown_entries[6].is_some());
        assert!(tlb.sets.iter().flatten().all(|entry| entry.is_none()));
    }

    #[test]
    fn guest_mcr_tlbi_invalidates_cached_translation_before_the_next_fetch() {
        let mut mem = FlatMemory::new(0, 0x20_0000);
        let mut cpu = Arm11Core::new();
        cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
        cpu.cp15.write(true, 0, 2, 0, 0, L1).unwrap();
        cpu.cp15.write(true, 0, 3, 0, 0, 0b01).unwrap();
        cpu.cp15.write(true, 0, 1, 0, 0, 1 | (1 << 23)).unwrap();

        let va = 0x1230_0000;
        set_l1(&mut mem, 0x123, SECTION | SECTION_AP_RW_ALL);
        mem.write32(0x0000_0000, 0xE1A0_0000).unwrap(); // nop
        mem.write32(0x0000_0004, 0xEE08_1F37).unwrap(); // mcr p15,0,r1,c8,c7,1
        mem.write32(0x0010_0004, 0xE3A0_0003).unwrap(); // Must not run before MCR.
        mem.write32(0x0010_0008, 0xE3A0_0002).unwrap(); // mov r0,#2
        mem.write32(0x0000_0008, 0xE3A0_0001).unwrap(); // Stale mapping would produce #1.

        cpu.regs[1] = va; // MVA with ASID 0.
        cpu.set_pc(va);
        cpu.step(&mut mem).unwrap(); // Fills the section translation.
        set_l1(&mut mem, 0x123, 0x0010_0000 | SECTION | SECTION_AP_RW_ALL);

        cpu.step(&mut mem).unwrap(); // Fetches old cached MCR and queues TLBI.
        assert_eq!(cpu.regs[0], 0, "the remapped instruction must not run yet");

        cpu.step(&mut mem).unwrap(); // Applies TLBI, then fetches from the new section base.
        assert_eq!(cpu.regs[0], 2);
    }

    fn legacy_machine() -> (Arm11Core, FlatMemory) {
        let (mut cpu, mem) = machine();
        // Enable the MMU with the legacy short-descriptor format (XP=0), S=R=0.
        cpu.cp15.write(true, 0, 1, 0, 0, 1).unwrap();
        (cpu, mem)
    }

    fn legacy_ap_fields(ap: [u32; 4]) -> u32 {
        (ap[0] << 4) | (ap[1] << 6) | (ap[2] << 8) | (ap[3] << 10)
    }

    #[test]
    fn legacy_small_page_uses_four_1kb_access_permission_subpages() {
        let (mut cpu, mut mem) = legacy_machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);
        let descriptor = 0x0002_0000 | SMALL | legacy_ap_fields([1, 2, 3, 0]);
        mem.write32(L2, descriptor).unwrap();

        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Write),
            Walk::Mapped(0x0002_0000)
        );
        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Read)),
            0xF
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0400, Access::Read),
            Walk::Mapped(0x0002_0400)
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0400, Access::Write)),
            0xF
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0800, Access::Write),
            Walk::Mapped(0x0002_0800)
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0C00, Access::Read)),
            0xF
        );
    }

    #[test]
    fn legacy_extended_small_page_uses_one_ap_field_for_the_full_4kb() {
        let (mut cpu, mut mem) = legacy_machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);

        // L2[1:0] = 0b11 is an ARMv6 extended-small-page descriptor
        // when used by a coarse table with SCTLR.XP clear.
        let descriptor = 0x0004_0000 | (0b10 << 4) | 0b11;
        mem.write32(L2, descriptor).unwrap();

        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Read),
            Walk::Mapped(0x0004_0000)
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0FFF, Access::Write),
            Walk::Mapped(0x0004_0FFF)
        );

        // AP=10 is privileged read/write and user read-only for the whole page.
        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0400, Access::Read),
            Walk::Mapped(0x0004_0400)
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0400, Access::Write)),
            0xF
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0FFF, Access::Read),
            Walk::Mapped(0x0004_0FFF)
        );
    }

    #[test]
    fn legacy_large_page_uses_four_16kb_access_permission_subpages() {
        let (mut cpu, mut mem) = legacy_machine();
        set_l1(&mut mem, 0x200, L2 | COARSE);
        let descriptor = 0x0003_0000 | 0b01 | legacy_ap_fields([3, 2, 1, 0]);
        for index in 0..16 {
            mem.write32(L2 + index * 4, descriptor).unwrap();
        }

        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Write),
            Walk::Mapped(0x0003_0000)
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_4000, Access::Read),
            Walk::Mapped(0x0003_4000)
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_4000, Access::Write)),
            0xF
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_8000, Access::Read)),
            0xF
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_C000, Access::Read)),
            0xF
        );
    }

    #[test]
    fn legacy_ap_zero_uses_sctlr_s_and_r_access_rules() {
        let (mut cpu, mut mem) = legacy_machine();
        set_l1(&mut mem, 0x200, SECTION);

        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Read)),
            0xD
        );

        cpu.cp15.write(true, 0, 1, 0, 0, 1 | (1 << 9)).unwrap();
        assert!(matches!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Read),
            Walk::Mapped(_)
        ));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Write)),
            0xD
        );
        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert!(matches!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Read),
            Walk::Mapped(_)
        ));

        cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
        cpu.cp15.write(true, 0, 1, 0, 0, 1 | (1 << 8)).unwrap();
        assert!(matches!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Read),
            Walk::Mapped(_)
        ));
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Write)),
            0xD
        );
        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Read)),
            0xD
        );

        cpu.switch_mode(Psr::SUPERVISOR_MODE).unwrap();
        cpu.cp15
            .write(true, 0, 1, 0, 0, 1 | (1 << 8) | (1 << 9))
            .unwrap();
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2000_0000, Access::Read)),
            0xD
        );
    }

    #[test]
    fn legacy_sctlr_sr_changes_only_affect_entries_after_tlb_invalidation() {
        let (mut cpu, mut mem) = legacy_machine();
        set_l1(&mut mem, 0x200, SECTION);
        let va = 0x2000_0000;
        let mut tlb = TranslationLookasideBuffer::default();

        // The initial AP=00, S=0, R=0 mapping denies all access, but is cached.
        {
            let params = params(&cpu);
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert!(mmu.map(va, Access::Read).is_err());
        }
        assert_eq!(tlb.len(), 1);

        // S=0, R=1 changes AP=00 to read-only for both privilege levels.
        // ARMv6 specifies that already-cached entries retain their old S/R interpretation.
        cpu.cp15.write(true, 0, 1, 0, 0, 1 | (1 << 9)).unwrap();
        {
            let params = params(&cpu);
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert!(mmu.map(va, Access::Read).is_err());
        }

        // After TLBIALL, the next page walk captures the updated S/R controls.
        tlb.maintain(TlbMaintenance::All);
        {
            let params = params(&cpu);
            let mut mmu = MmuBus::new(&mut mem, params, &mut tlb);
            assert_eq!(mmu.map(va, Access::Read).unwrap(), 0);
            assert!(mmu.map(va, Access::Write).is_err());
        }
    }

    #[test]
    fn legacy_section_uses_a_single_ap_field_for_the_entire_megabyte() {
        let (mut cpu, mut mem) = legacy_machine();
        set_l1(&mut mem, 0x200, SECTION | (0b10 << 10));
        assert_eq!(
            walk(&cpu, &mut mem, 0x2000_0000, Access::Read),
            Walk::Mapped(0)
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x200F_FFFF, Access::Read),
            Walk::Mapped(0x000F_FFFF)
        );
        assert_eq!(
            walk(&cpu, &mut mem, 0x2008_0000, Access::Write),
            Walk::Mapped(0x0008_0000)
        );

        // AP=10 is privileged read/write and user read-only.
        cpu.switch_mode(Psr::USER_MODE).unwrap();
        assert_eq!(
            walk(&cpu, &mut mem, 0x2008_0000, Access::Read),
            Walk::Mapped(0x0008_0000)
        );
        assert_eq!(
            status_of(walk(&cpu, &mut mem, 0x2008_0000, Access::Write)),
            0xD
        );
    }

    #[test]
    fn translated_fast_dispatch_matches_precise_steps_for_an_arm_block() {
        let program = [
            0xE3A0_0001, // MOV r0,#1
            0xE280_1002, // ADD r1,r0,#2
            0xE583_1000, // STR r1,[r3]
            0xE593_2000, // LDR r2,[r3]
            0xE282_2003, // ADD r2,r2,#3
        ];

        let (mut fast_cpu, mut fast_mem) = machine();
        set_l1(&mut fast_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        let (mut precise_cpu, mut precise_mem) = machine();
        set_l1(&mut precise_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        fast_cpu.regs[3] = 0x100;
        precise_cpu.regs[3] = 0x100;

        for (index, instruction) in program.into_iter().enumerate() {
            fast_mem.write32(index as u32 * 4, instruction).unwrap();
            precise_mem.write32(index as u32 * 4, instruction).unwrap();
        }

        for _ in 0..program.len() {
            assert_eq!(
                precise_cpu.step(&mut precise_mem).unwrap(),
                StepEvent::Executed
            );
        }

        let (executed, exit) = fast_cpu
            .run_fast(&mut fast_mem, program.len() as u64)
            .unwrap();

        assert_eq!(executed, program.len() as u64);
        assert_eq!(exit, FastRunExit::Budget);
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert_eq!(fast_cpu.pc(), precise_cpu.pc());
        assert_eq!(fast_mem.read32(0x100).unwrap(), 3);
        assert_eq!(precise_mem.read32(0x100).unwrap(), 3);
    }

    #[test]
    fn translated_fast_dispatch_uses_cached_block_halfword_and_multiply_decoders() {
        let program = [
            0xE8B0_000E, // LDMIA r0!, {r1-r3}
            0xE8A0_000E, // STMIA r0!, {r1-r3}
            0xE1D0_10B4, // LDRH r1, [r0, #4]
            0xE1C0_10B4, // STRH r1, [r0, #4]
            0xE1D0_20D1, // LDRSB r2, [r0, #1]
            0xE1D0_20F4, // LDRSH r2, [r0, #4]
            0xE003_0291, // MUL r3, r1, r2
            0xE023_4291, // MLA r3, r1, r2, r4
            0xE086_5291, // UMULL r5, r6, r1, r2
            0xE105_42A1, // SMLAxy r5, r1, r2, r4
        ];

        let (mut fast_cpu, mut fast_mem) = machine();
        set_l1(&mut fast_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        let (mut precise_cpu, mut precise_mem) = machine();
        set_l1(&mut precise_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));

        for offset in (0x400..0x500).step_by(4) {
            let value = (offset as u32).wrapping_mul(0x0102_0305) ^ 0x89AB_CDEF;
            fast_mem.write32(offset as u32, value).unwrap();
            precise_mem.write32(offset as u32, value).unwrap();
        }
        for cpu in [&mut fast_cpu, &mut precise_cpu] {
            cpu.regs[0] = 0x400;
            cpu.regs[4] = 0x55AA_33CC;
        }
        for (index, instruction) in program.iter().copied().enumerate() {
            fast_mem.write32(index as u32 * 4, instruction).unwrap();
            precise_mem.write32(index as u32 * 4, instruction).unwrap();
        }

        for _ in 0..program.len() {
            assert_eq!(
                precise_cpu.step(&mut precise_mem).unwrap(),
                StepEvent::Executed
            );
        }
        let (executed, exit) = fast_cpu
            .run_fast(&mut fast_mem, program.len() as u64)
            .unwrap();

        assert_eq!(executed, program.len() as u64);
        assert_eq!(exit, FastRunExit::Budget);
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert_eq!(fast_cpu.pc(), precise_cpu.pc());
        for address in (0x400..0x500).step_by(4) {
            assert_eq!(
                fast_mem.read32(address as u32).unwrap(),
                precise_mem.read32(address as u32).unwrap(),
                "memory at {address:#X}",
            );
        }
    }

    #[test]
    fn translated_fast_loop_executes_immutable_a32_blocks() {
        let program = [
            0xE3A0_0001, // MOV r0, #1
            0xE280_1002, // ADD r1, r0, #2
            0xE281_2003, // ADD r2, r1, #3
            0xEA00_0000, // B to the instruction after the branch
        ];

        let (mut fast_cpu, mut fast_memory) = machine();
        set_l1(&mut fast_memory, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        let (mut precise_cpu, mut precise_memory) = machine();
        set_l1(
            &mut precise_memory,
            0,
            SECTION | SECTION_AP_RW_ALL | (1 << 12),
        );

        for (index, instruction) in program.iter().copied().enumerate() {
            let address = index as u32 * 4;
            fast_memory.write32(address, instruction).unwrap();
            precise_memory.write32(address, instruction).unwrap();
        }
        fast_cpu.regs[PC] = 0;
        precise_cpu.regs[PC] = 0;

        let mut fast_bus = ImmutableCodeBus {
            memory: fast_memory,
            code_size: 0x100,
            backing_id: 0xA11,
        };
        let (executed, exit) = fast_cpu
            .run_fast(&mut fast_bus, program.len() as u64)
            .unwrap();
        assert_eq!(executed, program.len() as u64);
        assert_eq!(exit, FastRunExit::Budget);
        let block_stats = fast_cpu.block_cache_stats();
        assert_eq!(block_stats.compiled_blocks, 1);
        assert_eq!(block_stats.compiled_instructions, program.len() as u64);

        for _ in 0..program.len() {
            assert_eq!(
                precise_cpu.step(&mut precise_memory).unwrap(),
                StepEvent::Executed
            );
        }
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert!(fast_cpu.pc() > 0);
    }

    #[test]
    fn translated_fast_dispatch_matches_precise_steps_for_a_thumb_block() {
        let program = [0x2007, 0x2105, 0x3002];

        let (mut fast_cpu, mut fast_mem) = machine();
        set_l1(&mut fast_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        fast_cpu.cpsr.set_thumb(true);
        let (mut precise_cpu, mut precise_mem) = machine();
        set_l1(&mut precise_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        precise_cpu.cpsr.set_thumb(true);

        for (index, instruction) in program.into_iter().enumerate() {
            fast_mem.write16(index as u32 * 2, instruction).unwrap();
            precise_mem.write16(index as u32 * 2, instruction).unwrap();
        }

        for _ in 0..program.len() {
            assert_eq!(
                precise_cpu.step(&mut precise_mem).unwrap(),
                StepEvent::Executed
            );
        }

        let (executed, exit) = fast_cpu
            .run_fast(&mut fast_mem, program.len() as u64)
            .unwrap();

        assert_eq!(executed, program.len() as u64);
        assert_eq!(exit, FastRunExit::Budget);
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert_eq!(fast_cpu.pc(), precise_cpu.pc());
        assert_eq!((fast_cpu.regs[0], fast_cpu.regs[1]), (9, 5));
    }

    #[test]
    fn translated_fast_dispatch_returns_at_svc_for_precise_service_dispatch() {
        let program = [0xE3A0_0001, 0xEF00_0123];

        let (mut fast_cpu, mut fast_mem) = machine();
        set_l1(&mut fast_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        let (mut precise_cpu, mut precise_mem) = machine();
        set_l1(&mut precise_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));

        for (index, instruction) in program.into_iter().enumerate() {
            fast_mem.write32(index as u32 * 4, instruction).unwrap();
            precise_mem.write32(index as u32 * 4, instruction).unwrap();
        }

        assert_eq!(
            precise_cpu.step(&mut precise_mem).unwrap(),
            StepEvent::Executed
        );
        assert_eq!(
            precise_cpu.step(&mut precise_mem).unwrap(),
            StepEvent::Svc(0x123)
        );

        let (executed, exit) = fast_cpu.run_fast(&mut fast_mem, 8).unwrap();

        assert_eq!(executed, 1);
        assert_eq!(exit, FastRunExit::Event(StepEvent::Svc(0x123)));
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert_eq!(fast_cpu.pc(), precise_cpu.pc());
    }

    #[test]
    fn translated_fast_dispatch_returns_before_cp15_instructions() {
        let program = [0xE3A0_0001, 0xEE01_1F30]; // MOV r0,#1; MCR p15 ACTLR.

        let (mut fast_cpu, mut fast_mem) = machine();
        set_l1(&mut fast_mem, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        for (index, instruction) in program.into_iter().enumerate() {
            fast_mem.write32(index as u32 * 4, instruction).unwrap();
        }
        fast_cpu.regs[1] = 1 << 5;

        let (executed, exit) = fast_cpu.run_fast(&mut fast_mem, 8).unwrap();

        assert_eq!(executed, 1);
        assert_eq!(exit, FastRunExit::NeedsPreciseStep);
        assert_eq!(fast_cpu.pc(), 4);
        // The caller executes the CP15 instruction on the precise path.
        assert_eq!(fast_cpu.step(&mut fast_mem).unwrap(), StepEvent::Executed);
        assert!(fast_cpu.cp15.smp_mode_enabled());
    }

    #[test]
    fn hot_tlb_entry_is_invalidated_after_tlb_maintenance() {
        let (cpu, mut memory) = machine();
        set_l1(&mut memory, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
        let mapped = entry(&cpu, &mut memory, 0x100);

        let mut tlb = TranslationLookasideBuffer::default();
        tlb.insert(mapped, false, 0);
        let mut bus = MmuBus::new(&mut memory, params(&cpu), &mut tlb);

        assert_eq!(bus.lookup_entry(0x100), Some(mapped));
        assert_eq!(bus.last_entry, Some(mapped));
        assert_eq!(bus.tlb_generation, bus.tlb.generation);

        bus.tlb.maintain(TlbMaintenance::All);

        assert!(bus.lookup_entry(0x100).is_none());
        assert!(bus.last_entry.is_none());
        assert_eq!(bus.tlb_generation, bus.tlb.generation);
    }

    #[test]
    fn translated_thumb_block_probe_does_not_latch_a_future_page_fault() {
        let (mut cpu, mut memory) = machine();
        // The test is about speculative translation of the *next* page, not
        // AP/XN policy. Domain 1 is already configured as manager by machine(),
        // so the current instruction is unambiguously executable.
        set_l1(&mut memory, 0, L2 | COARSE | domain(1));
        memory
            .write32(L2, SMALL | SMALL_AP_RW_ALL | (1 << 6))
            .expect("map the final guest page as executable normal memory");
        Bus::write16(&mut memory, 0x0FFE, 0x2001).unwrap(); // MOVS r0, #1
        assert_eq!(
            walk(&cpu, &mut memory, 0x0FFE, Access::Execute),
            Walk::Mapped(0x0FFE)
        );
        assert!(matches!(
            walk(&cpu, &mut memory, 0x1000, Access::Execute),
            Walk::Fault(_)
        ));

        cpu.regs[15] = 0x0FFE;
        cpu.cpsr.set_thumb(true);
        let mut bus = ImmutableCodeBus {
            memory,
            code_size: 0x1000,
            backing_id: 0x0054_4855_4D42,
        };

        // The compiler probes 0x1000 while constructing a block, but that
        // unmapped next page must not fault until execution reaches it.
        let (executed, exit) = cpu.run_fast(&mut bus, 1).unwrap();
        assert_eq!(executed, 1);
        assert_eq!(exit, FastRunExit::Budget);
        assert_eq!(cpu.regs[0], 1);
        assert_eq!(cpu.pc(), 0x1000);
        assert!(!cpu.fault_latched);
        assert!(!cpu.prefetch_fault);

        let next = cpu.run_fast(&mut bus, 1);
        assert!(next.is_err());
        assert!(cpu.fault_latched);
        assert!(cpu.prefetch_fault);
    }

    #[test]
    fn translated_thumb_fast_loop_reuses_immutable_code_blocks() {
        const PROGRAM: [u16; 4] = [
            0x2001, // MOVS r0, #1
            0x3001, // ADDS r0, #1
            0x2880, // CMP r0, #0x80
            0xE7FB, // Branch back to the first instruction
        ];

        fn prepared_machine(program: &[u16]) -> (Arm11Core, ImmutableCodeBus) {
            let (mut cpu, mut memory) = machine();
            set_l1(&mut memory, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
            for (index, instruction) in program.iter().copied().enumerate() {
                Bus::write16(&mut memory, (index as u32) * 2, instruction).unwrap();
            }
            cpu.regs[15] = 0;
            cpu.cpsr.set_thumb(true);
            let code_size = (program.len() * 2) as u32;
            (
                cpu,
                ImmutableCodeBus {
                    memory,
                    code_size,
                    backing_id: 0x0054_4855_4D42,
                },
            )
        }

        let (mut precise_cpu, mut precise_bus) = prepared_machine(&PROGRAM);
        let (mut fast_cpu, mut fast_bus) = prepared_machine(&PROGRAM);

        for _ in 0..32 {
            assert_eq!(
                precise_cpu.step(&mut precise_bus).unwrap(),
                StepEvent::Executed
            );
        }

        let (executed, exit) = fast_cpu.run_fast(&mut fast_bus, 32).unwrap();
        assert_eq!(executed, 32);
        assert_eq!(exit, FastRunExit::Budget);
        assert_eq!(fast_cpu.regs, precise_cpu.regs);
        assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
        assert_eq!(fast_cpu.pc(), precise_cpu.pc());

        let stats = fast_cpu.thumb_block_cache_stats();
        assert_eq!(stats.compiled_blocks, 1);
        assert_eq!(stats.compiled_instructions, 3);
        assert!(stats.hits > 0);
    }

    /// Compares precise single-step execution with the translated batch loop.
    /// Run with:
    /// cargo test --release -p aceris-core --lib translated_fast_dispatch_throughput -- --ignored --nocapture
    /// ACERIS_MMU_PROBE_INSTRUCTIONS and ACERIS_MMU_PROBE_ROUNDS tune the run.
    #[test]
    #[ignore = "host MMU dispatch performance probe"]
    fn translated_fast_dispatch_throughput() {
        const PROGRAM: [u32; 7] = [
            0xE3A0_0000, // mov r0, #0
            0xE280_0001, // loop: add r0, r0, #1
            0xE50D_0004, // str r0, [sp, #-4]
            0xE51D_2004, // ldr r2, [sp, #-4]
            0xE082_3000, // add r3, r2, r0
            0xE350_0000, // cmp r0, #0
            0xEAFF_FFF9, // b loop
        ];

        let instruction_count = std::env::var("ACERIS_MMU_PROBE_INSTRUCTIONS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(1_000_000)
            .max(1);
        let rounds = std::env::var("ACERIS_MMU_PROBE_ROUNDS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(3)
            .max(1);

        fn prepared_machine(program: &[u32]) -> (Arm11Core, FlatMemory) {
            let (mut cpu, mut memory) = machine();
            set_l1(&mut memory, 0, SECTION | SECTION_AP_RW_ALL | (1 << 12));
            cpu.regs[SP] = 0x2000;
            for (index, instruction) in program.iter().copied().enumerate() {
                memory
                    .write32(index as u32 * ARM_INSTRUCTION_SIZE, instruction)
                    .unwrap();
            }
            assert!(cpu.cp15.mmu_enabled());
            (cpu, memory)
        }

        for round in 0..rounds {
            let (mut precise_cpu, mut precise_memory) = prepared_machine(&PROGRAM);
            let precise_start = std::time::Instant::now();
            for _ in 0..instruction_count {
                assert_eq!(
                    precise_cpu.step(&mut precise_memory).unwrap(),
                    StepEvent::Executed
                );
            }
            let precise_seconds = precise_start.elapsed().as_secs_f64();

            let (mut fast_cpu, mut fast_memory) = prepared_machine(&PROGRAM);
            let fast_start = std::time::Instant::now();
            let (executed, exit) = fast_cpu
                .run_fast(&mut fast_memory, instruction_count)
                .unwrap();
            let fast_seconds = fast_start.elapsed().as_secs_f64();

            assert_eq!(executed, instruction_count);
            assert_eq!(exit, FastRunExit::Budget);
            assert_eq!(fast_cpu.regs, precise_cpu.regs);
            assert_eq!(fast_cpu.cpsr, precise_cpu.cpsr);
            assert_eq!(fast_cpu.pc(), precise_cpu.pc());
            assert_eq!(
                fast_memory.read32(0x1FFC).unwrap(),
                precise_memory.read32(0x1FFC).unwrap()
            );

            let precise_rate = instruction_count as f64 / precise_seconds / 1e6;
            let fast_rate = instruction_count as f64 / fast_seconds / 1e6;
            println!(
                "MMU batch round {}/{}: precise {:.2} M guest instr/s ({:.3}s), batched {:.2} M guest instr/s ({:.3}s), speedup {:.2}x",
                round + 1,
                rounds,
                precise_rate,
                precise_seconds,
                fast_rate,
                fast_seconds,
                precise_seconds / fast_seconds
            );
        }
    }
}

#[cfg(test)]
mod save_state_tests {
    use super::tests::{SECTION, SECTION_AP_RW_ALL, SECTION_XN, domain, machine, params, set_l1};
    use super::*;
    use crate::cpu::state::{StateReader, StateWriter};

    #[test]
    fn tlb_snapshot_round_trips_cached_and_lockdown_entries() {
        let entry = TlbEntry {
            virtual_base: 0x1230_0000,
            physical_base: 0x2230_0000,
            address_mask: 0xFFF0_0000,
            asid: 7,
            global: false,
            domain: 3,
            ap: [3, 2, 1, 0],
            subpage_shift: 0,
            legacy: false,
            sctlr_s: false,
            sctlr_r: false,
            apx: true,
            xn: false,
            section: true,
            memory_attributes: MemoryAttributes {
                memory_type: MemoryType::Normal,
                shareable: true,
                inner: 1,
                outer: 2,
            },
        };
        let mut tlb = TranslationLookasideBuffer::default();
        tlb.insert(entry, false, 0);
        tlb.insert(
            TlbEntry {
                virtual_base: 0x4567_0000,
                physical_base: 0x5567_0000,
                address_mask: 0xFFFF_0000,
                ..entry
            },
            true,
            5,
        );

        let mut writer = StateWriter::with_capacity(4096).unwrap();
        tlb.write_save_state(&mut writer).unwrap();
        let encoded = writer.into_bytes();

        let mut reader = StateReader::new(&encoded);
        let restored = TranslationLookasideBuffer::read_save_state(&mut reader).unwrap();
        reader.finish().unwrap();

        let mut restored_writer = StateWriter::with_capacity(4096).unwrap();
        restored.write_save_state(&mut restored_writer).unwrap();
        assert_eq!(restored_writer.into_bytes(), encoded);
    }
    #[test]
    fn speculative_instruction_fetch_does_not_latch_a_future_execute_fault() {
        let (cpu, mut memory) = machine();
        set_l1(
            &mut memory,
            0,
            SECTION | SECTION_AP_RW_ALL | domain(0) | SECTION_XN,
        );
        let mut tlb = TranslationLookasideBuffer::default();
        let mut bus = MmuBus::new(&mut memory, params(&cpu), &mut tlb);

        // The XN section must fail an instruction fetch, but that failure is
        // only architectural when the guest actually reaches this instruction.
        assert_eq!(bus.fetch32_speculative(0), None);
        assert_eq!(bus.fault, None);
        assert!(bus.fetch32(0).is_err());
        assert!(bus.fault.is_some());
    }
}
