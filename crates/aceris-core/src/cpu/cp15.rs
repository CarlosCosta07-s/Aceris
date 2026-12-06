//! CP15 system control coprocessor state for the ARM11 core.
//!
//! CP15 owns system-control state and queues TLB-maintenance operations for the
//! ARMv6 MMU. ARMv6 c7 ordering operations are dispatched to the memory bus;
//! deferred write-buffer and instruction-cache backends provide their effects.

/// TLB maintenance requested by a privileged MCR to CP15 c8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TlbMaintenance {
    All,
    MvaAsid { mva: u32, asid: u8 },
    Asid { asid: u8 },
    MvaAllAsids { mva: u32 },
}

/// Why a CP15 access could not complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cp15Fault {
    /// The access is not permitted (privilege) or the register is read-only/write-only.
    Undefined,
    /// A register this core does not model yet.
    Unsupported,
}

/// Main ID register value reported by the core (ARM11 MPCore family).
pub const MIDR: u32 = 0x410F_B024;
/// ARM11 MPCore Processor Feature Register 0 (CP15 c0,c1,0).
pub const PFR0_MP11: u32 = 0x0000_0111;
/// ARM11 MPCore Processor Feature Register 1 (CP15 c0,c1,1).
pub const PFR1_MP11: u32 = 0x0000_0001;
/// ARM11 MPCore Debug Feature Register 0 (CP15 c0,c1,2).
pub const DFR0_MP11: u32 = 0x0000_0002;
/// ARM11 MPCore Memory Model Feature Registers (CP15 c0,c1,4..7).
pub const MMFR0_MP11: u32 = 0x0110_0103;
pub const MMFR1_MP11: u32 = 0x1002_0302;
pub const MMFR2_MP11: u32 = 0x0122_2000;
pub const MMFR3_MP11: u32 = 0x0000_0000;
/// ARM11 MPCore Instruction Set Attribute Registers (CP15 c0,c2,0..4).
pub const ISAR0_MP11: u32 = 0x0010_0011;
pub const ISAR1_MP11: u32 = 0x1200_2111;
pub const ISAR2_MP11: u32 = 0x1122_1011;
pub const ISAR3_MP11: u32 = 0x0110_2131;
pub const ISAR4_MP11: u32 = 0x0000_0141;

/// MP11 cache type: separate 16 KiB, four-way, 8-word-line I/D caches.
pub const CTR_MP11: u32 = 0x1D15_2152;
/// MP11 unified TLB type: zero instruction-lockable and eight data/unified lockable entries.
pub const TLBTR_MP11: u32 = 0x0000_0800;

const SCTLR_RESET: u32 = 0x0005_0078;
/// Writable SCTLR bits modeled here: M, A, C, Z, I, V, RR, S/R, U, EE, XP and TRE.
/// ARM11 MPCore DDI 0360F marks bit 10 Reserved/SBZ; do not apply the later
/// ARMv7 Multiprocessing Extensions SWP/SWPB enable-bit semantics here.
const SCTLR_WRITABLE: u32 = 0x10C0_FB07;
const SCTLR_M: u32 = 1;
const SCTLR_XP: u32 = 1 << 23;
const SCTLR_TRE: u32 = 1 << 28;
const ACTLR_SMP: u32 = 1 << 5;
const FSR_WRITE_NOT_READ: u32 = 1 << 11;
const SCTLR_V: u32 = 1 << 13;
const SCTLR_EE: u32 = 1 << 15;
const CPACR_WRITABLE: u32 = 0x00F0_0000;
const TLB_LOCKDOWN_WRITABLE: u32 = 0x9C00_0000;
const PRIMARY_REMAP_WRITABLE: u32 = 0x000F_CFFF;
const NORMAL_REMAP_WRITABLE: u32 = 0xCFFF_CFFF;
const PRIMARY_REMAP_RESET: u32 = 0x0009_8AA4;
const NORMAL_REMAP_RESET: u32 = 0x44E0_48E0;
const FCSE_PID_WRITABLE: u32 = 0xFE00_0000;

