//! Structural parser for the Nintendo 3DS 0x400-byte NCCH extended header.
//!
//! This exposes the System Control Info code-set metadata and preserves the
//! Access Control Info bytes for later kernel/process-loader work.

use std::fmt;
use std::io::Read;

pub const EXTENDED_HEADER_SIZE: usize = 0x400;
pub const SYSTEM_CONTROL_INFO_SIZE: usize = 0x200;
pub const ACCESS_CONTROL_INFO_SIZE: usize = 0x200;
pub const CODE_PAGE_SIZE: u64 = 0x1000;

const FLAGS_OFFSET: usize = 0x0D;
const REMASTER_VERSION_OFFSET: usize = 0x0E;
const TEXT_CODE_SET_OFFSET: usize = 0x10;
const STACK_SIZE_OFFSET: usize = 0x1C;
const READ_ONLY_CODE_SET_OFFSET: usize = 0x20;
const DATA_CODE_SET_OFFSET: usize = 0x30;
const BSS_SIZE_OFFSET: usize = 0x3C;
const DEPENDENCIES_OFFSET: usize = 0x40;
const DEPENDENCY_COUNT: usize = 48;
const SYSTEM_INFO_OFFSET: usize = 0x1C0;
const SAVE_DATA_SIZE_OFFSET: usize = SYSTEM_INFO_OFFSET;
const JUMP_ID_OFFSET: usize = SYSTEM_INFO_OFFSET + 0x08;
const ACCESS_CONTROL_INFO_OFFSET: usize = SYSTEM_CONTROL_INFO_SIZE;
const ARM11_LOCAL_SYSTEM_CAPABILITIES_FLAG0_OFFSET: usize = 0x0E;
const IDEAL_PROCESSOR_MASK: u8 = 0b0000_0011;
const AFFINITY_MASK_MASK: u8 = 0b0000_1100;
const AFFINITY_MASK_SHIFT: u32 = 2;
const ARM11_KERNEL_CAPABILITIES_OFFSET: usize = 0x170;
const ARM11_KERNEL_CAPABILITIES_SIZE: usize = 0x80;
const ARM11_KERNEL_DESCRIPTOR_COUNT: usize = 28;
const ARM11_KERNEL_DESCRIPTOR_BYTES: usize = ARM11_KERNEL_DESCRIPTOR_COUNT * 4;
const SVC_MASK_TABLE_COUNT: usize = 8;
const SVCS_PER_MASK_TABLE: u32 = 24;
const INTERRUPT_DESCRIPTOR_MASK: u32 = 0xF000_0000;
const INTERRUPT_DESCRIPTOR: u32 = 0xE000_0000;
const SVC_MASK_DESCRIPTOR_MASK: u32 = 0xF800_0000;
const SVC_MASK_DESCRIPTOR: u32 = 0xF000_0000;
const KERNEL_VERSION_DESCRIPTOR_MASK: u32 = 0xFE00_0000;
const KERNEL_VERSION_DESCRIPTOR: u32 = 0xFC00_0000;
const HANDLE_TABLE_DESCRIPTOR_MASK: u32 = 0xFF00_0000;
const HANDLE_TABLE_DESCRIPTOR: u32 = 0xFE00_0000;
const KERNEL_FLAGS_DESCRIPTOR_MASK: u32 = 0xFF80_0000;
const KERNEL_FLAGS_DESCRIPTOR: u32 = 0xFF00_0000;
const IO_STATIC_RANGE_DESCRIPTOR_MASK: u32 = 0xFFE0_0000;
const IO_STATIC_RANGE_DESCRIPTOR: u32 = 0xFF80_0000;
const IO_PAGE_DESCRIPTOR_MASK: u32 = 0xFFF0_0000;
const IO_PAGE_DESCRIPTOR: u32 = 0xFFE0_0000;
const HANDLE_TABLE_SIZE_MASK: u32 = 0x0007_FFFF;
const KERNEL_FLAGS_MASK: u32 = 0x0000_3FFF;
const MEMORY_TYPE_MASK: u16 = 0x0F00;
const MEMORY_TYPE_SHIFT: u32 = 8;

