//! Memory bus abstraction.

use aceris_common::{Error, Result};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_MEMORY_BACKING_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates an identity shared by every alias of one memory backing.
pub(crate) fn next_memory_backing_id() -> u64 {
    NEXT_MEMORY_BACKING_ID.fetch_add(1, Ordering::Relaxed)
}

/// A little-endian byte-addressable bus.
///
/// Implementors only need to provide byte access; wider accesses have
/// (slow but correct) default implementations that can be overridden.
/// Granularity used by the local exclusive monitor in the built-in memory buses.
pub const EXCLUSIVE_RESERVATION_GRANULE: u32 = 8;

/// Effective data-side cache policy selected by the ARM11 MMU.
///
/// The emulator currently models the inner data cache and the ordering of
/// buffered Normal-memory stores. Device and Strongly Ordered accesses bypass
/// the write buffer; Normal non-cacheable accesses bypass the cache but remain
/// eligible for write buffering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePolicy {
    /// Device, Strongly Ordered, or otherwise non-bufferable memory.
    NonCacheable,
    /// Normal memory without D-cache allocation but with buffered stores.
    NormalNonCacheable,
    WriteThrough,
    WriteBack,
    WriteBackNoAllocate,
}

/// Stable identity for a range of executable bytes that a bus guarantees
/// immutable for the lifetime of its backing allocation.
///
/// Writable RAM and executable mappings without an explicit immutability
/// guarantee must return `None`; the CPU uses this token only for safe block
/// caching, never as a substitute for normal fetch permission checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImmutableCodeLocation {
    pub backing_id: u64,
    pub offset: u64,
}

pub trait Bus {
    fn read8(&mut self, addr: u32) -> Result<u8>;
    fn write8(&mut self, addr: u32, value: u8) -> Result<()>;

    /// Reads one byte using the cache policy resolved by the active MMU mapping.
    /// Simple buses may ignore the policy when they have no data cache.
    fn read8_with_cache_policy(&mut self, addr: u32, policy: CachePolicy) -> Result<u8> {
        let _ = policy;
        self.read8(addr)
    }

    /// Writes one byte using the cache policy resolved by the active MMU mapping.
    fn write8_with_cache_policy(
        &mut self,
        addr: u32,
        value: u8,
        policy: CachePolicy,
    ) -> Result<()> {
        let _ = policy;
        self.write8(addr, value)
    }

    fn read16_with_cache_policy(&mut self, addr: u32, policy: CachePolicy) -> Result<u16> {
        let lo = self.read8_with_cache_policy(addr, policy)?;
        let hi = self.read8_with_cache_policy(addr.wrapping_add(1), policy)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    fn read32_with_cache_policy(&mut self, addr: u32, policy: CachePolicy) -> Result<u32> {
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8_with_cache_policy(addr.wrapping_add(index as u32), policy)?;
        }
        Ok(u32::from_le_bytes(bytes))
    }

    fn write16_with_cache_policy(
        &mut self,
        addr: u32,
        value: u16,
        policy: CachePolicy,
    ) -> Result<()> {
        for (index, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8_with_cache_policy(addr.wrapping_add(index as u32), byte, policy)?;
        }
        Ok(())
    }

    fn write32_with_cache_policy(
        &mut self,
        addr: u32,
        value: u32,
        policy: CachePolicy,
    ) -> Result<()> {
        for (index, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8_with_cache_policy(addr.wrapping_add(index as u32), byte, policy)?;
        }
        Ok(())
    }

    /// Fetches one halfword of instruction stream. Buses with a dedicated
    /// instruction path may bypass the data cache model; by default this is a
    /// plain data read.
    fn fetch16(&mut self, addr: u32) -> Result<u16> {
        self.read16(addr)
    }

    /// Fetches one word of instruction stream (see [`Bus::fetch16`]).
    fn fetch32(&mut self, addr: u32) -> Result<u32> {
        self.read32(addr)
    }

    /// Fetches one halfword speculatively while compiling immutable instruction blocks.
    ///
    /// The default assumes instruction reads do not latch guest-visible state.
    /// Buses that record faults or other architectural side effects must override
    /// this method and restore that state before returning.
    fn fetch16_speculative(&mut self, addr: u32) -> Option<u16> {
        self.fetch16(addr).ok()
    }

