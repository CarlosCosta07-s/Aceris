//! PICA200 vertex-array layout decoding and raw attribute fetching.
//!
//! Component payloads remain raw little-endian bits. Numeric conversion and
//! vertex-shader execution are intentionally separate stages.
//!
//! The physical base passed to read_vertex must already be a decoded byte
//! address. This module does not guess GPU register address units or implement
//! DMA/address translation.

use super::{
    GpuAddressSpaceError, GpuDmaAddressSpace, GpuPhysicalMemory, GpuPhysicalMemoryError, Pica200,
};

pub const REG_ATTRIBBUFFERS_LOC: u16 = 0x200;
pub const REG_ATTRIBBUFFERS_FORMAT_LOW: u16 = 0x201;
pub const REG_ATTRIBBUFFERS_FORMAT_HIGH: u16 = 0x202;
pub const REG_ATTRIBBUFFER0_OFFSET: u16 = 0x203;
pub const MAX_VERTEX_ATTRIBUTES: usize = 12;
pub const MAX_VERTEX_ARRAYS: usize = 12;
pub const MAX_COMPONENTS_PER_ARRAY: usize = 12;
pub const MAX_COMPONENTS_PER_ATTRIBUTE: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttributeDataType {
    SignedByte,
    UnsignedByte,
    SignedShort,
    Float,
}

impl AttributeDataType {
    fn decode(bits: u32) -> Self {
        match bits & 0x3 {
            0 => Self::SignedByte,
            1 => Self::UnsignedByte,
            2 => Self::SignedShort,
            _ => Self::Float,
        }
    }

    /// Converts a raw scalar according to the PICA200 type and bit width.
    ///
    /// Integer values are converted numerically, without implicit
    /// normalization. Float24 uses the PICA200 1.7.16 encoding.
    pub fn decode_component(
        self,
        bit_width: AttributeBitWidth,
        raw_bits: u32,
        attribute: usize,
    ) -> Result<f32, VertexInputError> {
        let width = bit_width.bits();
        let mask = if width == 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };
        let raw_bits = raw_bits & mask;
        let value = match self {
            Self::SignedByte | Self::SignedShort => {
                let shift = 32 - u32::from(width);
                ((raw_bits << shift) as i32 >> shift) as f32
            }
            Self::UnsignedByte => raw_bits as f32,
            Self::Float => match bit_width {
                AttributeBitWidth::Bits24 => {
                    super::fixed_attribute::Float24::from_bits(raw_bits).to_f32()
                }
                AttributeBitWidth::Bits32 => f32::from_bits(raw_bits),
                AttributeBitWidth::Bits8 | AttributeBitWidth::Bits16 => {
                    return Err(VertexInputError::UnsupportedFloatWidth {
                        attribute,
                        width_bits: width,
                    });
                }
            },
        };
        Ok(value)
    }
}

/// Bit width of one scalar component as encoded in the format nibble.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttributeBitWidth {
    Bits8,
    Bits16,
    Bits24,
    Bits32,
}

impl AttributeBitWidth {
    pub const fn bits(self) -> u8 {
        match self {
            Self::Bits8 => 8,
            Self::Bits16 => 16,
            Self::Bits24 => 24,
            Self::Bits32 => 32,
        }
    }

    pub const fn byte_width(self) -> usize {
        (self.bits() / 8) as usize
    }
}

/// Format of one PICA200 vertex attribute.
///
/// Each 4-bit descriptor stores a 2-bit scalar type and a 2-bit component
/// width. The number of components actually supplied for an attribute is
/// determined by how many array component selectors reference that attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexAttributeFormat {
    pub data_type: AttributeDataType,
    pub bit_width: AttributeBitWidth,
}