/// One ARM11 code-set descriptor from the System Control Info.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodeSetInfo {
    /// Virtual address at which the segment is mapped.
    pub address: u32,
    /// Number of 0x1000-byte pages reserved for the segment.
    pub physical_size_pages: u32,
    /// Number of initialized bytes stored in ExeFS.
    pub size_bytes: u32,
}

impl CodeSetInfo {
    /// Returns the reserved physical size in bytes, if it does not overflow.
    pub fn physical_size_bytes(self) -> Option<u64> {
        u64::from(self.physical_size_pages).checked_mul(CODE_PAGE_SIZE)
    }

    /// Returns the exclusive end of the reserved virtual range, if representable.
    pub fn end_address(self) -> Option<u32> {
        self.physical_size_bytes()
            .and_then(|size| u32::try_from(size).ok())
            .and_then(|size| self.address.checked_add(size))
    }
}

/// Page-aligned byte ranges used to split the ExeFS code image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeFileLayout {
    /// Page-aligned text segment length in the ExeFS code file.
    pub text_size_bytes: usize,
    /// Page-aligned read-only segment length in the ExeFS code file.
    pub read_only_size_bytes: usize,
    /// Page-aligned initialized data segment length in the ExeFS code file.
    pub data_size_bytes: usize,
    /// Page-aligned writable allocation length for initialized data plus BSS.
    pub data_memory_size_bytes: usize,
    /// Total expected decompressed ExeFS code-file length.
    pub total_size_bytes: usize,
}

/// ARM11 FCRAM memory region assigned to a process by its kernel capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm11MemoryType {
    /// Application memory region (games and ordinary applications).
    Application,
    /// System memory region (system applications).
    System,
    /// Base memory region (system modules).
    Base,
    /// A memory type value not yet modeled by Aceris.
    Unknown(u8),
}

/// One parsed ARM11 kernel capability descriptor from an NCCH Access Control Info.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm11KernelCapabilityDescriptor {
    InterruptInfo { raw: u32 },
    SystemCallMask { table_index: u8, mask: u32 },
    KernelReleaseVersion { major: u8, minor: u8 },
    HandleTableSize { entries: u32 },
    KernelFlags { flags: u16 },
    IoStaticAddressRange { raw: u32, bit20: bool },
    IoMemoryPage { page_index: u32, read_only: bool },
    Unknown { raw: u32 },
}

/// Typed view of the 28 ARM11 kernel capability words stored in the NCCH ACI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arm11KernelCapabilities {
    descriptors: Vec<Arm11KernelCapabilityDescriptor>,
    syscall_masks: [Option<u32>; SVC_MASK_TABLE_COUNT],
    duplicate_syscall_masks: [bool; SVC_MASK_TABLE_COUNT],
    kernel_release_version: Option<(u8, u8)>,
    handle_table_size: Option<u32>,
    duplicate_handle_table_size: bool,
    kernel_flags: Option<u16>,
    duplicate_kernel_flags: bool,
}