    /// Fetches a word speculatively while compiling immutable instruction blocks.
    ///
    /// The default assumes instruction reads do not latch guest-visible state.
    /// Buses that record faults or other architectural side effects must override
    /// this method and restore that state before returning.
    fn fetch32_speculative(&mut self, addr: u32) -> Option<u32> {
        self.fetch32(addr).ok()
    }

    /// Completes all writes accepted by this bus before the barrier instruction.
    ///
    /// Synchronous buses may keep the default implementation because each store
    /// is already committed before returning. A bus with a deferred write queue
    /// must drain that queue here and propagate device errors.
    fn drain_write_buffer(&mut self) -> Result<()> {
        Ok(())
    }

    /// Orders prior data accesses before subsequent data accesses.
    /// Deferred or asynchronous buses should implement this as an ordering point.
    fn data_memory_barrier(&mut self) -> Result<()> {
        self.drain_write_buffer()
    }

    /// Reports whether the ARM11 MPCore Snoop Control Unit is enabled.
    ///
    /// Buses that do not expose an SCU must return false.
    fn arm11_scu_enabled(&mut self) -> bool {
        false
    }

    /// Publishes one core's ACTLR.SMP state to the platform SCU configuration.
    fn set_arm11_smp_mode(&mut self, core_id: u32, enabled: bool) {
        let _ = (core_id, enabled);
    }

    /// Returns true, and clears the flag, if an access since the last call
    /// touched interrupt-controller or timer state. The CPU fast loop uses it
    /// to hand control back so the IRQ line is re-sampled.
    fn take_interrupt_state_touched(&mut self) -> bool {
        false
    }

    /// Identifies an immutable executable range suitable for a bounded block cache.
    ///
    /// The default is deliberately conservative. Buses must prove that every
    /// requested byte is executable, immutable, contiguous and backed by a
    /// stable identity before returning a location.
    fn immutable_instruction_location(
        &mut self,
        _address: u32,
        _size: u32,
    ) -> Option<ImmutableCodeLocation> {
        None
    }

    /// Synchronizes the instruction stream after code or execution-context changes.
    /// The interpreter has no independently cached/pipelined instruction stream by default.
    fn instruction_sync_barrier(&mut self) -> Result<()> {
        Ok(())
    }

    /// Reads an exclusive value and returns an opaque monitor-generation token.
    fn exclusive_read(&mut self, addr: u32, size: usize) -> Result<(u64, u64)> {
        let _ = (addr, size);
        Err(Error::Unimplemented(
            "exclusive reads are not supported by this bus",
        ))
    }

    /// Attempts an exclusive write; None means the CPU has no matching reservation.
    fn exclusive_write(
        &mut self,
        addr: u32,
        size: usize,
        value: u64,
        reservation: Option<u64>,
    ) -> Result<bool> {
        let _ = (addr, size, value, reservation);
        Err(Error::Unimplemented(
            "exclusive writes are not supported by this bus",
        ))
    }
    fn read16(&mut self, addr: u32) -> Result<u16> {
        let lo = self.read8(addr)?;
        let hi = self.read8(addr.wrapping_add(1))?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    fn read32(&mut self, addr: u32) -> Result<u32> {
        let mut bytes = [0u8; 4];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = self.read8(addr.wrapping_add(i as u32))?;
        }
        Ok(u32::from_le_bytes(bytes))
    }

    /// Reads a byte while applying User-mode memory permissions.
    /// Buses without privilege-aware translation may use the ordinary access.
    fn read8_unprivileged(&mut self, addr: u32) -> Result<u8> {
        self.read8(addr)
    }

    /// Writes a byte while applying User-mode memory permissions.
    fn write8_unprivileged(&mut self, addr: u32, value: u8) -> Result<()> {
        self.write8(addr, value)
    }

    /// Reads a word while applying User-mode memory permissions.
    fn read32_unprivileged(&mut self, addr: u32) -> Result<u32> {
        self.read32(addr)
    }

    /// Writes a word while applying User-mode memory permissions.
    fn write32_unprivileged(&mut self, addr: u32, value: u32) -> Result<()> {
        self.write32(addr, value)
    }

