//! HLE `ldr:ro` state and command handling on top of [`super::cro`].
//!
//! Loading copies the CRO image into a fresh mapping at the requested
//! address (the single-process model has no aliasing of the caller's buffer),
//! copies the `.data` image into the caller's data buffer before rebasing and
//! then makes the mapping read+execute. `fix_level` is accepted but the
//! returned fixed size is always the full CRO size. Signature (CRR)
//! verification is not performed.

use super::cro::{self, Cro, CroMemory, ERROR_ILLEGAL_ADDRESS};
use crate::loader::ncsd::Arm11ProcessSession;
use crate::loader::ncsd::process::SharedMemoryBacking;
use std::cell::RefCell;

pub const ERROR_ALREADY_INITIALIZED: u32 = 0xD961_2FF9;
pub const ERROR_NOT_INITIALIZED: u32 = 0xD961_2FF8;
pub const ERROR_MISALIGNED_ADDRESS: u32 = 0xD901_2FF1;
pub const ERROR_MISALIGNED_SIZE: u32 = 0xD901_2FF2;
pub const ERROR_INVALID_MEMORY_STATE: u32 = 0xD8A1_2C08;
pub const ERROR_NOT_LOADED: u32 = 0xD8A1_2C0D;
const ERROR_ZERO_NOT_ZERO: u32 = 0xE0E1_2C1D;
const PROCESS_IMAGE_START: u32 = 0x0010_0000;
const PROCESS_IMAGE_END: u32 = 0x0400_0000;
const PAGE: u32 = 0x1000;

#[derive(Debug)]
struct Region {
    address: u32,
    size: u32,
    backing: SharedMemoryBacking,
}

/// Per-process `ldr:ro` state.
#[derive(Debug, Default)]
pub struct LdrState {
    crs: u32,
    regions: Vec<Region>,
}

/// Memory view used by the CRO logic: module images go straight to their
/// backings (the service writes regardless of guest page permissions); all
/// other addresses use the permission-aware process bus.
struct GuestMemory<'a> {
    session: RefCell<&'a mut Arm11ProcessSession>,
    regions: &'a [Region],
}

impl GuestMemory<'_> {
    fn region(&self, address: u32) -> Option<(&Region, usize)> {
        self.regions
            .iter()
            .find(|r| address >= r.address && address - r.address < r.size)
            .map(|r| (r, (address - r.address) as usize))
    }
}

impl CroMemory for GuestMemory<'_> {
    fn read_u8(&self, address: u32) -> Option<u8> {
        if let Some((region, offset)) = self.region(address) {
            let mut byte = [0u8];
            return region
                .backing
                .read_bytes(offset, &mut byte)
                .then_some(byte[0]);
        }
        let mut byte = [0u8];
        self.session
            .borrow_mut()
            .read_memory_bytes(address, &mut byte)
            .ok()?;
        Some(byte[0])
    }
    fn read_u32(&self, address: u32) -> Option<u32> {
        let mut word = [0u8; 4];
        for (i, b) in word.iter_mut().enumerate() {
            *b = self.read_u8(address.checked_add(i as u32)?)?;
        }
        Some(u32::from_le_bytes(word))
    }
    fn write_u8(&mut self, address: u32, value: u8) -> Option<()> {
        if let Some((region, offset)) = self.region(address) {
            return region.backing.write_bytes(offset, &[value]).then_some(());
        }
        self.session
            .borrow_mut()
            .write_memory_bytes(address, &[value])
            .ok()
    }
    fn write_u32(&mut self, address: u32, value: u32) -> Option<()> {
        for (i, b) in value.to_le_bytes().into_iter().enumerate() {
            self.write_u8(address.checked_add(i as u32)?, b)?;
        }
        Some(())
    }
}

fn reply(command: u32, result: u32) -> Vec<u32> {
    vec![(command << 16) | 0x40, result]
}

impl LdrState {
    fn memory<'a>(&'a self, session: &'a mut Arm11ProcessSession) -> GuestMemory<'a> {
        GuestMemory {
            session: RefCell::new(session),
            regions: &self.regions,
        }
    }