impl VertexAttributeFormat {
    fn decode(field: u32) -> Self {
        // Bits 0-1 select the scalar type and bits 2-3 hold the number of
        // components minus one (libctru `GPU_ATTRIBFMT`); the scalar width
        // follows from the type alone. The component count that is actually
        // fetched comes from the array component selectors.
        let data_type = AttributeDataType::decode(field);
        let bit_width = match data_type {
            AttributeDataType::SignedByte | AttributeDataType::UnsignedByte => {
                AttributeBitWidth::Bits8
            }
            AttributeDataType::SignedShort => AttributeBitWidth::Bits16,
            AttributeDataType::Float => AttributeBitWidth::Bits32,
        };
        Self {
            data_type,
            bit_width,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawVertexAttribute {
    pub format: VertexAttributeFormat,
    pub components: [u32; MAX_COMPONENTS_PER_ATTRIBUTE],
    pub component_count: u8,
}

impl RawVertexAttribute {
    fn new(format: VertexAttributeFormat) -> Self {
        Self {
            format,
            components: [0; MAX_COMPONENTS_PER_ATTRIBUTE],
            component_count: 0,
        }
    }

    fn push(&mut self, attribute: usize, value: u32) -> Result<(), VertexInputError> {
        let index = usize::from(self.component_count);
        if index >= MAX_COMPONENTS_PER_ATTRIBUTE {
            return Err(VertexInputError::TooManyComponentsForAttribute {
                attribute,
                count: index + 1,
            });
        }
        self.components[index] = value;
        self.component_count += 1;
        Ok(())
    }

    /// Converts the fetched integer/float bit patterns into shader-ready f32s.
    pub fn to_numeric(&self, attribute: usize) -> Result<NumericVertexAttribute, VertexInputError> {
        let mut components = [0.0; MAX_COMPONENTS_PER_ATTRIBUTE];
        for (index, component) in self.components[..usize::from(self.component_count)]
            .iter()
            .copied()
            .enumerate()
        {
            components[index] = self.format.data_type.decode_component(
                self.format.bit_width,
                component,
                attribute,
            )?;
        }
        Ok(NumericVertexAttribute {
            format: self.format,
            components,
            component_count: self.component_count,
        })
    }
}

/// One attribute after scalar conversion, ready to be supplied to a vertex shader.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumericVertexAttribute {
    pub format: VertexAttributeFormat,
    pub components: [f32; MAX_COMPONENTS_PER_ATTRIBUTE],
    pub component_count: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawVertexInput {
    pub attributes: [Option<RawVertexAttribute>; MAX_VERTEX_ATTRIBUTES],
    /// Fixed attributes are preserved as a mask; their separate float24
    /// registers are not decoded by this raw-array reader.
    pub fixed_attribute_mask: u16,
}

impl RawVertexInput {
    fn new(mask: u16) -> Self {
        Self {
            attributes: [None; MAX_VERTEX_ATTRIBUTES],
            fixed_attribute_mask: mask,
        }
    }
}

impl RawVertexInput {
    /// Converts all fetched array attributes while preserving the fixed mask.
    pub fn to_numeric(&self) -> Result<NumericVertexInput, VertexInputError> {
        let mut attributes = [None; MAX_VERTEX_ATTRIBUTES];
        for (index, attribute) in self.attributes.iter().copied().enumerate() {
            if let Some(attribute) = attribute {
                attributes[index] = Some(attribute.to_numeric(index)?);
            }
        }
        Ok(NumericVertexInput {
            attributes,
            fixed_attribute_mask: self.fixed_attribute_mask,
            resolved_fixed_attribute_mask: 0,
        })
    }
}

/// All vertex-array attributes after numeric scalar conversion.
#[derive(Clone, Debug, PartialEq)]
pub struct NumericVertexInput {
    pub attributes: [Option<NumericVertexAttribute>; MAX_VERTEX_ATTRIBUTES],
    pub fixed_attribute_mask: u16,
    /// Fixed attributes already resolved from GPUREG_FIXEDATTRIB_DATAi.
    pub resolved_fixed_attribute_mask: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ArrayComponent {
    attribute: Option<u8>,
    byte_offset: u8,
    byte_width: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VertexArrayLayout {
    base_offset: u32,
    stride_bytes: u8,
    minimum_record_size: u8,
    components: Vec<ArrayComponent>,
}

impl VertexArrayLayout {
    pub const fn base_offset(&self) -> u32 {
        self.base_offset
    }

    pub const fn stride_bytes(&self) -> u8 {
        self.stride_bytes
    }

    pub const fn minimum_record_size(&self) -> u8 {
        self.minimum_record_size
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PicaVertexInputLayout {
    formats: [VertexAttributeFormat; MAX_VERTEX_ATTRIBUTES],
    attribute_count: u8,
    fixed_attribute_mask: u16,
    arrays: Vec<VertexArrayLayout>,
}

/// Snapshot of the vertex-input registers decoded from a PICA200 register file.
///
/// The base address remains the raw value from GPUREG_ATTRIBBUFFERS_LOC. It
/// must not be treated as a host pointer or physical byte address until the
/// GPU address translation/DMA path has been implemented.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PicaVertexInputState {
    pub raw_base_address_register: u32,
    pub layout: PicaVertexInputLayout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VertexInputError {
    TooManyArrays {
        count: usize,
    },
    InvalidAttributeCount {
        count: usize,
    },
    MissingRegister {
        register: u16,
    },
    InvalidAttributeIndex {
        array: usize,
        attribute: usize,
        active_count: usize,
    },
    InvalidComponentCount {
        array: usize,
        count: usize,
    },
    TooManyComponentsForAttribute {
        attribute: usize,
        count: usize,
    },
    UnsupportedFloatWidth {
        attribute: usize,
        width_bits: u8,
    },
    InvalidStride {
        array: usize,
        calculated: usize,
        configured: usize,
    },
    AddressOverflow {
        base: u32,
        offset: u64,
    },
    PhysicalMemory(GpuPhysicalMemoryError),
    GpuAddressSpace(GpuAddressSpaceError),
}

impl std::fmt::Display for VertexInputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for VertexInputError {}

impl From<GpuPhysicalMemoryError> for VertexInputError {
    fn from(error: GpuPhysicalMemoryError) -> Self {
        Self::PhysicalMemory(error)
    }
}

impl From<GpuAddressSpaceError> for VertexInputError {
    fn from(error: GpuAddressSpaceError) -> Self {
        Self::GpuAddressSpace(error)
    }
}

impl Pica200 {
    /// Reads the current vertex-input register block and decodes its array layouts.
    ///
    /// Twelve array descriptors are read from the documented three-register
    /// sequence beginning at GPUREG_ATTRIBBUFFER0_OFFSET. The raw base-address
    /// register is returned unchanged so the caller must resolve it through the
    /// physical GPU address mapping before calling read_vertex.
    pub fn vertex_input_state(&self) -> Result<PicaVertexInputState, VertexInputError> {
        let read_register = |register: u16| {
            self.register(register)
                .ok_or(VertexInputError::MissingRegister { register })
        };

        let raw_base_address_register = read_register(REG_ATTRIBBUFFERS_LOC)?;
        let format_low = read_register(REG_ATTRIBBUFFERS_FORMAT_LOW)?;
        let format_high = read_register(REG_ATTRIBBUFFERS_FORMAT_HIGH)?;
        let mut arrays = Vec::with_capacity(MAX_VERTEX_ARRAYS);

        for array_index in 0..MAX_VERTEX_ARRAYS {
            let offset_register = REG_ATTRIBBUFFER0_OFFSET + (array_index as u16 * 3);
            arrays.push((
                read_register(offset_register)?,
                read_register(offset_register + 1)?,
                read_register(offset_register + 2)?,
            ));
        }

        let layout = PicaVertexInputLayout::from_registers(format_low, format_high, &arrays)?;
        Ok(PicaVertexInputState {
            raw_base_address_register,
            layout,
        })
    }
}

impl PicaVertexInputLayout {
    /// Decodes global format registers plus up to twelve array triplets.
    ///
    /// Each array tuple is (offset, config1, config2), ordered from array 0.
    /// The global vertex-array base is supplied later to read_vertex.
    pub fn from_registers(
        format_low: u32,
        format_high: u32,
        arrays: &[(u32, u32, u32)],
    ) -> Result<Self, VertexInputError> {
        if arrays.len() > MAX_VERTEX_ARRAYS {
            return Err(VertexInputError::TooManyArrays {
                count: arrays.len(),
            });
        }

        let attribute_count = (((format_high >> 28) & 0xF) + 1) as usize;
        if attribute_count > MAX_VERTEX_ATTRIBUTES {
            return Err(VertexInputError::InvalidAttributeCount {
                count: attribute_count,
            });
        }
        let fixed_attribute_mask = ((format_high >> 16) & 0x0FFF) as u16;
        let default_format = VertexAttributeFormat {
            data_type: AttributeDataType::SignedByte,
            bit_width: AttributeBitWidth::Bits8,
        };
        let mut formats = [default_format; MAX_VERTEX_ATTRIBUTES];
        // Components per attribute: bits 2-3 of each format nibble plus one.
        let mut format_component_counts = [1usize; MAX_VERTEX_ATTRIBUTES];

        for (index, format) in formats.iter_mut().enumerate() {
            let field = if index < 8 {
                (format_low >> (index * 4)) & 0xF
            } else {
                (format_high >> ((index - 8) * 4)) & 0xF
            };
            *format = VertexAttributeFormat::decode(field);
            format_component_counts[index] = ((field >> 2) & 0x3) as usize + 1;
        }

        let mut decoded_arrays = Vec::with_capacity(arrays.len());
        for (array_index, (offset, config1, config2)) in arrays.iter().copied().enumerate() {
            let component_count = ((config2 >> 28) & 0xF) as usize;
            let stride_bytes = ((config2 >> 16) & 0xFF) as usize;

            if component_count > MAX_COMPONENTS_PER_ARRAY {
                return Err(VertexInputError::InvalidComponentCount {
                    array: array_index,
                    count: component_count,
                });
            }
            if component_count == 0 {
                continue;
            }

            let mut components = Vec::with_capacity(component_count);
            let mut cursor = 0usize;
            let mut component_counts = [0usize; MAX_VERTEX_ATTRIBUTES];

            for component_index in 0..component_count {
                let code = if component_index < 8 {
                    ((config1 >> (component_index * 4)) & 0xF) as u8
                } else {
                    ((config2 >> ((component_index - 8) * 4)) & 0xF) as u8
                };

                if usize::from(code) < MAX_VERTEX_ATTRIBUTES {
                    let attribute = usize::from(code);
                    if attribute >= attribute_count {
                        return Err(VertexInputError::InvalidAttributeIndex {
                            array: array_index,
                            attribute,
                            active_count: attribute_count,
                        });
                    }

                    // A selector names a whole attribute: it contributes as
                    // many scalar components as its format declares.
                    let width = formats[attribute].bit_width.byte_width();
                    for _ in 0..format_component_counts[attribute] {
                        component_counts[attribute] += 1;
                        if component_counts[attribute] > MAX_COMPONENTS_PER_ATTRIBUTE {
                            return Err(VertexInputError::TooManyComponentsForAttribute {
                                attribute,
                                count: component_counts[attribute],
                            });
                        }
                        cursor = align_up(cursor, width);
                        components.push(ArrayComponent {
                            attribute: Some(code),
                            byte_offset: u8::try_from(cursor).map_err(|_| {
                                VertexInputError::InvalidComponentCount {
                                    array: array_index,
                                    count: component_count,
                                }
                            })?,
                            byte_width: width as u8,
                        });
                        cursor = cursor.checked_add(width).ok_or(
                            VertexInputError::InvalidComponentCount {
                                array: array_index,
                                count: component_count,
                            },
                        )?;
                    }
                } else {
                    let padding_bytes = match code {
                        12 => 4,
                        13 => 8,
                        14 => 12,
                        _ => 16,
                    };
                    cursor = align_up(cursor, 4);
                    components.push(ArrayComponent {
                        attribute: None,
                        byte_offset: u8::try_from(cursor).map_err(|_| {
                            VertexInputError::InvalidComponentCount {
                                array: array_index,
                                count: component_count,
                            }
                        })?,
                        byte_width: padding_bytes,
                    });
                    cursor = cursor.checked_add(padding_bytes as usize).ok_or(
                        VertexInputError::InvalidComponentCount {
                            array: array_index,
                            count: component_count,
                        },
                    )?;
                }
            }

            // The stride is the distance between records and may exceed the
            // decoded components (padding or unread data); only a stride
            // smaller than the decoded record would make records overlap.
            if cursor > stride_bytes {
                return Err(VertexInputError::InvalidStride {
                    array: array_index,
                    calculated: cursor,
                    configured: stride_bytes,
                });
            }

            decoded_arrays.push(VertexArrayLayout {
                base_offset: offset & 0x0FFF_FFFF,
                stride_bytes: stride_bytes as u8,
                minimum_record_size: cursor as u8,
                components,
            });
        }

        Ok(Self {
            formats,
            attribute_count: attribute_count as u8,
            fixed_attribute_mask,
            arrays: decoded_arrays,
        })
    }

    pub const fn attribute_count(&self) -> u8 {
        self.attribute_count
    }

    pub const fn fixed_attribute_mask(&self) -> u16 {
        self.fixed_attribute_mask
    }

    pub fn format(&self, attribute: usize) -> Option<VertexAttributeFormat> {
        if attribute < usize::from(self.attribute_count) {
            Some(self.formats[attribute])
        } else {
            None
        }
    }

    pub fn arrays(&self) -> &[VertexArrayLayout] {
        &self.arrays
    }

    /// Reads raw components for one vertex from each configured array.
    ///
    /// physical_base must already be a decoded byte address. This reader does
    /// not infer GPU register address units or implement DMA translation.
    pub fn read_vertex(
        &self,
        memory: &GpuPhysicalMemory,
        physical_base: u32,
        vertex_index: u32,
    ) -> Result<RawVertexInput, VertexInputError> {
        self.read_vertex_with_resolver(
            physical_base,
            vertex_index,
            |absolute, width| {
                let address =
                    u32::try_from(absolute).map_err(|_| VertexInputError::AddressOverflow {
                        base: physical_base,
                        offset: u64::from(u32::MAX) + 1,
                    })?;
                memory.validate_range(address, usize::from(width))?;
                Ok(address)
            },
            memory,
        )
    }

    /// Fetches one vertex through registered process-linear to GPU-physical mappings.
    ///
    /// Each component is translated and range-checked independently, so an
    /// attribute cannot silently read beyond the end of a registered mapping.
    pub fn read_vertex_via_dma(
        &self,
        memory: &GpuPhysicalMemory,
        address_space: &GpuDmaAddressSpace,
        linear_virtual_base: u32,
        vertex_index: u32,
    ) -> Result<RawVertexInput, VertexInputError> {
        self.read_vertex_with_resolver(
            linear_virtual_base,
            vertex_index,
            |absolute, width| {
                let address =
                    u32::try_from(absolute).map_err(|_| VertexInputError::AddressOverflow {
                        base: linear_virtual_base,
                        offset: u64::from(u32::MAX) + 1,
                    })?;
                Ok(address_space
                    .resolve_physical_range(memory, address, usize::from(width))?
                    .physical_address)
            },
            memory,
        )
    }

    fn read_vertex_with_resolver<F>(
        &self,
        base_address: u32,
        vertex_index: u32,
        mut resolve_address: F,
        memory: &GpuPhysicalMemory,
    ) -> Result<RawVertexInput, VertexInputError>
    where
        F: FnMut(u64, u8) -> Result<u32, VertexInputError>,
    {
        let mut output = RawVertexInput::new(self.fixed_attribute_mask);

        for array in &self.arrays {
            let stride_offset = u64::from(vertex_index)
                .checked_mul(u64::from(array.stride_bytes))
                .ok_or(VertexInputError::AddressOverflow {
                    base: base_address,
                    offset: u64::MAX,
                })?;
            let array_offset = u64::from(array.base_offset)
                .checked_add(stride_offset)
                .ok_or(VertexInputError::AddressOverflow {
                    base: base_address,
                    offset: u64::MAX,
                })?;

            for component in &array.components {
                let Some(attribute_code) = component.attribute else {
                    continue;
                };
                let relative_offset = array_offset
                    .checked_add(u64::from(component.byte_offset))
                    .ok_or(VertexInputError::AddressOverflow {
                        base: base_address,
                        offset: u64::MAX,
                    })?;
                let absolute_address = u64::from(base_address).checked_add(relative_offset).ok_or(
                    VertexInputError::AddressOverflow {
                        base: base_address,
                        offset: relative_offset,
                    },
                )?;
                let address = resolve_address(absolute_address, component.byte_width)?;

                let mut bytes = [0u8; 4];
                memory.read(address, &mut bytes[..usize::from(component.byte_width)])?;
                let raw_bits = u32::from_le_bytes(bytes);
                let attribute_index = usize::from(attribute_code);
                let attribute = output.attributes[attribute_index]
                    .get_or_insert_with(|| RawVertexAttribute::new(self.formats[attribute_index]));
                attribute.push(attribute_index, raw_bits)?;
            }
        }

        Ok(output)
    }
}

fn align_up(value: usize, alignment: usize) -> usize {
    let remainder = value % alignment;
    if remainder == 0 {
        value
    } else {
        value + alignment - remainder
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{FCRAM_BASE, VRAM_BASE};

    #[test]
    fn reads_global_and_twelve_array_registers_from_pica200() {
        let mut gpu = Pica200::new();
        gpu.write_register(REG_ATTRIBBUFFERS_LOC, 0x0123_4000)
            .unwrap();
        gpu.write_register(REG_ATTRIBBUFFERS_FORMAT_LOW, 1).unwrap();
        gpu.write_register(REG_ATTRIBBUFFERS_FORMAT_HIGH, (1 << 28) | (1 << 16))
            .unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET, 0x20).unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET + 1, 0).unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET + 2, (1 << 16) | (1 << 28))
            .unwrap();

        let state = gpu.vertex_input_state().unwrap();
        assert_eq!(state.raw_base_address_register, 0x0123_4000);
        assert_eq!(state.layout.attribute_count(), 2);
        assert_eq!(state.layout.fixed_attribute_mask(), 1);
        assert_eq!(state.layout.arrays().len(), 1);
        assert_eq!(state.layout.arrays()[0].base_offset(), 0x20);
        assert_eq!(state.layout.arrays()[0].stride_bytes(), 1);
    }

    #[test]
    fn decodes_twelve_global_formats_and_fixed_attribute_mask() {
        let format_low = 0x7654_3210;
        let format_high = 0x0000_FBA6 | (0x005 << 16) | (11 << 28);
        let layout = PicaVertexInputLayout::from_registers(format_low, format_high, &[]).unwrap();

        assert_eq!(layout.attribute_count(), 12);
        assert_eq!(layout.fixed_attribute_mask(), 0x005);
        assert_eq!(layout.formats[0].data_type, AttributeDataType::SignedByte);
        assert_eq!(layout.formats[0].bit_width, AttributeBitWidth::Bits8);
        assert_eq!(layout.formats[8].data_type, AttributeDataType::SignedShort);
        assert_eq!(layout.formats[8].bit_width, AttributeBitWidth::Bits16);
        assert_eq!(layout.formats[11].data_type, AttributeDataType::Float);
        assert_eq!(layout.formats[11].bit_width, AttributeBitWidth::Bits32);
    }

    #[test]
    fn rejects_attribute_count_above_hardware_limit() {
        let result = PicaVertexInputLayout::from_registers(0, 15 << 28, &[]);
        assert_eq!(
            result,
            Err(VertexInputError::InvalidAttributeCount { count: 16 })
        );
    }

    #[test]
    fn decodes_component_alignment_padding_and_stride() {
        // Attribute 0: one unsigned byte. Attribute 1: two signed shorts
        // (aligned to 2). Then four bytes of padding (aligned to 4).
        let format_low = 1 | (6 << 4);
        let config1 = (1 << 4) | (12 << 8);
        let config2 = (12 << 16) | (3 << 28);
        let layout =
            PicaVertexInputLayout::from_registers(format_low, 1 << 28, &[(0x20, config1, config2)])
                .unwrap();

        let array = &layout.arrays()[0];
        assert_eq!(array.base_offset(), 0x20);
        assert_eq!(array.stride_bytes(), 12);
        assert_eq!(array.minimum_record_size(), 12);
    }

    #[test]
    fn reads_raw_unsigned_byte_and_signed_short_components_from_fcram() {
        let mut memory = GpuPhysicalMemory::new();
        let physical_base = FCRAM_BASE + 0x1000;
        let format_low = 1 | (6 << 4);
        let config1 = (1 << 4) | (12 << 8);
        let config2 = (12 << 16) | (3 << 28);
        let layout =
            PicaVertexInputLayout::from_registers(format_low, 1 << 28, &[(0x20, config1, config2)])
                .unwrap();

        memory
            .write(
                physical_base + 0x20,
                &[0x7F, 0x00, 0xFE, 0xFF, 0x01, 0x00, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        let vertex = layout.read_vertex(&memory, physical_base, 0).unwrap();

        let first = vertex.attributes[0].unwrap();
        assert_eq!(first.format.data_type, AttributeDataType::UnsignedByte);
        assert_eq!(first.component_count, 1);
        assert_eq!(first.components[0], 0x7F);

        let second = vertex.attributes[1].unwrap();
        assert_eq!(second.format.data_type, AttributeDataType::SignedShort);
        assert_eq!(second.component_count, 2);
        assert_eq!(second.components[..2], [0xFFFE, 1]);
    }

    #[test]
    fn preserves_multiple_float_component_payloads_as_raw_bits() {
        let mut memory = GpuPhysicalMemory::new();
        let physical_base = VRAM_BASE + 0x1000;
        let format_low = 0xB;
        let config1 = 0;
        // One selector naming a three-component float attribute (12 bytes).
        let config2 = (12 << 16) | (1 << 28);
        let layout =
            PicaVertexInputLayout::from_registers(format_low, 1 << 28, &[(0, config1, config2)])
                .unwrap();

        memory
            .write(
                physical_base,
                &[
                    0x00, 0x00, 0x80, 0x3F, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x40, 0x40,
                ],
            )
            .unwrap();

        let vertex = layout.read_vertex(&memory, physical_base, 0).unwrap();
        let position = vertex.attributes[0].unwrap();
        assert_eq!(position.component_count, 3);
        assert_eq!(
            position.components[..3],
            [0x3F80_0000, 0x4000_0000, 0x4040_0000]
        );
    }

    #[test]
    fn converts_signed_unsigned_short_and_float_components_to_numeric_values() {
        let mut memory = GpuPhysicalMemory::new();
        let physical_base = FCRAM_BASE + 0x8000;
        let format_low = (1 << 4) | (2 << 8) | (3 << 12);
        let config1 = 0x3210;
        let config2 = (8 << 16) | (4 << 28);
        let layout =
            PicaVertexInputLayout::from_registers(format_low, 3 << 28, &[(0x10, config1, config2)])
                .unwrap();

        memory
            .write(
                physical_base + 0x10,
                &[0x80, 0xFF, 0x00, 0x80, 0x00, 0x00, 0x80, 0x3F],
            )
            .unwrap();

        let raw = layout.read_vertex(&memory, physical_base, 0).unwrap();
        let numeric = raw.to_numeric().unwrap();

        assert_eq!(numeric.attributes[0].unwrap().components[0], -128.0);
        assert_eq!(numeric.attributes[1].unwrap().components[0], 255.0);
        assert_eq!(numeric.attributes[2].unwrap().components[0], -32768.0);
        assert_eq!(numeric.attributes[3].unwrap().components[0], 1.0);
    }

    #[test]
    fn rejects_stride_smaller_than_decoded_record_and_keeps_larger_stride_as_padding() {
        // Two byte components (calculated 2) with a stride of 1 would overlap.
        let overlapping =
            PicaVertexInputLayout::from_registers(1, 1 << 28, &[(0, 0, (1 << 16) | (2 << 28))]);
        assert!(matches!(
            overlapping,
            Err(VertexInputError::InvalidStride {
                array: 0,
                calculated: 2,
                configured: 1
            })
        ));

        let padded =
            PicaVertexInputLayout::from_registers(1, 1 << 28, &[(0, 0, (4 << 16) | (1 << 28))])
                .unwrap();
        assert_eq!(padded.arrays()[0].stride_bytes(), 4);
        assert_eq!(padded.arrays()[0].minimum_record_size(), 1);
    }

    #[test]
    fn selectors_name_whole_attributes_with_per_format_component_counts() {
        // Layout observed from a real title: attribute 0 = three floats,
        // attribute 1 = two floats, one array with two selectors, stride 20.
        let mut memory = GpuPhysicalMemory::new();
        let physical_base = FCRAM_BASE + 0x2000;
        let layout =
            PicaVertexInputLayout::from_registers(0x7B, 1 << 28, &[(0, 0x10, 0x2014_0000)])
                .unwrap();
        let array = &layout.arrays()[0];
        assert_eq!(array.stride_bytes(), 20);
        assert_eq!(array.minimum_record_size(), 20);

        let mut bytes = Vec::new();
        for value in [400.0f32, 0.0, 0.0, 0.5, 0.25] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        memory.write(physical_base, &bytes).unwrap();
        let vertex = layout
            .read_vertex(&memory, physical_base, 0)
            .unwrap()
            .to_numeric()
            .unwrap();
        let position = vertex.attributes[0].unwrap();
        let texcoord = vertex.attributes[1].unwrap();
        assert_eq!(position.component_count, 3);
        assert_eq!(position.components[..3], [400.0, 0.0, 0.0]);
        assert_eq!(texcoord.component_count, 2);
        assert_eq!(texcoord.components[..2], [0.5, 0.25]);
    }

    #[test]
    fn rejects_inactive_attributes_and_more_than_four_components() {
        let inactive =
            PicaVertexInputLayout::from_registers(0, 0, &[(0, 1, (1 << 16) | (1 << 28))]);
        assert!(matches!(
            inactive,
            Err(VertexInputError::InvalidAttributeIndex { .. })
        ));

        let too_many =
            PicaVertexInputLayout::from_registers(0, 0, &[(0, 0, (5 << 16) | (5 << 28))]);
        assert!(matches!(
            too_many,
            Err(VertexInputError::TooManyComponentsForAttribute { .. })
        ));
    }

    #[test]
    fn rejects_reads_from_unmapped_physical_memory() {
        let memory = GpuPhysicalMemory::new();
        let layout =
            PicaVertexInputLayout::from_registers(1, 1 << 28, &[(0, 0, (1 << 16) | (1 << 28))])
                .unwrap();

        assert!(matches!(
            layout.read_vertex(&memory, 0x1000, 0),
            Err(VertexInputError::PhysicalMemory(
                GpuPhysicalMemoryError::UnmappedAddress { .. }
            ))
        ));
    }
}