impl Arm11KernelCapabilities {
    /// Parses the 28 little-endian ARM11 kernel capability descriptors.
    pub fn parse(access_control_info: &[u8; ACCESS_CONTROL_INFO_SIZE]) -> Self {
        let start = ARM11_KERNEL_CAPABILITIES_OFFSET;
        let end = start + ARM11_KERNEL_DESCRIPTOR_BYTES;
        let mut parsed = Self::default();

        for bytes in access_control_info[start..end].chunks_exact(4) {
            let raw = u32::from_le_bytes(
                bytes
                    .try_into()
                    .expect("kernel capability descriptor is four bytes"),
            );
            if raw == 0 {
                continue;
            }

            let descriptor = if raw & INTERRUPT_DESCRIPTOR_MASK == INTERRUPT_DESCRIPTOR {
                Arm11KernelCapabilityDescriptor::InterruptInfo { raw }
            } else if raw & SVC_MASK_DESCRIPTOR_MASK == SVC_MASK_DESCRIPTOR {
                let table_index = ((raw >> 24) & 0x7) as u8;
                let mask = raw & 0x00FF_FFFF;
                let index = usize::from(table_index);
                if parsed.syscall_masks[index].is_some() {
                    parsed.duplicate_syscall_masks[index] = true;
                } else {
                    parsed.syscall_masks[index] = Some(mask);
                }
                Arm11KernelCapabilityDescriptor::SystemCallMask { table_index, mask }
            } else if raw & KERNEL_VERSION_DESCRIPTOR_MASK == KERNEL_VERSION_DESCRIPTOR {
                let major = ((raw >> 8) & 0xFF) as u8;
                let minor = (raw & 0xFF) as u8;
                parsed.kernel_release_version = Some((major, minor));
                Arm11KernelCapabilityDescriptor::KernelReleaseVersion { major, minor }
            } else if raw & HANDLE_TABLE_DESCRIPTOR_MASK == HANDLE_TABLE_DESCRIPTOR {
                let entries = raw & HANDLE_TABLE_SIZE_MASK;
                if parsed.handle_table_size.is_some() {
                    parsed.duplicate_handle_table_size = true;
                } else {
                    parsed.handle_table_size = Some(entries);
                }
                Arm11KernelCapabilityDescriptor::HandleTableSize { entries }
            } else if raw & KERNEL_FLAGS_DESCRIPTOR_MASK == KERNEL_FLAGS_DESCRIPTOR {
                let flags = (raw & KERNEL_FLAGS_MASK) as u16;
                if parsed.kernel_flags.is_some() {
                    parsed.duplicate_kernel_flags = true;
                } else {
                    parsed.kernel_flags = Some(flags);
                }
                Arm11KernelCapabilityDescriptor::KernelFlags { flags }
            } else if raw & IO_STATIC_RANGE_DESCRIPTOR_MASK == IO_STATIC_RANGE_DESCRIPTOR {
                Arm11KernelCapabilityDescriptor::IoStaticAddressRange {
                    raw,
                    bit20: raw & (1 << 20) != 0,
                }
            } else if raw & IO_PAGE_DESCRIPTOR_MASK == IO_PAGE_DESCRIPTOR {
                Arm11KernelCapabilityDescriptor::IoMemoryPage {
                    page_index: raw & 0x000F_FFFF,
                    read_only: raw & (1 << 20) != 0,
                }
            } else {
                Arm11KernelCapabilityDescriptor::Unknown { raw }
            };
            parsed.descriptors.push(descriptor);
        }
        parsed
    }

    pub fn descriptors(&self) -> &[Arm11KernelCapabilityDescriptor] {
        &self.descriptors
    }

    /// Checks the process' explicit SVC mask. Missing/duplicate tables fail closed.
    pub fn allows_svc(&self, number: u32) -> bool {
        if number >= SVC_MASK_TABLE_COUNT as u32 * SVCS_PER_MASK_TABLE {
            return false;
        }
        let table = (number / SVCS_PER_MASK_TABLE) as usize;
        let bit = number % SVCS_PER_MASK_TABLE;
        !self.duplicate_syscall_masks[table]
            && self.syscall_masks[table].is_some_and(|mask| mask & (1 << bit) != 0)
    }

    pub const fn syscall_masks(&self) -> &[Option<u32>; SVC_MASK_TABLE_COUNT] {
        &self.syscall_masks
    }

    pub const fn kernel_release_version(&self) -> Option<(u8, u8)> {
        self.kernel_release_version
    }

    /// Returns zero for duplicate descriptors so ambiguous limits fail closed.
    pub const fn handle_table_size(&self) -> Option<u32> {
        if self.duplicate_handle_table_size {
            Some(0)
        } else {
            self.handle_table_size
        }
    }

    pub const fn kernel_flags(&self) -> Option<u16> {
        if self.duplicate_kernel_flags {
            None
        } else {
            self.kernel_flags
        }
    }
}