    fn validate(
        session: &mut Arm11ProcessSession,
        buffer: u32,
        address: u32,
        size: u32,
    ) -> Result<(), u32> {
        if size < cro::CRO_HEADER_SIZE {
            return Err(cro::ERROR_BUFFER_TOO_SMALL);
        }
        if !buffer.is_multiple_of(PAGE) || !address.is_multiple_of(PAGE) {
            return Err(ERROR_MISALIGNED_ADDRESS);
        }
        if !size.is_multiple_of(PAGE) {
            return Err(ERROR_MISALIGNED_SIZE);
        }
        if !session
            .address_space()
            .is_readable_range(buffer, size as usize)
        {
            return Err(ERROR_INVALID_MEMORY_STATE);
        }
        if address < PROCESS_IMAGE_START
            || u64::from(address) + u64::from(size) > u64::from(PROCESS_IMAGE_END)
        {
            return Err(ERROR_ILLEGAL_ADDRESS);
        }
        Ok(())
    }

    /// Copies the file into a new mapping at `address` and returns its index.
    fn map_image(
        &mut self,
        session: &mut Arm11ProcessSession,
        buffer: u32,
        address: u32,
        size: u32,
    ) -> Result<(), u32> {
        let mut bytes = vec![0u8; size as usize];
        session
            .read_memory_bytes(buffer, &mut bytes)
            .map_err(|_| ERROR_INVALID_MEMORY_STATE)?;
        let backing =
            SharedMemoryBacking::zeroed(size as usize).map_err(|_| cro::ERROR_BUFFER_TOO_SMALL)?;
        backing.write_bytes(0, &bytes);
        session
            .map_hle_shared_backing(address, backing.clone(), 3)
            .map_err(|_| ERROR_INVALID_MEMORY_STATE)?;
        self.regions.push(Region {
            address,
            size,
            backing,
        });
        Ok(())
    }

    fn drop_image(&mut self, session: &mut Arm11ProcessSession, address: u32) {
        if let Some(index) = self.regions.iter().position(|r| r.address == address) {
            let region = self.regions.remove(index);
            let _ = session.unmap_hle_region(region.address, region.size);
        }
    }

    fn finish_mapping(
        &mut self,
        session: &mut Arm11ProcessSession,
        address: u32,
        executable: bool,
    ) -> Result<(), u32> {
        let region = self
            .regions
            .iter()
            .find(|r| r.address == address)
            .ok_or(ERROR_NOT_LOADED)?;
        // Code is mapped read+execute; a CRS holds no code and stays read-only.
        let permissions = if executable { 5 } else { 1 };
        session
            .protect_hle_region(region.address, region.size, permissions)
            .map_err(|_| ERROR_INVALID_MEMORY_STATE)?;
        let _ = session.invalidate_shared_backing_cache(&region.backing);
        Ok(())
    }