/// CP15 register file of one core.
#[derive(Clone, Debug)]
pub struct Cp15 {
    core_id: u32,
    sctlr: u32,
    actlr: u32,
    cpacr: u32,
    ttbr0: u32,
    ttbr1: u32,
    ttbcr: u32,
    dacr: u32,
    dfsr: u32,
    ifsr: u32,
    dfar: u32,
    ifar: u32,
    fcse_pid: u32,
    context_id: u32,
    tpidrurw: u32,
    tpidruro: u32,
    tpidrprw: u32,
    pending_tlb_maintenance: Option<TlbMaintenance>,
    tlb_lockdown: u32,
    primary_remap: u32,
    normal_remap: u32,
    pa_register: u32,
}

impl Default for Cp15 {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Cp15 {
    pub fn new(core_id: u32) -> Self {
        Self {
            core_id: core_id & 0xF,
            sctlr: SCTLR_RESET,
            actlr: 0,
            cpacr: 0,
            ttbr0: 0,
            ttbr1: 0,
            ttbcr: 0,
            dacr: 0,
            dfsr: 0,
            ifsr: 0,
            dfar: 0,
            ifar: 0,
            fcse_pid: 0,
            context_id: 0,
            tpidrurw: 0,
            tpidruro: 0,
            tpidrprw: 0,
            pending_tlb_maintenance: None,
            tlb_lockdown: 0,
            primary_remap: PRIMARY_REMAP_RESET,
            normal_remap: NORMAL_REMAP_RESET,
            pa_register: 0,
        }
    }

    pub(super) fn write_save_state(
        &self,
        writer: &mut super::state::StateWriter,
    ) -> std::result::Result<(), super::state::CpuStateError> {
        for value in [
            self.core_id,
            self.sctlr,
            self.actlr,
            self.cpacr,
            self.ttbr0,
            self.ttbr1,
            self.ttbcr,
            self.dacr,
            self.dfsr,
            self.ifsr,
            self.dfar,
            self.ifar,
            self.fcse_pid,
            self.context_id,
            self.tpidrurw,
            self.tpidruro,
            self.tpidrprw,
            self.tlb_lockdown,
            self.primary_remap,
            self.normal_remap,
            self.pa_register,
        ] {
            writer.write_u32(value)?;
        }
        match self.pending_tlb_maintenance {
            None => writer.write_u8(0)?,
            Some(TlbMaintenance::All) => writer.write_u8(1)?,
            Some(TlbMaintenance::MvaAsid { mva, asid }) => {
                writer.write_u8(2)?;
                writer.write_u32(mva)?;
                writer.write_u8(asid)?;
            }
            Some(TlbMaintenance::Asid { asid }) => {
                writer.write_u8(3)?;
                writer.write_u8(asid)?;
            }
            Some(TlbMaintenance::MvaAllAsids { mva }) => {
                writer.write_u8(4)?;
                writer.write_u32(mva)?;
            }
        }
        Ok(())
    }

    pub(super) fn read_save_state(
        reader: &mut super::state::StateReader<'_>,
    ) -> std::result::Result<Self, super::state::CpuStateError> {
        use super::state::CpuStateError;

        let mut values = [0u32; 21];
        for value in &mut values {
            *value = reader.read_u32()?;
        }
        if values[0] > 15 {
            return Err(CpuStateError::InvalidCp15CoreId(values[0]));
        }
        if values[6] & !7 != 0 {
            return Err(CpuStateError::InvalidTtbcr(values[6]));
        }
        let pending_tlb_maintenance = match reader.read_u8()? {
            0 => None,
            1 => Some(TlbMaintenance::All),
            2 => {
                let mva = reader.read_u32()?;
                let asid = reader.read_u8()?;
                if mva & 0xFFF != 0 {
                    return Err(CpuStateError::InvalidTlbEntry);
                }
                Some(TlbMaintenance::MvaAsid { mva, asid })
            }
            3 => Some(TlbMaintenance::Asid {
                asid: reader.read_u8()?,
            }),
            4 => {
                let mva = reader.read_u32()?;
                if mva & 0xFFF != 0 {
                    return Err(CpuStateError::InvalidTlbEntry);
                }
                Some(TlbMaintenance::MvaAllAsids { mva })
            }
            _ => return Err(CpuStateError::InvalidTlbEntry),
        };

        Ok(Self {
            core_id: values[0],
            sctlr: values[1],
            actlr: values[2],
            cpacr: values[3],
            ttbr0: values[4],
            ttbr1: values[5],
            ttbcr: values[6],
            dacr: values[7],
            dfsr: values[8],
            ifsr: values[9],
            dfar: values[10],
            ifar: values[11],
            fcse_pid: values[12],
            context_id: values[13],
            tpidrurw: values[14],
            tpidruro: values[15],
            tpidrprw: values[16],
            tlb_lockdown: values[17],
            primary_remap: values[18],
            normal_remap: values[19],
            pa_register: values[20],
            pending_tlb_maintenance,
        })
    }