    /// Reports whether one byte belongs to Normal memory for the requested
    /// access and privilege level. Buses without virtual-memory attributes
    /// model their backing store as Normal memory by default.
    fn is_normal_memory(&mut self, addr: u32, write: bool, privileged: bool) -> Result<bool> {
        let _ = (addr, write, privileged);
        Ok(true)
    }

    /// Allows an MMU bus adapter to perform the CP15 VA-to-PA permission probe
    /// against the same TLB and page tables used by the current instruction.
    ///
    /// `None` means this bus has no translation layer; the CPU then applies the
    /// architecturally flat mapping used when its MMU is disabled.
    fn translate_va_to_pa_for_par(
        &mut self,
        _virtual_address: u32,
        _write: bool,
        _privileged: bool,
    ) -> Option<Result<u32>> {
        None
    }

    fn write16(&mut self, addr: u32, value: u16) -> Result<()> {
        for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8(addr.wrapping_add(i as u32), byte)?;
        }
        Ok(())
    }

    fn write32(&mut self, addr: u32, value: u32) -> Result<()> {
        for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
            self.write8(addr.wrapping_add(i as u32), byte)?;
        }
        Ok(())
    }
}

/// A single contiguous block of RAM mapped at `base`.
///
/// Mostly useful for tests and early bring-up, before a real memory map exists.
#[derive(Clone, Debug)]
pub struct FlatMemory {
    base: u32,
    data: Vec<u8>,
    exclusive_versions: Vec<u64>,
}

impl FlatMemory {
    pub fn new(base: u32, size: usize) -> Self {
        let first_granule = u64::from(base) / u64::from(EXCLUSIVE_RESERVATION_GRANULE);
        let granule_count = if size == 0 {
            0
        } else {
            let last_address = u64::from(base) + size as u64 - 1;
            usize::try_from(
                last_address / u64::from(EXCLUSIVE_RESERVATION_GRANULE) - first_granule + 1,
            )
            .expect("exclusive monitor table fits host address space")
        };
        Self {
            base,
            data: vec![0; size],
            exclusive_versions: vec![0; granule_count],
        }
    }

    fn index(&self, addr: u32) -> Result<usize> {
        let offset = addr
            .checked_sub(self.base)
            .ok_or(Error::InvalidAccess { addr })? as usize;
        if offset < self.data.len() {
            Ok(offset)
        } else {
            Err(Error::InvalidAccess { addr })
        }
    }

    fn exclusive_version_index(&self, addr: u32) -> Result<usize> {
        self.index(addr)?;
        let base_granule = u64::from(self.base) / u64::from(EXCLUSIVE_RESERVATION_GRANULE);
        let address_granule = u64::from(addr) / u64::from(EXCLUSIVE_RESERVATION_GRANULE);
        usize::try_from(address_granule - base_granule).map_err(|_| Error::InvalidAccess { addr })
    }

    fn bump_exclusive_versions(&mut self, addr: u32, size: usize) -> Result<()> {
        if size == 0 {
            return Ok(());
        }
        let end = u64::from(addr) + size as u64;
        if end > u64::from(u32::MAX) + 1 {
            return Err(Error::InvalidAccess { addr });
        }
        let last_address = u32::try_from(end - 1).map_err(|_| Error::InvalidAccess { addr })?;
        let first = self.exclusive_version_index(addr)?;
        let last = self.exclusive_version_index(last_address)?;
        for index in first..=last {
            let version = self
                .exclusive_versions
                .get_mut(index)
                .ok_or(Error::InvalidAccess { addr })?;
            *version = version.wrapping_add(1);
        }
        Ok(())
    }

    fn validate_exclusive_access(addr: u32, size: usize) -> Result<()> {
        if !matches!(size, 1 | 2 | 4 | 8) || !(addr as usize).is_multiple_of(size) {
            return Err(Error::InvalidAccess { addr });
        }
        Ok(())
    }
}

impl Bus for FlatMemory {
    fn read8(&mut self, addr: u32) -> Result<u8> {
        Ok(self.data[self.index(addr)?])
    }

    fn write8(&mut self, addr: u32, value: u8) -> Result<()> {
        let index = self.index(addr)?;
        self.data[index] = value;
        self.bump_exclusive_versions(addr, 1)
    }