    /// Handles one `ldr:ro` command; `parameters` are the normal words after the header.
    pub fn handle(
        &mut self,
        session: &mut Arm11ProcessSession,
        command: u32,
        p: &[u32],
    ) -> Option<Vec<u32>> {
        let word = |i: usize| p.get(i).copied().unwrap_or(0);
        Some(match command {
            // Initialize(crs_buffer, size, crs_address, process).
            0x01 => {
                let (buffer, size, address) = (word(0), word(1), word(2));
                if self.crs != 0 {
                    return Some(reply(command, ERROR_ALREADY_INITIALIZED));
                }
                let result = Self::validate(session, buffer, address, size)
                    .and_then(|()| self.map_image(session, buffer, address, size))
                    .and_then(|()| {
                        let mut memory = self.memory(session);
                        Cro::new(address).rebase(&mut memory, size, (0, 0), (0, 0), true)
                    })
                    .and_then(|()| self.finish_mapping(session, address, false));
                match result {
                    Ok(()) => {
                        self.crs = address;
                        reply(command, 0)
                    }
                    Err(code) => {
                        self.drop_image(session, address);
                        reply(command, code)
                    }
                }
            }
            // LoadCRR / UnloadCRR: signatures are not verified.
            0x02 | 0x03 => reply(command, 0),
            // LoadCRO (0x04) and LoadCRO_New (0x09).
            0x04 | 0x09 => {
                let fail = |code| vec![(command << 16) | 0x80, code, 0];
                let (buffer, address, size) = (word(0), word(1), word(2));
                let data = (word(3), word(5));
                let bss = (word(6), word(7));
                let auto_link = word(8) & 0xFF != 0;
                if self.crs == 0 {
                    return Some(fail(ERROR_NOT_INITIALIZED));
                }
                if let Err(code) = Self::validate(session, buffer, address, size) {
                    return Some(fail(code));
                }
                if word(4) != 0 {
                    return Some(fail(ERROR_ZERO_NOT_ZERO));
                }
                let crs = self.crs;
                let result = self
                    .map_image(session, buffer, address, size)
                    .and_then(|()| {
                        // Seed the data buffer from the file's `.data` image first so
                        // that relocations applied by rebase/link land in it.
                        let mut header = [0u8; 8];
                        {
                            let mut memory = self.memory(session);
                            let cro = Cro::new(address);
                            let offset = cro.get(&memory, 14)?;
                            let length = cro.get(&memory, 15)?;
                            header[..4].copy_from_slice(&offset.to_le_bytes());
                            header[4..].copy_from_slice(&length.to_le_bytes());
                            let copy = length.min(data.1);
                            if copy != 0 && data.0 != 0 {
                                for i in 0..copy {
                                    let byte = memory
                                        .read_u8(address + offset + i)
                                        .ok_or(ERROR_ILLEGAL_ADDRESS)?;
                                    memory
                                        .write_u8(data.0 + i, byte)
                                        .ok_or(ERROR_ILLEGAL_ADDRESS)?;
                                }
                            }
                        }
                        let mut memory = self.memory(session);
                        let cro = Cro::new(address);
                        cro.rebase(&mut memory, size, data, bss, false)?;
                        cro.link(&mut memory, crs)?;
                        cro.register(&mut memory, crs, auto_link)
                    });
                match result.and_then(|()| self.finish_mapping(session, address, true)) {
                    Ok(()) => vec![(command << 16) | 0x80, 0, size],
                    Err(code) => {
                        self.drop_image(session, address);
                        fail(code)
                    }
                }
            }
            // UnloadCRO(cro_address, zero, cro_buffer, process).
            0x05 => {
                let address = word(0);
                if self.crs == 0 {
                    return Some(reply(command, ERROR_NOT_INITIALIZED));
                }
                if !self.regions.iter().any(|r| r.address == address) {
                    return Some(reply(command, ERROR_NOT_LOADED));
                }
                let crs = self.crs;
                let result = {
                    let mut memory = self.memory(session);
                    let cro = Cro::new(address);
                    cro.unregister(&mut memory, crs)
                        .and_then(|()| cro.unlink(&mut memory, crs))
                        .and_then(|()| cro.clear_relocations(&mut memory))
                };
                self.drop_image(session, address);
                reply(command, result.err().unwrap_or(0))
            }
            // LinkCRO / UnlinkCRO(cro_address, process).
            0x06 | 0x07 => {
                let address = word(0);
                if self.crs == 0 {
                    return Some(reply(command, ERROR_NOT_INITIALIZED));
                }
                if !self.regions.iter().any(|r| r.address == address) {
                    return Some(reply(command, ERROR_NOT_LOADED));
                }
                let crs = self.crs;
                let mut memory = self.memory(session);
                let cro = Cro::new(address);
                let result = if command == 0x06 {
                    cro.link(&mut memory, crs)
                } else {
                    cro.unlink(&mut memory, crs)
                };
                reply(command, result.err().unwrap_or(0))
            }
            // Shutdown(crs_buffer, process).
            0x08 => {
                if self.crs == 0 {
                    return Some(reply(command, ERROR_NOT_INITIALIZED));
                }
                let crs = self.crs;
                self.crs = 0;
                self.drop_image(session, crs);
                reply(command, 0)
            }
            _ => return None,
        })
    }
}