    /// Raw system control register.
    pub fn sctlr(&self) -> u32 {
        self.sctlr
    }

    /// ARM11 MPCore ACTLR.SMP (bit 5): this CPU participates in the SMP domain.
    pub fn smp_mode_enabled(&self) -> bool {
        self.actlr & ACTLR_SMP != 0
    }

    /// Logical MPCore CPU number represented by this CP15 register bank.
    pub fn core_id(&self) -> u32 {
        self.core_id
    }

    /// SCTLR.M: address translation is enabled.
    pub fn mmu_enabled(&self) -> bool {
        self.sctlr & SCTLR_M != 0
    }

    /// SCTLR.U or SCTLR.A: ARMv6 multiword accesses check word alignment.
    pub(super) fn alignment_fault_enabled(&self) -> bool {
        self.sctlr & ((1 << 22) | (1 << 1)) != 0
    }

    /// SCTLR.TRE: memory-region remapping is enabled.
    pub fn memory_region_remap_enabled(&self) -> bool {
        self.sctlr & SCTLR_TRE != 0
    }

    /// CP15 c10,c2,0 — Primary Region Remap Register (PRRR).
    pub fn primary_memory_remap(&self) -> u32 {
        self.primary_remap
    }

    /// CP15 c10,c2,1 — Normal Memory Remap Register (NMRR).
    pub fn normal_memory_remap(&self) -> u32 {
        self.normal_remap
    }

    /// Stores the result of a privileged CP15 VA-to-PA operation in PAR.
    pub(super) fn set_pa_register(&mut self, value: u32) {
        self.pa_register = value;
    }

    /// SCTLR.XP: ARMv6 page-table format (AP[1:0] plus APX/XN, no subpages).
    pub fn extended_page_tables(&self) -> bool {
        self.sctlr & SCTLR_XP != 0
    }

    /// Legacy SCTLR.S control for AP=00 section/page descriptors.
    pub(super) fn legacy_sctlr_s(&self) -> bool {
        self.sctlr & (1 << 8) != 0
    }

    /// Legacy SCTLR.R control for AP=00 section/page descriptors.
    pub(super) fn legacy_sctlr_r(&self) -> bool {
        self.sctlr & (1 << 9) != 0
    }

    pub fn ttbr0(&self) -> u32 {
        self.ttbr0
    }

    pub fn ttbr1(&self) -> u32 {
        self.ttbr1
    }

    /// TTBCR.N: the number of top address bits routed to TTBR0 (0-7).
    pub fn ttbcr_n(&self) -> u32 {
        self.ttbcr & 7
    }

    pub fn dacr(&self) -> u32 {
        self.dacr
    }

    /// ASID from CONTEXTIDR[7:0], used for non-global TLB entries.
    pub(super) fn asid(&self) -> u8 {
        self.context_id as u8
    }

    /// FCSE PID bits [31:25]; zero maps low virtual addresses unchanged.
    pub(super) fn fcse_pid(&self) -> u32 {
        self.fcse_pid
    }

    /// CP15 c10, c0, 0 controls the TLB's eight lockdown slots.
    pub(super) fn tlb_preserve(&self) -> bool {
        self.tlb_lockdown & (1 << 31) != 0
    }

    pub(super) fn tlb_victim(&self) -> usize {
        ((self.tlb_lockdown >> 26) & 7) as usize
    }

    /// Takes the pending maintenance command after the issuing instruction.
    pub(super) fn has_pending_tlb_maintenance(&self) -> bool {
        self.pending_tlb_maintenance.is_some()
    }