/// Parsed System Control Info and raw Access Control Info from an NCCH exheader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NcchExtendedHeader {
    /// Eight-byte application title field.
    pub application_title: [u8; 8],
    /// Raw System Control Info flag byte. Bit 0 marks compressed ExeFS/.code.
    pub flags: u8,
    pub remaster_version: u16,
    pub text_code_set: CodeSetInfo,
    pub stack_size_bytes: u32,
    pub read_only_code_set: CodeSetInfo,
    pub data_code_set: CodeSetInfo,
    pub bss_size_bytes: u32,
    /// Up to 48 dependent title/program IDs; zero entries are unused.
    pub dependencies: [u64; DEPENDENCY_COUNT],
    pub save_data_size_bytes: u64,
    pub jump_id: u64,
    /// Raw 0x200-byte Access Control Info, retained for later validation.
    pub access_control_info: [u8; ACCESS_CONTROL_INFO_SIZE],
}

impl NcchExtendedHeader {
    /// Returns the process' ideal ARM11 processor ID encoded in ACI Flag0 bits 0-1.
    ///
    /// This is the ExHeader default used by CreateThread when processor_id is -2;
    /// it is not a guarantee that the selected core is available in this emulator.
    pub const fn ideal_processor_id(&self) -> u8 {
        self.access_control_info[ARM11_LOCAL_SYSTEM_CAPABILITIES_FLAG0_OFFSET]
            & IDEAL_PROCESSOR_MASK
    }

    /// Returns the two-bit ARM11 affinity mask encoded in ACI Flag0 bits 2-3.
    pub const fn affinity_mask(&self) -> u8 {
        (self.access_control_info[ARM11_LOCAL_SYSTEM_CAPABILITIES_FLAG0_OFFSET]
            & AFFINITY_MASK_MASK)
            >> AFFINITY_MASK_SHIFT
    }
}

impl NcchExtendedHeader {
    /// Parses the first 0x400 bytes of an extended header.
    pub fn parse(data: &[u8]) -> Result<Self, ExtendedHeaderError> {
        if data.len() < EXTENDED_HEADER_SIZE {
            return Err(truncated(data));
        }

        let application_title = read_array::<8>(data, 0).ok_or_else(|| truncated(data))?;
        let flags = *data.get(FLAGS_OFFSET).ok_or_else(|| truncated(data))?;
        let remaster_version =
            read_u16_le(data, REMASTER_VERSION_OFFSET).ok_or_else(|| truncated(data))?;
        let text_code_set =
            read_code_set_info(data, TEXT_CODE_SET_OFFSET).ok_or_else(|| truncated(data))?;
        let stack_size_bytes =
            read_u32_le(data, STACK_SIZE_OFFSET).ok_or_else(|| truncated(data))?;
        let read_only_code_set =
            read_code_set_info(data, READ_ONLY_CODE_SET_OFFSET).ok_or_else(|| truncated(data))?;
        let data_code_set =
            read_code_set_info(data, DATA_CODE_SET_OFFSET).ok_or_else(|| truncated(data))?;
        let bss_size_bytes = read_u32_le(data, BSS_SIZE_OFFSET).ok_or_else(|| truncated(data))?;

        let mut dependencies = [0u64; DEPENDENCY_COUNT];
        for (index, dependency) in dependencies.iter_mut().enumerate() {
            *dependency = read_u64_le(data, DEPENDENCIES_OFFSET + index * 8)
                .ok_or_else(|| truncated(data))?;
        }

        let save_data_size_bytes =
            read_u64_le(data, SAVE_DATA_SIZE_OFFSET).ok_or_else(|| truncated(data))?;
        let jump_id = read_u64_le(data, JUMP_ID_OFFSET).ok_or_else(|| truncated(data))?;
        let access_control_info =
            read_array::<ACCESS_CONTROL_INFO_SIZE>(data, ACCESS_CONTROL_INFO_OFFSET)
                .ok_or_else(|| truncated(data))?;

        Ok(Self {
            application_title,
            flags,
            remaster_version,
            text_code_set,
            stack_size_bytes,
            read_only_code_set,
            data_code_set,
            bss_size_bytes,
            dependencies,
            save_data_size_bytes,
            jump_id,
            access_control_info,
        })
    }