    fn exclusive_read(&mut self, addr: u32, size: usize) -> Result<(u64, u64)> {
        Self::validate_exclusive_access(addr, size)?;
        let start = self.index(addr)?;
        let end = start
            .checked_add(size)
            .ok_or(Error::InvalidAccess { addr })?;
        if end > self.data.len() {
            return Err(Error::InvalidAccess { addr });
        }
        let mut value = 0u64;
        for (index, byte) in self.data[start..end].iter().copied().enumerate() {
            value |= u64::from(byte) << (index * 8);
        }
        let version_index = self.exclusive_version_index(addr)?;
        let version = *self
            .exclusive_versions
            .get(version_index)
            .ok_or(Error::InvalidAccess { addr })?;
        Ok((value, version))
    }

    fn exclusive_write(
        &mut self,
        addr: u32,
        size: usize,
        value: u64,
        reservation: Option<u64>,
    ) -> Result<bool> {
        Self::validate_exclusive_access(addr, size)?;
        let start = self.index(addr)?;
        let end = start
            .checked_add(size)
            .ok_or(Error::InvalidAccess { addr })?;
        if end > self.data.len() {
            return Err(Error::InvalidAccess { addr });
        }
        let version_index = self.exclusive_version_index(addr)?;
        let current_version = *self
            .exclusive_versions
            .get(version_index)
            .ok_or(Error::InvalidAccess { addr })?;
        if reservation != Some(current_version) {
            return Ok(false);
        }
        self.data[start..end].copy_from_slice(&value.to_le_bytes()[..size]);
        self.bump_exclusive_versions(addr, size)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accesses_are_little_endian() {
        let mut mem = FlatMemory::new(0x1000, 16);
        mem.write32(0x1000, 0xDEAD_BEEF).unwrap();
        assert_eq!(mem.read8(0x1000).unwrap(), 0xEF);
        assert_eq!(mem.read16(0x1002).unwrap(), 0xDEAD);
        assert_eq!(mem.read32(0x1000).unwrap(), 0xDEAD_BEEF);
    }

    #[test]
    fn exclusive_write_succeeds_once_and_consumes_its_reservation() {
        let mut memory = FlatMemory::new(0x1000, 32);
        memory.write32(0x1000, 0x1122_3344).unwrap();

        let (loaded, reservation) = memory.exclusive_read(0x1000, 4).unwrap();
        assert_eq!(loaded, 0x1122_3344);
        assert!(
            memory
                .exclusive_write(0x1000, 4, 0xAABB_CCDD, Some(reservation))
                .unwrap()
        );
        assert!(
            !memory
                .exclusive_write(0x1000, 4, 0x5566_7788, Some(reservation))
                .unwrap()
        );
        assert_eq!(memory.read32(0x1000).unwrap(), 0xAABB_CCDD);
    }

    #[test]
    fn any_store_in_the_eight_byte_reservation_granule_invalidates_the_token() {
        let mut memory = FlatMemory::new(0x1000, 32);
        let (_, reservation) = memory.exclusive_read(0x1000, 4).unwrap();
        memory.write8(0x1007, 0x55).unwrap();
        assert!(
            !memory
                .exclusive_write(0x1000, 4, 0xDEAD_BEEF, Some(reservation))
                .unwrap()
        );
    }

    #[test]
    fn exclusive_access_rejects_invalid_sizes_and_alignment() {
        let mut memory = FlatMemory::new(0x1000, 32);
        assert!(memory.exclusive_read(0x1001, 4).is_err());
        assert!(memory.exclusive_read(0x1000, 3).is_err());
        assert!(memory.exclusive_write(0x1000, 3, 0, None).is_err());
        assert!(memory.exclusive_write(0x1001, 4, 0, None).is_err());
        assert!(!memory.exclusive_write(0x1000, 8, 0, None).unwrap());
    }

    #[test]
    fn out_of_range_accesses_fail() {
        let mut mem = FlatMemory::new(0x1000, 16);
        assert!(matches!(
            mem.read8(0x0FFF),
            Err(Error::InvalidAccess { addr: 0x0FFF })
        ));
        assert!(mem.read8(0x1010).is_err());
        assert!(mem.write32(0x100E, 0).is_err());
    }
}