    pub(super) fn take_tlb_maintenance(&mut self) -> Option<TlbMaintenance> {
        self.pending_tlb_maintenance.take()
    }

    pub fn dfsr(&self) -> u32 {
        self.dfsr
    }

    pub fn dfar(&self) -> u32 {
        self.dfar
    }

    pub fn ifsr(&self) -> u32 {
        self.ifsr
    }

    pub fn ifar(&self) -> u32 {
        self.ifar
    }

    /// Records a data-abort cause the way the hardware latches DFSR/DFAR.
    pub(super) fn latch_data_fault(&mut self, status: u32, address: u32, write: bool) {
        self.dfsr = status | if write { FSR_WRITE_NOT_READ } else { 0 };
        self.dfar = address;
    }

    /// Records a prefetch-abort cause (IFSR/IFAR).
    pub(super) fn latch_prefetch_fault(&mut self, status: u32, address: u32) {
        self.ifsr = status;
        self.ifar = address;
    }

    /// SCTLR.V: exceptions use the high vector base 0xFFFF0000.
    pub fn high_vectors(&self) -> bool {
        self.sctlr & SCTLR_V != 0
    }

    /// SCTLR.EE: exceptions are taken with big-endian data.
    pub fn exception_big_endian(&self) -> bool {
        self.sctlr & SCTLR_EE != 0
    }

    /// Whether CPACR grants full access to both cp10 and cp11 (VFP).
    pub fn vfp_access_enabled(&self) -> bool {
        (self.cpacr >> 20) & 0xF == 0xF
    }

    /// Grants full cp10/cp11 access, as a kernel does before running VFP code.
    pub fn grant_vfp_access(&mut self) {
        self.cpacr |= CPACR_WRITABLE;
    }

    pub fn tpidruro(&self) -> u32 {
        self.tpidruro
    }

    /// Sets SCTLR.U (bit 22): ARMv6 unaligned access support, as the 3DS kernel
    /// enables it for user processes. Word LDRD/STRD then need only 4-byte alignment.
    pub fn enable_unaligned_access(&mut self) {
        self.sctlr |= 1 << 22;
    }

    /// Sets the user read-only thread ID, as the kernel does on context switch.
    pub fn set_tpidruro(&mut self, value: u32) {
        self.tpidruro = value;
    }

    pub fn tpidrurw(&self) -> u32 {
        self.tpidrurw
    }

    pub(super) fn read(
        &self,
        privileged: bool,
        opc1: u32,
        crn: u32,
        crm: u32,
        opc2: u32,
    ) -> Result<u32, Cp15Fault> {
        if opc1 != 0 {
            return Err(Cp15Fault::Unsupported);
        }
        let user_ok = matches!((crn, crm, opc2), (13, 0, 2 | 3));
        if !privileged && !user_ok {
            return Err(Cp15Fault::Undefined);
        }
        Ok(match (crn, crm, opc2) {
            (0, 0, 0) => MIDR,
            (0, 0, 1) => CTR_MP11,
            (0, 0, 3) => TLBTR_MP11,
            (0, 0, 5) => 0x8000_0000 | self.core_id,
            (0, 1, 0) => PFR0_MP11,
            (0, 1, 1) => PFR1_MP11,
            (0, 1, 2) => DFR0_MP11,
            (0, 1, 4) => MMFR0_MP11,
            (0, 1, 5) => MMFR1_MP11,
            (0, 1, 6) => MMFR2_MP11,
            (0, 1, 7) => MMFR3_MP11,
            (0, 2, 0) => ISAR0_MP11,
            (0, 2, 1) => ISAR1_MP11,
            (0, 2, 2) => ISAR2_MP11,
            (0, 2, 3) => ISAR3_MP11,
            (0, 2, 4) => ISAR4_MP11,
            (1, 0, 0) => self.sctlr,
            (1, 0, 1) => self.actlr,
            (1, 0, 2) => self.cpacr,
            (2, 0, 0) => self.ttbr0,
            (2, 0, 1) => self.ttbr1,
            (2, 0, 2) => self.ttbcr,
            (3, 0, 0) => self.dacr,
            (5, 0, 0) => self.dfsr,
            (5, 0, 1) => self.ifsr,
            (6, 0, 0) => self.dfar,
            (6, 0, 2) => self.ifar,
            (7, 4, 0) => self.pa_register,
            (10, 0, 0) => self.tlb_lockdown,
            (10, 2, 0) => self.primary_remap,
            (10, 2, 1) => self.normal_remap,
            (13, 0, 0) => self.fcse_pid,
            (13, 0, 1) => self.context_id,
            (13, 0, 2) => self.tpidrurw,
            (13, 0, 3) => self.tpidruro,
            (13, 0, 4) => self.tpidrprw,
            _ => return Err(Cp15Fault::Unsupported),
        })
    }