    /// Reads exactly 0x400 bytes from the current reader position.
    pub fn parse_reader<R: Read>(reader: &mut R) -> Result<Self, ExtendedHeaderError> {
        let mut data = [0u8; EXTENDED_HEADER_SIZE];
        reader
            .read_exact(&mut data)
            .map_err(|error| ExtendedHeaderError::ReaderFailure(error.to_string()))?;
        Self::parse(&data)
    }

    /// Calculates the page-aligned text, read-only, and initialized-data ranges.
    ///
    /// Nintendo's process loader rounds each initialized code-set size up to
    /// a 0x1000-byte page when splitting ExeFS/.code. BSS is not stored in that
    /// file and remains separately described by bss_size_bytes.
    pub fn code_file_layout(&self) -> Option<CodeFileLayout> {
        let text_size_bytes = page_aligned_size(self.text_code_set.size_bytes)?;
        let read_only_size_bytes = page_aligned_size(self.read_only_code_set.size_bytes)?;
        let data_size_bytes = page_aligned_size(self.data_code_set.size_bytes)?;
        let data_with_bss_size = self
            .data_code_set
            .size_bytes
            .checked_add(self.bss_size_bytes)?;
        let data_memory_size_bytes = page_aligned_size(data_with_bss_size)?;

        if u64::try_from(text_size_bytes).ok()? > self.text_code_set.physical_size_bytes()?
            || u64::try_from(read_only_size_bytes).ok()?
                > self.read_only_code_set.physical_size_bytes()?
            // The .bss is zero-filled memory and is not part of the physical
            // region stored in the file, so only the file-backed data size is
            // bounded here (homebrew such as Lua Player Plus declares it so).
            || u64::try_from(data_size_bytes).ok()?
                > self.data_code_set.physical_size_bytes()?
            || self.text_code_set.end_address().is_none()
            || self.read_only_code_set.end_address().is_none()
            || self.data_code_set.end_address().is_none()
        {
            return None;
        }

        let total_size_bytes = text_size_bytes
            .checked_add(read_only_size_bytes)?
            .checked_add(data_size_bytes)?;

        Some(CodeFileLayout {
            text_size_bytes,
            read_only_size_bytes,
            data_size_bytes,
            data_memory_size_bytes,
            total_size_bytes,
        })
    }

    /// Returns true when the extended header requests ExeFS/.code decompression.
    pub const fn compresses_exefs_code(&self) -> bool {
        self.flags & 0x01 != 0
    }

    /// Returns parsed ARM11 kernel capabilities from the ACI.
    pub fn arm11_kernel_capabilities(&self) -> Arm11KernelCapabilities {
        Arm11KernelCapabilities::parse(&self.access_control_info)
    }

    /// Returns the ARM11 process memory region from its kernel flags descriptor.
    /// Missing or ambiguous flags use the conservative APPLICATION default.
    pub fn arm11_memory_type(&self) -> Arm11MemoryType {
        let Some(flags) = self.arm11_kernel_capabilities().kernel_flags() else {
            return Arm11MemoryType::Application;
        };
        let value = ((flags & MEMORY_TYPE_MASK) >> MEMORY_TYPE_SHIFT) as u8;
        match value {
            0 | 1 => Arm11MemoryType::Application,
            2 => Arm11MemoryType::System,
            3 => Arm11MemoryType::Base,
            other => Arm11MemoryType::Unknown(other),
        }
    }

    /// Returns true when the title is marked as an SD application.
    pub const fn is_sd_application(&self) -> bool {
        self.flags & 0x02 != 0
    }
}

/// Errors reported while parsing an NCCH extended header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtendedHeaderError {
    HeaderTruncated { actual_size: usize },
    ReaderFailure(String),
}