    pub(super) fn write(
        &mut self,
        privileged: bool,
        opc1: u32,
        crn: u32,
        crm: u32,
        opc2: u32,
        value: u32,
    ) -> Result<(), Cp15Fault> {
        if opc1 != 0 {
            return Err(Cp15Fault::Unsupported);
        }
        let user_ok = matches!((crn, crm, opc2), (13, 0, 2) | (7, 5, 4) | (7, 10, 4 | 5));
        if !privileged && !user_ok {
            return Err(Cp15Fault::Undefined);
        }
        match (crn, crm, opc2) {
            (1, 0, 0) => {
                self.sctlr = (self.sctlr & !SCTLR_WRITABLE) | (value & SCTLR_WRITABLE);
            }
            (1, 0, 1) => self.actlr = value,
            (1, 0, 2) => self.cpacr = value & CPACR_WRITABLE,
            (2, 0, 0) => self.ttbr0 = value,
            (2, 0, 1) => self.ttbr1 = value,
            (2, 0, 2) => self.ttbcr = value & 0x7,
            (3, 0, 0) => self.dacr = value,
            (5, 0, 0) => self.dfsr = value,
            (5, 0, 1) => self.ifsr = value,
            (6, 0, 0) => self.dfar = value,
            (6, 0, 2) => self.ifar = value,
            (7, 4, 0) => self.pa_register = value,
            (10, 0, 0) => self.tlb_lockdown = value & TLB_LOCKDOWN_WRITABLE,
            (10, 2, 0) => self.primary_remap = value & PRIMARY_REMAP_WRITABLE,
            (10, 2, 1) => self.normal_remap = value & NORMAL_REMAP_WRITABLE,
            (13, 0, 0) => self.fcse_pid = value & FCSE_PID_WRITABLE,
            (13, 0, 1) => self.context_id = value,
            (13, 0, 2) => self.tpidrurw = value,
            (13, 0, 3) => self.tpidruro = value,
            (13, 0, 4) => self.tpidrprw = value,
            // WFI is surfaced by the CP15 instruction decoder as a core wait event;
            // the remaining cache-maintenance and barrier operations have no modeled state.
            (7, 0, 4)
            | (7, 5, 0 | 1 | 2 | 4 | 6 | 7)
            | (7, 6, 0..=2)
            | (7, 7, 0)
            | (7, 10, 0 | 1 | 2 | 4 | 5)
            | (7, 14, 0..=2) => {}
            // ARM11 MPCore has one unified TLB. c5 (instruction), c6
            // (data), and c7 (unified) therefore affect the same entries.
            (8, 5..=7, 0) => {
                self.pending_tlb_maintenance = Some(TlbMaintenance::All);
            }
            (8, 5..=7, 1) => {
                self.pending_tlb_maintenance = Some(TlbMaintenance::MvaAsid {
                    mva: value & 0xFFFF_F000,
                    asid: value as u8,
                });
            }
            (8, 5..=7, 2) => {
                self.pending_tlb_maintenance = Some(TlbMaintenance::Asid { asid: value as u8 });
            }
            (8, 5..=7, 3) => {
                self.pending_tlb_maintenance = Some(TlbMaintenance::MvaAllAsids {
                    mva: value & 0xFFFF_F000,
                });
            }
            _ => return Err(Cp15Fault::Unsupported),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pa_register_is_readable_and_writable_only_in_privileged_mode() {
        let mut cp15 = Cp15::default();
        cp15.write(true, 0, 7, 4, 0, 0x1234_51B0).unwrap();
        assert_eq!(cp15.read(true, 0, 7, 4, 0), Ok(0x1234_51B0));
        assert_eq!(cp15.write(false, 0, 7, 4, 0, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.read(false, 0, 7, 4, 0), Err(Cp15Fault::Undefined));
    }

    #[test]
    fn reset_state_matches_documented_profile() {
        let cp15 = Cp15::new(2);
        assert_eq!(cp15.read(true, 0, 0, 0, 0), Ok(MIDR));
        assert_eq!(cp15.read(true, 0, 0, 0, 5), Ok(0x8000_0002));
        assert!(!cp15.high_vectors());
        assert!(!cp15.exception_big_endian());
        assert!(!cp15.vfp_access_enabled());
    }

    #[test]
    fn sctlr_write_keeps_reserved_bits() {
        let mut cp15 = Cp15::default();
        cp15.write(true, 0, 1, 0, 0, 0xFFFF_FFFF).unwrap();
        assert_eq!(cp15.sctlr(), SCTLR_RESET | SCTLR_WRITABLE);
        assert!(cp15.high_vectors() && cp15.exception_big_endian());
        cp15.write(true, 0, 1, 0, 0, 0).unwrap();
        assert_eq!(cp15.sctlr(), SCTLR_RESET & !SCTLR_WRITABLE);
    }

    #[test]
    fn sctlr_tre_is_writable_and_controls_memory_region_remapping() {
        let mut cp15 = Cp15::default();
        assert!(!cp15.memory_region_remap_enabled());

        cp15.write(true, 0, 1, 0, 0, SCTLR_TRE).unwrap();
        assert!(cp15.memory_region_remap_enabled());

        cp15.write(true, 0, 1, 0, 0, 0).unwrap();
        assert!(!cp15.memory_region_remap_enabled());
    }

    #[test]
    fn actlr_smp_mode_is_bit_five_and_privileged() {
        let mut cp15 = Cp15::new(1);
        assert_eq!(cp15.core_id(), 1);
        assert!(!cp15.smp_mode_enabled());
        assert_eq!(cp15.read(true, 0, 1, 0, 1), Ok(0));

        // Bit 6 is not the MP11 SMP control; bit 5 is ACTLR.SMP.
        cp15.write(true, 0, 1, 0, 1, 1 << 6).unwrap();
        assert!(!cp15.smp_mode_enabled());
        cp15.write(true, 0, 1, 0, 1, 1 << 5).unwrap();
        assert!(cp15.smp_mode_enabled());
        assert_eq!(cp15.read(true, 0, 1, 0, 1), Ok(1 << 5));

        assert_eq!(cp15.read(false, 0, 1, 0, 1), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.write(false, 0, 1, 0, 1, 0), Err(Cp15Fault::Undefined));
    }

    #[test]
    fn memory_region_remap_registers_match_reset_masks_and_privilege() {
        let mut cp15 = Cp15::default();
        assert_eq!(cp15.read(true, 0, 10, 2, 0), Ok(PRIMARY_REMAP_RESET));
        assert_eq!(cp15.read(true, 0, 10, 2, 1), Ok(NORMAL_REMAP_RESET));
        assert_eq!(cp15.primary_memory_remap(), PRIMARY_REMAP_RESET);
        assert_eq!(cp15.normal_memory_remap(), NORMAL_REMAP_RESET);

        cp15.write(true, 0, 10, 2, 0, u32::MAX).unwrap();
        cp15.write(true, 0, 10, 2, 1, u32::MAX).unwrap();
        assert_eq!(cp15.read(true, 0, 10, 2, 0), Ok(PRIMARY_REMAP_WRITABLE));
        assert_eq!(cp15.read(true, 0, 10, 2, 1), Ok(NORMAL_REMAP_WRITABLE));

        assert_eq!(cp15.read(false, 0, 10, 2, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.write(false, 0, 10, 2, 1, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.read(true, 0, 10, 2, 2), Err(Cp15Fault::Unsupported));
    }

    #[test]
    fn sctlr_u_and_a_bits_are_writable_alignment_controls() {
        let mut cp15 = Cp15::default();
        cp15.write(true, 0, 1, 0, 0, 1 << 22).unwrap();
        assert_ne!(cp15.sctlr() & (1 << 22), 0);
        assert!(cp15.alignment_fault_enabled());

        cp15.write(true, 0, 1, 0, 0, 1 << 1).unwrap();
        assert_eq!(cp15.sctlr() & (1 << 22), 0);
        assert!(cp15.alignment_fault_enabled());

        cp15.write(true, 0, 1, 0, 0, 0).unwrap();
        assert!(!cp15.alignment_fault_enabled());
    }

    #[test]
    fn sctlr_s_and_r_are_writable_legacy_permission_controls() {
        let mut cp15 = Cp15::default();
        cp15.write(true, 0, 1, 0, 0, 1 << 8).unwrap();
        assert!(cp15.legacy_sctlr_s());
        assert!(!cp15.legacy_sctlr_r());

        cp15.write(true, 0, 1, 0, 0, 1 << 9).unwrap();
        assert!(!cp15.legacy_sctlr_s());
        assert!(cp15.legacy_sctlr_r());

        cp15.write(true, 0, 1, 0, 0, (1 << 8) | (1 << 9)).unwrap();
        assert!(cp15.legacy_sctlr_s() && cp15.legacy_sctlr_r());
    }

    #[test]
    fn user_mode_reaches_only_thread_registers_and_barriers() {
        let mut cp15 = Cp15::default();
        cp15.write(false, 0, 13, 0, 2, 7).unwrap();
        cp15.set_tpidruro(9);
        assert_eq!(cp15.read(false, 0, 13, 0, 2), Ok(7));
        assert_eq!(cp15.read(false, 0, 13, 0, 3), Ok(9));
        assert_eq!(cp15.write(false, 0, 13, 0, 3, 1), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.write(false, 0, 7, 10, 5, 0), Ok(()));
        assert_eq!(cp15.read(false, 0, 1, 0, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.write(false, 0, 1, 0, 0, 1), Err(Cp15Fault::Undefined));
    }

    #[test]
    fn mp11_cache_and_tlb_type_registers_report_the_documented_configuration() {
        let cp15 = Cp15::default();
        assert_eq!(cp15.read(true, 0, 0, 0, 0), Ok(MIDR));
        assert_eq!(cp15.read(true, 0, 0, 0, 1), Ok(CTR_MP11));
        assert_eq!(cp15.read(true, 0, 0, 0, 3), Ok(TLBTR_MP11));

        assert_eq!(cp15.read(false, 0, 0, 0, 1), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.read(false, 0, 0, 0, 3), Err(Cp15Fault::Undefined));
    }

    #[test]
    fn arm11_feature_registers_report_the_documented_isa_profile() {
        let cp15 = Cp15::default();
        for (crm, opc2, expected) in [
            (1, 0, PFR0_MP11),
            (1, 1, PFR1_MP11),
            (1, 2, DFR0_MP11),
            (1, 4, MMFR0_MP11),
            (1, 5, MMFR1_MP11),
            (1, 6, MMFR2_MP11),
            (1, 7, MMFR3_MP11),
            (2, 0, ISAR0_MP11),
            (2, 1, ISAR1_MP11),
            (2, 2, ISAR2_MP11),
            (2, 3, ISAR3_MP11),
            (2, 4, ISAR4_MP11),
        ] {
            assert_eq!(cp15.read(true, 0, 0, crm, opc2), Ok(expected));
            assert_eq!(cp15.read(false, 0, 0, crm, opc2), Err(Cp15Fault::Undefined));
        }
        assert_eq!(cp15.read(true, 0, 0, 1, 3), Err(Cp15Fault::Unsupported));
    }

    #[test]
    fn fcse_pid_and_thread_id_register_access_rules_match_arm11() {
        let mut cp15 = Cp15::default();
        cp15.write(true, 0, 13, 0, 0, 0xA5FF_FFFF).unwrap();
        assert_eq!(cp15.read(true, 0, 13, 0, 0), Ok(0xA400_0000));
        assert_eq!(cp15.read(false, 0, 13, 0, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.write(false, 0, 13, 0, 0, 0), Err(Cp15Fault::Undefined));

        cp15.write(true, 0, 13, 0, 3, 0x1234_5678).unwrap();
        assert_eq!(cp15.read(true, 0, 13, 0, 3), Ok(0x1234_5678));
        assert_eq!(cp15.write(false, 0, 13, 0, 3, 0), Err(Cp15Fault::Undefined));
    }

    #[test]
    fn privileged_registers_round_trip() {
        let mut cp15 = Cp15::default();
        cp15.write(true, 0, 2, 0, 0, 0x1234_5000).unwrap();
        cp15.write(true, 0, 3, 0, 0, 0x55).unwrap();
        cp15.write(true, 0, 1, 0, 2, 0xFFFF_FFFF).unwrap();
        assert_eq!(cp15.read(true, 0, 2, 0, 0), Ok(0x1234_5000));
        assert_eq!(cp15.read(true, 0, 3, 0, 0), Ok(0x55));
        assert!(cp15.vfp_access_enabled());
    }

    #[test]
    fn tlb_maintenance_operations_decode_all_arm11_forms() {
        let mut cp15 = Cp15::default();

        cp15.write(true, 0, 8, 5, 0, 0).unwrap();
        assert_eq!(cp15.take_tlb_maintenance(), Some(TlbMaintenance::All));

        cp15.write(true, 0, 8, 6, 1, 0x1234_567A).unwrap();
        assert_eq!(
            cp15.take_tlb_maintenance(),
            Some(TlbMaintenance::MvaAsid {
                mva: 0x1234_5000,
                asid: 0x7A,
            })
        );

        cp15.write(true, 0, 8, 7, 2, 0x0000_003C).unwrap();
        assert_eq!(
            cp15.take_tlb_maintenance(),
            Some(TlbMaintenance::Asid { asid: 0x3C })
        );

        cp15.write(true, 0, 8, 7, 3, 0x8765_43FE).unwrap();
        assert_eq!(
            cp15.take_tlb_maintenance(),
            Some(TlbMaintenance::MvaAllAsids { mva: 0x8765_4000 })
        );
    }

    #[test]
    fn tlb_maintenance_is_privileged_and_reserved_encodings_are_not_ignored() {
        let mut cp15 = Cp15::default();
        assert_eq!(cp15.write(false, 0, 8, 7, 0, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.write(true, 0, 8, 4, 0, 0), Err(Cp15Fault::Unsupported));
        assert_eq!(cp15.write(true, 0, 8, 7, 4, 0), Err(Cp15Fault::Unsupported));
    }

    #[test]
    fn tlb_lockdown_register_preserves_only_documented_fields() {
        let mut cp15 = Cp15::default();
        // P is bit 31; Victim occupies bits 28:26. The rest is SBZ/UNP.
        let value = (1 << 31) | (5 << 26) | 0x0000_001F;
        cp15.write(true, 0, 10, 0, 0, value).unwrap();
        assert_eq!(cp15.read(true, 0, 10, 0, 0), Ok((1 << 31) | (5 << 26)));
        assert!(cp15.tlb_preserve());
        assert_eq!(cp15.tlb_victim(), 5);

        // With P clear, Victim is still readable but page walks use the
        // two-way set-associative region. Bit 0 must not enable preservation.
        cp15.write(true, 0, 10, 0, 0, (6 << 26) | 1).unwrap();
        assert!(!cp15.tlb_preserve());
        assert_eq!(cp15.tlb_victim(), 6);
        assert_eq!(cp15.write(false, 0, 10, 0, 0, 0), Err(Cp15Fault::Undefined));
        assert_eq!(cp15.read(false, 0, 10, 0, 0), Err(Cp15Fault::Undefined));
    }

    #[test]
    fn unknown_registers_are_reported_not_ignored() {
        let mut cp15 = Cp15::default();
        assert_eq!(cp15.read(true, 0, 9, 0, 0), Err(Cp15Fault::Unsupported));
        assert_eq!(cp15.write(true, 1, 1, 0, 0, 0), Err(Cp15Fault::Unsupported));
        assert_eq!(cp15.write(true, 0, 7, 9, 9, 0), Err(Cp15Fault::Unsupported));
    }
}