impl fmt::Display for ExtendedHeaderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeaderTruncated { actual_size } => write!(
                formatter,
                "NCCH extended header is truncated: {actual_size} bytes available, need at least {EXTENDED_HEADER_SIZE}"
            ),
            Self::ReaderFailure(reason) => {
                write!(formatter, "could not read NCCH extended header: {reason}")
            }
        }
    }
}

impl std::error::Error for ExtendedHeaderError {}

fn page_aligned_size(size_bytes: u32) -> Option<usize> {
    let size = u64::from(size_bytes).checked_add(CODE_PAGE_SIZE - 1)?;
    usize::try_from(size & !(CODE_PAGE_SIZE - 1)).ok()
}

fn truncated(data: &[u8]) -> ExtendedHeaderError {
    ExtendedHeaderError::HeaderTruncated {
        actual_size: data.len(),
    }
}

fn read_code_set_info(data: &[u8], offset: usize) -> Option<CodeSetInfo> {
    Some(CodeSetInfo {
        address: read_u32_le(data, offset)?,
        physical_size_pages: read_u32_le(data, offset + 4)?,
        size_bytes: read_u32_le(data, offset + 8)?,
    })
}

fn read_array<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..offset.checked_add(N)?)?.try_into().ok()
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    read_array::<2>(data, offset).map(u16::from_le_bytes)
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    read_array::<4>(data, offset).map(u32::from_le_bytes)
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    read_array::<8>(data, offset).map(u64::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u16(data: &mut [u8], offset: usize, value: u16) {
        data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u32(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u64(data: &mut [u8], offset: usize, value: u64) {
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn valid_extended_header() -> Vec<u8> {
        let mut data = vec![0; EXTENDED_HEADER_SIZE];
        data[..8].copy_from_slice(b"ACERIS!!");
        data[FLAGS_OFFSET] = 0x03;
        write_u16(&mut data, REMASTER_VERSION_OFFSET, 7);

        write_u32(&mut data, TEXT_CODE_SET_OFFSET, 0x0010_0000);
        write_u32(&mut data, TEXT_CODE_SET_OFFSET + 4, 2);
        write_u32(&mut data, TEXT_CODE_SET_OFFSET + 8, 0x1800);
        write_u32(&mut data, STACK_SIZE_OFFSET, 0x4000);

        write_u32(&mut data, READ_ONLY_CODE_SET_OFFSET, 0x0010_3000);
        write_u32(&mut data, READ_ONLY_CODE_SET_OFFSET + 4, 1);
        write_u32(&mut data, READ_ONLY_CODE_SET_OFFSET + 8, 0x800);

        write_u32(&mut data, DATA_CODE_SET_OFFSET, 0x0010_4000);
        write_u32(&mut data, DATA_CODE_SET_OFFSET + 4, 3);
        write_u32(&mut data, DATA_CODE_SET_OFFSET + 8, 0x1000);
        write_u32(&mut data, BSS_SIZE_OFFSET, 0x2000);

        write_u64(&mut data, DEPENDENCIES_OFFSET, 0x0004_0000_1234_5678);
        write_u64(&mut data, SAVE_DATA_SIZE_OFFSET, 0x20000);
        write_u64(&mut data, JUMP_ID_OFFSET, 0x0004_0000_8765_4321);
        data[ACCESS_CONTROL_INFO_OFFSET..].fill(0xA5);
        data
    }

    #[test]
    fn parses_system_control_and_access_control_info() {
        let header = NcchExtendedHeader::parse(&valid_extended_header()).unwrap();

        assert_eq!(&header.application_title, b"ACERIS!!");
        assert!(header.compresses_exefs_code());
        assert!(header.is_sd_application());
        assert_eq!(header.remaster_version, 7);
        assert_eq!(
            header.text_code_set,
            CodeSetInfo {
                address: 0x0010_0000,
                physical_size_pages: 2,
                size_bytes: 0x1800,
            }
        );
        assert_eq!(header.text_code_set.physical_size_bytes(), Some(0x2000));
        assert_eq!(header.text_code_set.end_address(), Some(0x0010_2000));
        assert_eq!(header.stack_size_bytes, 0x4000);
        assert_eq!(header.read_only_code_set.size_bytes, 0x800);
        assert_eq!(header.data_code_set.address, 0x0010_4000);
        assert_eq!(header.bss_size_bytes, 0x2000);
        assert_eq!(header.dependencies[0], 0x0004_0000_1234_5678);
        assert_eq!(header.save_data_size_bytes, 0x20000);
        assert_eq!(header.jump_id, 0x0004_0000_8765_4321);
        assert!(header.access_control_info.iter().all(|byte| *byte == 0xA5));
    }

    #[test]
    fn parses_ideal_processor_and_affinity_mask_from_access_control_flag0() {
        let mut data = valid_extended_header();
        data[ACCESS_CONTROL_INFO_OFFSET + ARM11_LOCAL_SYSTEM_CAPABILITIES_FLAG0_OFFSET] =
            (2 << AFFINITY_MASK_SHIFT) as u8 | 1;
        let header = NcchExtendedHeader::parse(&data).unwrap();

        assert_eq!(header.ideal_processor_id(), 1);
        assert_eq!(header.affinity_mask(), 2);
    }

    #[test]
    fn rounds_code_file_segments_to_page_boundaries() {
        let header = NcchExtendedHeader::parse(&valid_extended_header()).unwrap();

        assert_eq!(
            header.code_file_layout(),
            Some(CodeFileLayout {
                text_size_bytes: 0x2000,
                read_only_size_bytes: 0x1000,
                data_size_bytes: 0x1000,
                data_memory_size_bytes: 0x3000,
                total_size_bytes: 0x4000,
            })
        );
    }

    #[test]
    fn decodes_arm11_memory_type_from_other_capabilities_descriptor() {
        let cases: [(u32, Arm11MemoryType); 5] = [
            (0, Arm11MemoryType::Application),
            (1, Arm11MemoryType::Application),
            (2, Arm11MemoryType::System),
            (3, Arm11MemoryType::Base),
            (7, Arm11MemoryType::Unknown(7)),
        ];

        for (encoded, expected) in cases {
            let mut data = valid_extended_header();
            let descriptor = KERNEL_FLAGS_DESCRIPTOR | (encoded << MEMORY_TYPE_SHIFT);
            write_u32(
                &mut data,
                ACCESS_CONTROL_INFO_OFFSET + ARM11_KERNEL_CAPABILITIES_OFFSET,
                descriptor,
            );
            let header = NcchExtendedHeader::parse(&data).unwrap();
            assert_eq!(header.arm11_memory_type(), expected);
        }
    }

    #[test]
    fn missing_memory_type_descriptor_defaults_to_application() {
        let mut data = valid_extended_header();
        data[ACCESS_CONTROL_INFO_OFFSET + ARM11_KERNEL_CAPABILITIES_OFFSET
            ..ACCESS_CONTROL_INFO_OFFSET
                + ARM11_KERNEL_CAPABILITIES_OFFSET
                + ARM11_KERNEL_CAPABILITIES_SIZE]
            .fill(0);
        let header = NcchExtendedHeader::parse(&data).unwrap();
        assert_eq!(header.arm11_memory_type(), Arm11MemoryType::Application);
    }

    #[test]
    fn parses_svc_masks_across_all_eight_tables_and_fails_closed_for_missing_bits() {
        let mut aci = [0; ACCESS_CONTROL_INFO_SIZE];
        let base = ARM11_KERNEL_CAPABILITIES_OFFSET;
        write_u32(&mut aci, base, 0xF000_0001);
        write_u32(&mut aci, base + 4, 0xF100_0001);
        write_u32(&mut aci, base + 8, 0xF780_0000);

        let parsed = Arm11KernelCapabilities::parse(&aci);
        assert!(parsed.allows_svc(0));
        assert!(!parsed.allows_svc(1));
        assert!(parsed.allows_svc(24));
        assert!(parsed.allows_svc(191));
        assert!(!parsed.allows_svc(48));
        assert!(!parsed.allows_svc(192));
        assert_eq!(parsed.syscall_masks()[0], Some(1));
        assert_eq!(parsed.syscall_masks()[1], Some(1));
        assert_eq!(parsed.syscall_masks()[7], Some(0x0080_0000));
    }

    #[test]
    fn duplicate_svc_mask_tables_are_ambiguous_and_do_not_grant_access() {
        let mut aci = [0; ACCESS_CONTROL_INFO_SIZE];
        let base = ARM11_KERNEL_CAPABILITIES_OFFSET;
        write_u32(&mut aci, base, 0xF000_00FF);
        write_u32(&mut aci, base + 4, 0xF000_0001);

        let parsed = Arm11KernelCapabilities::parse(&aci);
        assert!(!parsed.allows_svc(0));
        assert_eq!(parsed.syscall_masks()[0], Some(0xFF));
        assert_eq!(
            parsed.descriptors(),
            &[
                Arm11KernelCapabilityDescriptor::SystemCallMask {
                    table_index: 0,
                    mask: 0xFF,
                },
                Arm11KernelCapabilityDescriptor::SystemCallMask {
                    table_index: 0,
                    mask: 1,
                },
            ]
        );
    }

    #[test]
    fn parses_kernel_version_handle_limit_flags_and_preserves_io_descriptors() {
        let mut aci = [0; ACCESS_CONTROL_INFO_SIZE];
        let base = ARM11_KERNEL_CAPABILITIES_OFFSET;
        write_u32(&mut aci, base, 0xFC00_0B02);
        write_u32(&mut aci, base + 4, 0xFE00_1234);
        write_u32(&mut aci, base + 8, 0xFF00_023F);
        write_u32(&mut aci, base + 12, 0xFF90_0123);
        write_u32(&mut aci, base + 16, 0xFFE0_0456);
        write_u32(&mut aci, base + 20, 0x1234_5678);

        let parsed = Arm11KernelCapabilities::parse(&aci);
        assert_eq!(parsed.kernel_release_version(), Some((11, 2)));
        assert_eq!(parsed.handle_table_size(), Some(0x1234));
        assert_eq!(parsed.kernel_flags(), Some(0x23F));
        assert!(
            parsed
                .descriptors()
                .contains(&Arm11KernelCapabilityDescriptor::IoStaticAddressRange {
                    raw: 0xFF90_0123,
                    bit20: true,
                })
        );
        assert!(
            parsed
                .descriptors()
                .contains(&Arm11KernelCapabilityDescriptor::IoMemoryPage {
                    page_index: 0x456,
                    read_only: false,
                })
        );
        assert!(
            parsed
                .descriptors()
                .contains(&Arm11KernelCapabilityDescriptor::Unknown { raw: 0x1234_5678 })
        );
    }

    #[test]
    fn memory_type_comes_from_kernel_flags_not_other_ff_descriptors() {
        let mut data = valid_extended_header();
        let base = ACCESS_CONTROL_INFO_OFFSET + ARM11_KERNEL_CAPABILITIES_OFFSET;
        write_u32(&mut data, base, 0xFF90_0000);
        write_u32(&mut data, base + 4, 0xFF00_0200);

        let header = NcchExtendedHeader::parse(&data).unwrap();
        assert_eq!(header.arm11_memory_type(), Arm11MemoryType::System);
    }

    #[test]
    fn rejects_a_truncated_extended_header() {
        assert_eq!(
            NcchExtendedHeader::parse(&[0; EXTENDED_HEADER_SIZE - 1]),
            Err(ExtendedHeaderError::HeaderTruncated {
                actual_size: EXTENDED_HEADER_SIZE - 1,
            })
        );
    }

    #[test]
    fn parses_extended_header_from_a_reader() {
        let data = valid_extended_header();
        let parsed = NcchExtendedHeader::parse_reader(&mut std::io::Cursor::new(data)).unwrap();
        assert!(parsed.compresses_exefs_code());
    }
}
