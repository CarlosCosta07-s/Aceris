//! GSP/PICA200 DisplayTransfer conversion between tiled and linear buffers.
//!
//! The software backend supports 8x8 and 32x32 Morton tile models for
//! tiled-to-linear, linear-to-tiled, and tiled-to-tiled transfers, plus 2x1/2x2
//! box filters, vertical flip, horizontal crop, and five pixel formats.
//! The 32x32 intra-block Morton model is inferred from the public block-mode
//! description and still requires validation against legitimate hardware.
//! Complete source and destination ranges are validated and staged before the
//! destination is modified. The integer box-filter rounding is a software
//! reference choice and has not been compared against physical hardware.

use std::fmt;

use super::{GpuPhysicalMemory, GpuPhysicalMemoryError};

pub const DISPLAY_TRANSFER_FLIP_VERTICAL: u32 = 1 << 0;
pub const DISPLAY_TRANSFER_LINEAR_TO_TILED: u32 = 1 << 1;
pub const DISPLAY_TRANSFER_CROP: u32 = 1 << 2;
pub const DISPLAY_TRANSFER_TEXTURE_COPY: u32 = 1 << 3;
pub const DISPLAY_TRANSFER_TILED_TO_TILED: u32 = 1 << 5;
pub const DISPLAY_TRANSFER_BLOCKS_32X32: u32 = 1 << 16;
pub const DISPLAY_TRANSFER_SCALE_X: u32 = 1 << 24;
pub const DISPLAY_TRANSFER_SCALE_XY: u32 = 2 << 24;
pub const MAX_DISPLAY_TRANSFER_BYTES: usize = 64 * 1024 * 1024;

/// Reports whether the documented tiled transfer format pair raises PPF.
///
/// The published conversion matrix covers tiled-to-linear and tiled-to-tiled.
/// Linear-to-tiled keeps its earlier completion behavior until independently
/// verified.
pub const fn display_transfer_signals_ppf(
    flags: u32,
    source_format: DisplayTransferFormat,
    destination_format: DisplayTransferFormat,
) -> bool {
    if flags & DISPLAY_TRANSFER_LINEAR_TO_TILED != 0 {
        return true;
    }

    matches!(
        (source_format, destination_format),
        (DisplayTransferFormat::Rgba8, _)
            | (DisplayTransferFormat::Rgb8, DisplayTransferFormat::Rgb8)
            | (
                DisplayTransferFormat::Rgb565
                    | DisplayTransferFormat::Rgb5A1
                    | DisplayTransferFormat::Rgba4,
                DisplayTransferFormat::Rgb565
                    | DisplayTransferFormat::Rgb5A1
                    | DisplayTransferFormat::Rgba4
            )
    )
}

const TILE_EDGE_8X8: usize = 8;
const TILE_EDGE_32X32: usize = 32;
const MIN_OUTPUT_WIDTH: u16 = 64;
const MIN_OUTPUT_HEIGHT: u16 = 16;
const MIN_TILED_TO_TILED_HEIGHT: u16 = 32;

/// Pixel format selectors stored in the DisplayTransfer flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DisplayTransferFormat {
    Rgba8 = 0,
    Rgb8 = 1,
    Rgb565 = 2,
    Rgb5A1 = 3,
    Rgba4 = 4,
}

impl DisplayTransferFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgba8 => 4,
            Self::Rgb8 => 3,
            Self::Rgb565 | Self::Rgb5A1 | Self::Rgba4 => 2,
        }
    }

    fn from_bits(value: u32) -> Result<Self, DisplayTransferError> {
        match value {
            0 => Ok(Self::Rgba8),
            1 => Ok(Self::Rgb8),
            2 => Ok(Self::Rgb565),
            3 => Ok(Self::Rgb5A1),
            4 => Ok(Self::Rgba4),
            other => Err(DisplayTransferError::UnsupportedFormat(other as u8)),
        }
    }

    fn decode(self, bytes: &[u8]) -> [u8; 4] {
        match self {
            Self::Rgba8 => [bytes[3], bytes[2], bytes[1], bytes[0]],
            Self::Rgb8 => [bytes[2], bytes[1], bytes[0], 255],
            Self::Rgb565 => {
                let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                [
                    expand_5((value >> 11) & 31),
                    expand_6((value >> 5) & 63),
                    expand_5(value & 31),
                    255,
                ]
            }
            Self::Rgb5A1 => {
                let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                [
                    expand_5((value >> 11) & 31),
                    expand_5((value >> 6) & 31),
                    expand_5((value >> 1) & 31),
                    if value & 1 == 0 { 0 } else { 255 },
                ]
            }
            Self::Rgba4 => {
                let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                [
                    expand_4((value >> 12) & 15),
                    expand_4((value >> 8) & 15),
                    expand_4((value >> 4) & 15),
                    expand_4(value & 15),
                ]
            }
        }
    }

    fn encode(self, rgba: [u8; 4], output: &mut [u8]) {
        let [r, g, b, a] = rgba;
        match self {
            Self::Rgba8 => output.copy_from_slice(&[a, b, g, r]),
            Self::Rgb8 => output.copy_from_slice(&[b, g, r]),
            Self::Rgb565 => {
                let value = (reduce(r, 5) << 11) | (reduce(g, 6) << 5) | reduce(b, 5);
                output.copy_from_slice(&value.to_le_bytes());
            }
            Self::Rgb5A1 => {
                let value = (reduce(r, 5) << 11)
                    | (reduce(g, 5) << 6)
                    | (reduce(b, 5) << 1)
                    | u16::from(a >= 128);
                output.copy_from_slice(&value.to_le_bytes());
            }
            Self::Rgba4 => {
                let value =
                    (reduce(r, 4) << 12) | (reduce(g, 4) << 8) | (reduce(b, 4) << 4) | reduce(a, 4);
                output.copy_from_slice(&value.to_le_bytes());
            }
        }
    }
}

/// One GSP DisplayTransfer command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayTransferRequest {
    pub input_address: u32,
    pub output_address: u32,
    pub input_width: u16,
    pub input_height: u16,
    pub output_width: u16,
    pub output_height: u16,
    pub flags: u32,
}

/// Arrangement used for one side of the transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayTransferLayout {
    Linear,
    Tiled8x8Morton,
    Tiled32x32Morton,
}

/// Summary of a completed software transfer. Width and height are the effective
/// physical destination dimensions after any box-filter downscale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayTransferReport {
    pub width: u16,
    pub height: u16,
    pub source_format: DisplayTransferFormat,
    pub destination_format: DisplayTransferFormat,
    pub source_layout: DisplayTransferLayout,
    pub destination_layout: DisplayTransferLayout,
    pub vertical_flip: bool,
    pub pixels_transferred: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayTransferError {
    MisalignedAddress {
        address: u32,
    },
    InvalidDimensions {
        input_width: u16,
        input_height: u16,
        output_width: u16,
        output_height: u16,
    },
    OutputDimensionsTooSmall {
        width: u16,
        height: u16,
    },
    MisalignedOutputRow {
        width: u16,
        format: DisplayTransferFormat,
        row_bytes: usize,
        required_alignment: usize,
    },
    UnsupportedFormat(u8),
    UnsupportedScaling(u8),
    UnsupportedCropMode,
    UnsupportedBlock32,
    Block32DimensionsNotAligned {
        width: u16,
        height: u16,
    },
    UnsupportedTextureCopyMode,
    UnsupportedTiledToTiledMode,
    SizeOverflow,
    TransferTooLarge {
        bytes: usize,
        maximum: usize,
    },
    AllocationFailed,
    PhysicalMemory(GpuPhysicalMemoryError),
}

impl fmt::Display for DisplayTransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MisalignedAddress { address } => {
                write!(
                    f,
                    "DisplayTransfer address {address:#010x} is not 8-byte aligned"
                )
            }
            Self::InvalidDimensions {
                input_width,
                input_height,
                output_width,
                output_height,
            } => write!(
                f,
                "DisplayTransfer dimensions {input_width}x{input_height} -> {output_width}x{output_height} are unsupported"
            ),
            Self::OutputDimensionsTooSmall { width, height } => {
                write!(f, "DisplayTransfer tiled-to-linear output {width}x{height} is below 64x16")
            }
            Self::MisalignedOutputRow {
                width,
                format,
                row_bytes,
                required_alignment,
            } => write!(
                f,
                "DisplayTransfer {format:?} output row ({width} pixels, {row_bytes} bytes) is not aligned to {required_alignment} bytes"
            ),
            Self::UnsupportedFormat(value) => {
                write!(f, "DisplayTransfer pixel format {value} is unsupported")
            }
            Self::UnsupportedScaling(value) => {
                write!(f, "DisplayTransfer scaling mode {value} is unsupported")
            }
            Self::UnsupportedCropMode => f.write_str(
                "DisplayTransfer output width is smaller than input width but crop mode is disabled",
            ),
            Self::UnsupportedBlock32 => f.write_str("DisplayTransfer 32x32 block mode is unavailable"),
            Self::Block32DimensionsNotAligned { width, height } => write!(
                f,
                "DisplayTransfer 32x32 block output {width}x{height} must use dimensions divisible by 32"
            ),
            Self::UnsupportedTextureCopyMode => {
                f.write_str("TextureCopy mode is not a DisplayTransfer")
            }
            Self::UnsupportedTiledToTiledMode => {
                f.write_str("DisplayTransfer linear-to-tiled and tiled-to-tiled flags cannot be combined")
            }
            Self::SizeOverflow => f.write_str("DisplayTransfer buffer size overflows"),
            Self::TransferTooLarge { bytes, maximum } => {
                write!(
                    f,
                    "DisplayTransfer requires {bytes} bytes; limit is {maximum}"
                )
            }
            Self::AllocationFailed => f.write_str("DisplayTransfer staging allocation failed"),
            Self::PhysicalMemory(error) => write!(f, "DisplayTransfer memory failed: {error}"),
        }
    }
}

impl std::error::Error for DisplayTransferError {}

impl From<GpuPhysicalMemoryError> for DisplayTransferError {
    fn from(error: GpuPhysicalMemoryError) -> Self {
        Self::PhysicalMemory(error)
    }
}

/// Returns the effective output dimensions after the transfer engine's box filter.
fn effective_output_dimensions(
    request: DisplayTransferRequest,
) -> Result<(usize, usize), DisplayTransferError> {
    let width = usize::from(request.output_width);
    let height = usize::from(request.output_height);
    let scale = (request.flags >> 24) & 3;
    let tiled_to_tiled = request.flags & DISPLAY_TRANSFER_TILED_TO_TILED != 0;

    if tiled_to_tiled || scale == 0 {
        return Ok((width, height));
    }

    match scale {
        1 => Ok((width / 2, height)),
        2 => Ok((width / 2, height / 2)),
        other => Err(DisplayTransferError::UnsupportedScaling(other as u8)),
    }
}

/// Returns exact input/output span sizes after validating the transfer modes.
/// Useful to resolve guest virtual addresses before executing the transfer.
pub fn display_transfer_buffer_sizes(
    request: DisplayTransferRequest,
) -> Result<(usize, usize), DisplayTransferError> {
    validate_request(request)?;
    let source_format = DisplayTransferFormat::from_bits((request.flags >> 8) & 7)?;
    let destination_format = DisplayTransferFormat::from_bits((request.flags >> 12) & 7)?;
    let linear_to_tiled = request.flags & DISPLAY_TRANSFER_LINEAR_TO_TILED != 0;
    let tiled_to_tiled = request.flags & DISPLAY_TRANSFER_TILED_TO_TILED != 0;
    let block32 = request.flags & DISPLAY_TRANSFER_BLOCKS_32X32 != 0;
    let tiled_layout = if block32 {
        DisplayTransferLayout::Tiled32x32Morton
    } else {
        DisplayTransferLayout::Tiled8x8Morton
    };
    let source_layout = if linear_to_tiled {
        DisplayTransferLayout::Linear
    } else {
        tiled_layout
    };
    let destination_layout = if linear_to_tiled || tiled_to_tiled {
        tiled_layout
    } else {
        DisplayTransferLayout::Linear
    };
    let source_bytes = storage_size(
        usize::from(request.input_width),
        usize::from(request.input_height),
        source_format,
        source_layout,
    )?;
    let (output_width, output_height) = effective_output_dimensions(request)?;
    let destination_bytes = storage_size(
        output_width,
        output_height,
        destination_format,
        destination_layout,
    )?;
    for bytes in [source_bytes, destination_bytes] {
        if bytes > MAX_DISPLAY_TRANSFER_BYTES {
            return Err(DisplayTransferError::TransferTooLarge {
                bytes,
                maximum: MAX_DISPLAY_TRANSFER_BYTES,
            });
        }
    }
    Ok((source_bytes, destination_bytes))
}

/// Executes one validated transfer. The destination is written only after the
/// entire input is read and the converted output has been prepared.
pub fn execute_display_transfer(
    memory: &mut GpuPhysicalMemory,
    request: DisplayTransferRequest,
) -> Result<DisplayTransferReport, DisplayTransferError> {
    let (source_bytes, destination_bytes) = display_transfer_buffer_sizes(request)?;
    if request.input_address & 7 != 0 {
        return Err(DisplayTransferError::MisalignedAddress {
            address: request.input_address,
        });
    }
    if request.output_address & 7 != 0 {
        return Err(DisplayTransferError::MisalignedAddress {
            address: request.output_address,
        });
    }
    memory.validate_range(request.input_address, source_bytes)?;
    memory.validate_range(request.output_address, destination_bytes)?;

    let source_format = DisplayTransferFormat::from_bits((request.flags >> 8) & 7)?;
    let destination_format = DisplayTransferFormat::from_bits((request.flags >> 12) & 7)?;
    let linear_to_tiled = request.flags & DISPLAY_TRANSFER_LINEAR_TO_TILED != 0;
    let tiled_to_tiled = request.flags & DISPLAY_TRANSFER_TILED_TO_TILED != 0;
    let block32 = request.flags & DISPLAY_TRANSFER_BLOCKS_32X32 != 0;
    let tiled_layout = if block32 {
        DisplayTransferLayout::Tiled32x32Morton
    } else {
        DisplayTransferLayout::Tiled8x8Morton
    };
    let source_layout = if linear_to_tiled {
        DisplayTransferLayout::Linear
    } else {
        tiled_layout
    };
    let destination_layout = if linear_to_tiled || tiled_to_tiled {
        tiled_layout
    } else {
        DisplayTransferLayout::Linear
    };
    let vertical_flip = request.flags & DISPLAY_TRANSFER_FLIP_VERTICAL != 0;
    let input_width = usize::from(request.input_width);
    let input_height = usize::from(request.input_height);
    let (output_width, output_height) = effective_output_dimensions(request)?;
    let source_tiles_x = tile_count(input_width, source_layout)?;
    let destination_tiles_x = tile_count(output_width, destination_layout)?;

    let mut source = Vec::new();
    source
        .try_reserve_exact(source_bytes)
        .map_err(|_| DisplayTransferError::AllocationFailed)?;
    source.resize(source_bytes, 0);
    memory.read(request.input_address, &mut source)?;

    let mut output = Vec::new();
    output
        .try_reserve_exact(destination_bytes)
        .map_err(|_| DisplayTransferError::AllocationFailed)?;
    output.resize(destination_bytes, 0);

    let source_bpp = source_format.bytes_per_pixel();
    let destination_bpp = destination_format.bytes_per_pixel();
    let scale = (request.flags >> 24) & 3;
    let scale_x = if scale == 0 { 1 } else { 2 };
    let scale_y = if scale == 2 { 2 } else { 1 };
    let sample_count = (scale_x * scale_y) as u16;

    for y in 0..output_height {
        for x in 0..output_width {
            let mut channel_sums = [0u16; 4];
            for sample_y in 0..scale_y {
                let logical_y = y * scale_y + sample_y;
                let source_y = if vertical_flip {
                    input_height - 1 - logical_y
                } else {
                    logical_y
                };
                for sample_x in 0..scale_x {
                    let source_x = x * scale_x + sample_x;
                    let src = pixel_offset(
                        source_x,
                        source_y,
                        input_width,
                        source_tiles_x,
                        source_bpp,
                        source_layout,
                    )?;
                    let rgba = source_format.decode(&source[src..src + source_bpp]);
                    for (sum, component) in channel_sums.iter_mut().zip(rgba) {
                        *sum += u16::from(component);
                    }
                }
            }
            let rgba = [
                (channel_sums[0] / sample_count) as u8,
                (channel_sums[1] / sample_count) as u8,
                (channel_sums[2] / sample_count) as u8,
                (channel_sums[3] / sample_count) as u8,
            ];

            let dst = pixel_offset(
                x,
                y,
                output_width,
                destination_tiles_x,
                destination_bpp,
                destination_layout,
            )?;
            destination_format.encode(rgba, &mut output[dst..dst + destination_bpp]);
        }
    }

    memory.write(request.output_address, &output)?;
    Ok(DisplayTransferReport {
        width: output_width as u16,
        height: output_height as u16,
        source_format,
        destination_format,
        source_layout,
        destination_layout,
        vertical_flip,
        pixels_transferred: (output_width * output_height) as u64,
        bytes_read: source_bytes as u64,
        bytes_written: destination_bytes as u64,
    })
}

fn validate_request(request: DisplayTransferRequest) -> Result<(), DisplayTransferError> {
    if request.input_width == 0
        || request.input_height == 0
        || request.output_width == 0
        || request.output_height == 0
        || request.output_width > request.input_width
        || request.output_height > request.input_height
    {
        return Err(DisplayTransferError::InvalidDimensions {
            input_width: request.input_width,
            input_height: request.input_height,
            output_width: request.output_width,
            output_height: request.output_height,
        });
    }

    let linear_to_tiled = request.flags & DISPLAY_TRANSFER_LINEAR_TO_TILED != 0;
    let tiled_to_tiled = request.flags & DISPLAY_TRANSFER_TILED_TO_TILED != 0;
    if linear_to_tiled && tiled_to_tiled {
        return Err(DisplayTransferError::UnsupportedTiledToTiledMode);
    }
    if request.flags & DISPLAY_TRANSFER_TEXTURE_COPY != 0 {
        return Err(DisplayTransferError::UnsupportedTextureCopyMode);
    }
    if request.output_width < request.input_width && request.flags & DISPLAY_TRANSFER_CROP == 0 {
        return Err(DisplayTransferError::UnsupportedCropMode);
    }
    let scale = (request.flags >> 24) & 3;
    if scale == 3 {
        return Err(DisplayTransferError::UnsupportedScaling(scale as u8));
    }
    if tiled_to_tiled {
        // The documented tiled-to-tiled path is the 2x2 box-filter mode.
        // The dimensions in the request describe the logical source and
        // destination surfaces, so each destination pixel consumes 2x2 input.
        if scale != 2
            || usize::from(request.input_width) != usize::from(request.output_width) * 2
            || usize::from(request.input_height) != usize::from(request.output_height) * 2
        {
            return Err(DisplayTransferError::UnsupportedScaling(scale as u8));
        }
    } else if linear_to_tiled && scale != 0 {
        return Err(DisplayTransferError::UnsupportedScaling(scale as u8));
    } else if !linear_to_tiled && scale != 0 {
        // The tiled-to-linear filter consumes the registered input footprint,
        // so the guest programs equal input/output dimensions. The physical
        // linear destination is half width for 2x1 and half width/height for
        // 2x2; those effective rows carry the alignment requirement.
        if request.input_width != request.output_width
            || request.input_height != request.output_height
            || !request.input_width.is_multiple_of(2)
            || (scale == 2 && !request.input_height.is_multiple_of(2))
        {
            return Err(DisplayTransferError::UnsupportedScaling(scale as u8));
        }
    }

    let block32 = request.flags & DISPLAY_TRANSFER_BLOCKS_32X32 != 0;
    // Bit 16 selects the input/output tile organization using the dimensions
    // programmed in the transfer registers. For tiled-to-linear downscaling,
    // the physical linear destination may be smaller; its row alignment is
    // validated separately below.
    let programmed_output_width = usize::from(request.output_width);
    let programmed_output_height = usize::from(request.output_height);
    if block32
        && (programmed_output_width % 32 != 0 || programmed_output_height % 32 != 0)
    {
        return Err(DisplayTransferError::Block32DimensionsNotAligned {
            width: request.output_width,
            height: request.output_height,
        });
    }

    // Tiled-to-linear writes a linear output row. The PICA transfer engine
    // requires 16-byte rows for RGB8 and 8-byte rows for the other formats.
    if !linear_to_tiled && !tiled_to_tiled {
        let destination_format = DisplayTransferFormat::from_bits((request.flags >> 12) & 7)?;
        let required_alignment = if destination_format == DisplayTransferFormat::Rgb8 {
            16
        } else {
            8
        };
        let effective_width = if scale == 0 {
            usize::from(request.output_width)
        } else {
            usize::from(request.output_width) / 2
        };
        let row_bytes = effective_width * destination_format.bytes_per_pixel();
        if row_bytes % required_alignment != 0 {
            return Err(DisplayTransferError::MisalignedOutputRow {
                width: effective_width as u16,
                format: destination_format,
                row_bytes,
                required_alignment,
            });
        }
    }

    if tiled_to_tiled {
        let destination_format = DisplayTransferFormat::from_bits((request.flags >> 12) & 7)?;
        let required_alignment = if matches!(
            destination_format,
            DisplayTransferFormat::Rgb8 | DisplayTransferFormat::Rgba8
        ) {
            64
        } else {
            128
        };
        let row_bytes = usize::from(request.output_width) * destination_format.bytes_per_pixel();
        if request.output_width < MIN_OUTPUT_WIDTH
            || request.output_height < MIN_TILED_TO_TILED_HEIGHT
        {
            return Err(DisplayTransferError::OutputDimensionsTooSmall {
                width: request.output_width,
                height: request.output_height,
            });
        }
        if row_bytes % required_alignment != 0 {
            return Err(DisplayTransferError::MisalignedOutputRow {
                width: request.output_width,
                format: destination_format,
                row_bytes,
                required_alignment,
            });
        }
    } else if !linear_to_tiled
        && (request.output_width < MIN_OUTPUT_WIDTH || request.output_height < MIN_OUTPUT_HEIGHT)
    {
        return Err(DisplayTransferError::OutputDimensionsTooSmall {
            width: request.output_width,
            height: request.output_height,
        });
    }
    Ok(())
}

fn storage_size(
    width: usize,
    height: usize,
    format: DisplayTransferFormat,
    layout: DisplayTransferLayout,
) -> Result<usize, DisplayTransferError> {
    let pixels = match layout {
        DisplayTransferLayout::Linear => width
            .checked_mul(height)
            .ok_or(DisplayTransferError::SizeOverflow)?,
        DisplayTransferLayout::Tiled8x8Morton | DisplayTransferLayout::Tiled32x32Morton => {
            let tile_edge = layout_tile_edge(layout);
            let tile_pixels = tile_edge
                .checked_mul(tile_edge)
                .ok_or(DisplayTransferError::SizeOverflow)?;
            tile_count(width, layout)?
                .checked_mul(tile_count(height, layout)?)
                .and_then(|tiles| tiles.checked_mul(tile_pixels))
                .ok_or(DisplayTransferError::SizeOverflow)?
        }
    };
    pixels
        .checked_mul(format.bytes_per_pixel())
        .ok_or(DisplayTransferError::SizeOverflow)
}

fn pixel_offset(
    x: usize,
    y: usize,
    width: usize,
    tiles_x: usize,
    bytes_per_pixel: usize,
    layout: DisplayTransferLayout,
) -> Result<usize, DisplayTransferError> {
    match layout {
        DisplayTransferLayout::Linear => y
            .checked_mul(width)
            .and_then(|index| index.checked_add(x))
            .and_then(|index| index.checked_mul(bytes_per_pixel))
            .ok_or(DisplayTransferError::SizeOverflow),
        DisplayTransferLayout::Tiled8x8Morton | DisplayTransferLayout::Tiled32x32Morton => {
            let tile_edge = layout_tile_edge(layout);
            let tile_pixels = tile_edge
                .checked_mul(tile_edge)
                .ok_or(DisplayTransferError::SizeOverflow)?;
            let tile = (y / tile_edge)
                .checked_mul(tiles_x)
                .and_then(|index| index.checked_add(x / tile_edge))
                .ok_or(DisplayTransferError::SizeOverflow)?;
            tile.checked_mul(tile_pixels)
                .and_then(|pixel| {
                    pixel.checked_add(morton_index(x % tile_edge, y % tile_edge, tile_edge))
                })
                .and_then(|pixel| pixel.checked_mul(bytes_per_pixel))
                .ok_or(DisplayTransferError::SizeOverflow)
        }
    }
}

fn layout_tile_edge(layout: DisplayTransferLayout) -> usize {
    match layout {
        DisplayTransferLayout::Linear => 1,
        DisplayTransferLayout::Tiled8x8Morton => TILE_EDGE_8X8,
        DisplayTransferLayout::Tiled32x32Morton => TILE_EDGE_32X32,
    }
}

fn tile_count(
    dimension: usize,
    layout: DisplayTransferLayout,
) -> Result<usize, DisplayTransferError> {
    let tile_edge = layout_tile_edge(layout);
    if layout == DisplayTransferLayout::Linear {
        return Ok(1);
    }
    dimension
        .checked_add(tile_edge - 1)
        .map(|rounded| rounded / tile_edge)
        .filter(|count| *count != 0)
        .ok_or(DisplayTransferError::SizeOverflow)
}

fn morton_index(x: usize, y: usize, tile_edge: usize) -> usize {
    let bits = tile_edge.trailing_zeros() as usize;
    let mut index = 0usize;
    for bit in 0..bits {
        index |= ((x >> bit) & 1) << (bit * 2);
        index |= ((y >> bit) & 1) << (bit * 2 + 1);
    }
    index
}

fn reduce(value: u8, bits: u32) -> u16 {
    let maximum = (1u32 << bits) - 1;
    ((u32::from(value) * maximum + 127) / 255) as u16
}

fn expand_4(value: u16) -> u8 {
    (value * 17) as u8
}

fn expand_5(value: u16) -> u8 {
    ((u32::from(value) * 255 + 15) / 31) as u8
}

fn expand_6(value: u16) -> u8 {
    ((u32::from(value) * 255 + 31) / 63) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::FCRAM_BASE;

    const WIDTH: u16 = 64;
    const HEIGHT: u16 = 64;
    const SOURCE: u32 = FCRAM_BASE + 0x20_000;
    const DESTINATION: u32 = FCRAM_BASE + 0x40_000;

    fn patterned_linear_dimensions(width: usize, height: usize) -> Vec<u8> {
        let mut bytes = vec![0; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let offset = (y * width + x) * 4;
                bytes[offset..offset + 4].copy_from_slice(&[x as u8, y as u8, (x ^ y) as u8, 255]);
            }
        }
        bytes
    }

    fn patterned_linear() -> Vec<u8> {
        patterned_linear_dimensions(usize::from(WIDTH), usize::from(HEIGHT))
    }

    fn request(input: u32, output: u32, flags: u32) -> DisplayTransferRequest {
        DisplayTransferRequest {
            input_address: input,
            output_address: output,
            input_width: WIDTH,
            input_height: HEIGHT,
            output_width: WIDTH,
            output_height: HEIGHT,
            flags,
        }
    }

    fn make_tiled_with_dimensions(
        memory: &mut GpuPhysicalMemory,
        width: u16,
        height: u16,
    ) -> Vec<u8> {
        let linear = patterned_linear_dimensions(usize::from(width), usize::from(height));
        memory.write(SOURCE, &linear).unwrap();
        let mut transfer = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_LINEAR_TO_TILED);
        transfer.input_width = width;
        transfer.input_height = height;
        transfer.output_width = width;
        transfer.output_height = height;
        execute_display_transfer(memory, transfer).unwrap();
        linear
    }

    fn make_tiled(memory: &mut GpuPhysicalMemory) -> Vec<u8> {
        make_tiled_with_dimensions(memory, WIDTH, HEIGHT)
    }

    #[test]
    fn tiled_to_linear_round_trips_the_morton_grid() {
        let mut memory = GpuPhysicalMemory::new();
        let expected = make_tiled(&mut memory);
        let report =
            execute_display_transfer(&mut memory, request(DESTINATION, SOURCE, 0)).unwrap();
        let mut actual = vec![0; expected.len()];
        memory.read(SOURCE, &mut actual).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(report.source_layout, DisplayTransferLayout::Tiled8x8Morton);
        assert_eq!(report.destination_layout, DisplayTransferLayout::Linear);
        assert_eq!(report.pixels_transferred, 4096);
    }

    #[test]
    fn vertical_flip_reverses_rows_only() {
        let mut memory = GpuPhysicalMemory::new();
        let expected = make_tiled(&mut memory);
        execute_display_transfer(
            &mut memory,
            request(DESTINATION, SOURCE, DISPLAY_TRANSFER_FLIP_VERTICAL),
        )
        .unwrap();
        let mut actual = vec![0; expected.len()];
        memory.read(SOURCE, &mut actual).unwrap();
        for y in 0..usize::from(HEIGHT) {
            let src = (usize::from(HEIGHT) - 1 - y) * usize::from(WIDTH) * 4;
            let dst = y * usize::from(WIDTH) * 4;
            assert_eq!(
                &actual[dst..dst + usize::from(WIDTH) * 4],
                &expected[src..src + usize::from(WIDTH) * 4]
            );
        }
    }

    #[test]
    fn transfer_converts_to_all_five_output_formats() {
        let mut memory = GpuPhysicalMemory::new();
        let _ = make_tiled(&mut memory);
        for format in 0..=4u32 {
            let request = request(
                DESTINATION,
                SOURCE,
                (format << 12) | DISPLAY_TRANSFER_LINEAR_TO_TILED,
            );
            // The input layout is linear for bit 1, so seed that path directly.
            let expected = patterned_linear();
            memory.write(DESTINATION, &expected).unwrap();
            let report = execute_display_transfer(&mut memory, request).unwrap();
            assert_eq!(report.destination_format as u8, format as u8);
        }
    }

    #[test]
    fn unsupported_modes_leave_destination_untouched() {
        let mut memory = GpuPhysicalMemory::new();
        let sentinel = [0xA5; 16];
        memory.write(DESTINATION, &sentinel).unwrap();
        for flags in [
            DISPLAY_TRANSFER_TEXTURE_COPY,
            3 << 24,
            DISPLAY_TRANSFER_LINEAR_TO_TILED | DISPLAY_TRANSFER_TILED_TO_TILED,
        ] {
            assert!(
                execute_display_transfer(&mut memory, request(SOURCE, DESTINATION, flags)).is_err()
            );
            let mut actual = [0; 16];
            memory.read(DESTINATION, &mut actual).unwrap();
            assert_eq!(actual, sentinel);
        }
    }

    #[test]
    fn block32_tiled_round_trips_linear_pixels_with_five_bit_morton_tiles() {
        let mut memory = GpuPhysicalMemory::new();
        let expected = patterned_linear_dimensions(64, 64);
        memory.write(SOURCE, &expected).unwrap();

        let block32 = DISPLAY_TRANSFER_BLOCKS_32X32;
        let mut linear_to_tiled = request(
            SOURCE,
            DESTINATION,
            block32 | DISPLAY_TRANSFER_LINEAR_TO_TILED,
        );
        linear_to_tiled.input_width = 64;
        linear_to_tiled.input_height = 64;
        linear_to_tiled.output_width = 64;
        linear_to_tiled.output_height = 64;
        let tiled_report = execute_display_transfer(&mut memory, linear_to_tiled).unwrap();
        assert_eq!(tiled_report.source_layout, DisplayTransferLayout::Linear);
        assert_eq!(
            tiled_report.destination_layout,
            DisplayTransferLayout::Tiled32x32Morton
        );
        assert_eq!(tiled_report.bytes_written, (64 * 64 * 4) as u64);

        let mut tiled_to_linear = request(DESTINATION, SOURCE, block32);
        tiled_to_linear.input_width = 64;
        tiled_to_linear.input_height = 64;
        tiled_to_linear.output_width = 64;
        tiled_to_linear.output_height = 64;
        let linear_report = execute_display_transfer(&mut memory, tiled_to_linear).unwrap();
        let mut actual = vec![0u8; expected.len()];
        memory.read(SOURCE, &mut actual).unwrap();

        assert_eq!(actual, expected);
        assert_eq!(
            linear_report.source_layout,
            DisplayTransferLayout::Tiled32x32Morton
        );
        assert_eq!(
            linear_report.destination_layout,
            DisplayTransferLayout::Linear
        );
        assert_eq!(linear_report.bytes_read, (64 * 64 * 4) as u64);
    }

    #[test]
    fn block32_mode_requires_programmed_output_dimensions_aligned_to_32() {
        let mut valid = request(
            SOURCE,
            DESTINATION,
            DISPLAY_TRANSFER_BLOCKS_32X32 | DISPLAY_TRANSFER_CROP,
        );
        valid.input_width = 96;
        valid.input_height = 64;
        valid.output_width = 64;
        valid.output_height = 64;
        assert_eq!(
            display_transfer_buffer_sizes(valid).unwrap().1,
            (64 * 64 * 4) as usize
        );

        valid.output_width = 48;
        assert_eq!(
            display_transfer_buffer_sizes(valid),
            Err(DisplayTransferError::Block32DimensionsNotAligned {
                width: 48,
                height: 64,
            })
        );
    }

    #[test]
    fn block32_tiled_to_linear_downscale_checks_programmed_dimensions_not_effective_width() {
        let mut downscale = request(
            SOURCE,
            DESTINATION,
            DISPLAY_TRANSFER_BLOCKS_32X32 | DISPLAY_TRANSFER_SCALE_X,
        );
        downscale.input_width = 96;
        downscale.input_height = 64;
        downscale.output_width = 96;
        downscale.output_height = 64;

        let (source_bytes, destination_bytes) =
            display_transfer_buffer_sizes(downscale).unwrap();
        assert_eq!(source_bytes, 96 * 64 * 4);
        assert_eq!(destination_bytes, 48 * 64 * 4);

        // 80 is not a valid programmed 32x32 transfer width, even though
        // its downscaled physical destination would be 40 pixels wide.
        downscale.input_width = 80;
        downscale.output_width = 80;
        assert_eq!(
            display_transfer_buffer_sizes(downscale),
            Err(DisplayTransferError::Block32DimensionsNotAligned {
                width: 80,
                height: 64,
            })
        );
    }

    #[test]
    fn morton_index_is_a_bijection_over_a_32_by_32_tile() {
        let mut indices = Vec::with_capacity(32 * 32);
        for y in 0..32 {
            for x in 0..32 {
                indices.push(morton_index(x, y, TILE_EDGE_32X32));
            }
        }
        indices.sort_unstable();
        assert_eq!(indices, (0..32 * 32).collect::<Vec<_>>());
        assert_eq!(morton_index(16, 0, TILE_EDGE_32X32), 256);
        assert_eq!(morton_index(0, 16, TILE_EDGE_32X32), 512);
    }

    #[test]
    fn ppf_completion_matches_the_documented_tiled_conversion_matrix() {
        use DisplayTransferFormat::{Rgb5A1, Rgb8, Rgb565, Rgba4, Rgba8};

        let formats = [Rgba8, Rgb8, Rgb565, Rgb5A1, Rgba4];
        let expected = [
            [true, true, true, true, true],
            [false, true, false, false, false],
            [false, false, true, true, true],
            [false, false, true, true, true],
            [false, false, true, true, true],
        ];

        for (source_index, source) in formats.into_iter().enumerate() {
            for (destination_index, destination) in formats.into_iter().enumerate() {
                for mode in [0, DISPLAY_TRANSFER_TILED_TO_TILED] {
                    assert_eq!(
                        display_transfer_signals_ppf(mode, source, destination),
                        expected[source_index][destination_index],
                        "unexpected PPF result for {source:?} -> {destination:?} in mode {mode:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn linear_to_tiled_keeps_the_existing_completion_behavior() {
        use DisplayTransferFormat::{Rgb5A1, Rgb8, Rgb565, Rgba4, Rgba8};

        let formats = [Rgba8, Rgb8, Rgb565, Rgb5A1, Rgba4];
        for source in formats {
            for destination in formats {
                assert!(display_transfer_signals_ppf(
                    DISPLAY_TRANSFER_LINEAR_TO_TILED,
                    source,
                    destination
                ));
            }
        }
    }

    #[test]
    fn tiled_to_tiled_2x2_box_filter_generates_a_half_size_mipmap() {
        let mut memory = GpuPhysicalMemory::new();
        let input_width = 128usize;
        let input_height = 64usize;
        let output_width = 64usize;
        let output_height = 32usize;
        let mut input_linear = vec![0u8; input_width * input_height * 4];

        // The four source texels differ, but every channel sum is
        // divisible by four. This verifies the actual box average without
        // assuming the hardware's tie-breaking rule for fractional results.
        const SAMPLE_OFFSETS: [[u8; 3]; 4] = [[0, 0, 0], [2, 0, 4], [2, 4, 0], [0, 0, 0]];
        for y in 0..input_height {
            for x in 0..input_width {
                let block_x = x / 2;
                let block_y = y / 2;
                let sample = SAMPLE_OFFSETS[(y % 2) * 2 + (x % 2)];
                let offset = (y * input_width + x) * 4;
                input_linear[offset..offset + 4].copy_from_slice(&[
                    (block_x * 3) as u8 + sample[0],
                    (block_y * 5) as u8 + sample[1],
                    ((block_x ^ block_y) * 3) as u8 + sample[2],
                    200,
                ]);
            }
        }
        memory.write(SOURCE, &input_linear).unwrap();
        let mut linear_to_tiled = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_LINEAR_TO_TILED);
        linear_to_tiled.input_width = input_width as u16;
        linear_to_tiled.input_height = input_height as u16;
        linear_to_tiled.output_width = input_width as u16;
        linear_to_tiled.output_height = input_height as u16;
        execute_display_transfer(&mut memory, linear_to_tiled).unwrap();

        let mut tiled_to_tiled = request(
            DESTINATION,
            SOURCE,
            DISPLAY_TRANSFER_TILED_TO_TILED | DISPLAY_TRANSFER_CROP | (2 << 24),
        );
        tiled_to_tiled.input_width = input_width as u16;
        tiled_to_tiled.input_height = input_height as u16;
        tiled_to_tiled.output_width = output_width as u16;
        tiled_to_tiled.output_height = output_height as u16;
        let report = execute_display_transfer(&mut memory, tiled_to_tiled).unwrap();

        assert_eq!(report.width, output_width as u16);
        assert_eq!(report.height, output_height as u16);
        assert_eq!(
            report.pixels_transferred,
            (output_width * output_height) as u64
        );
        assert_eq!(report.bytes_read, (input_width * input_height * 4) as u64);
        assert_eq!(
            report.bytes_written,
            (output_width * output_height * 4) as u64
        );
        assert_eq!(report.source_layout, DisplayTransferLayout::Tiled8x8Morton);
        assert_eq!(
            report.destination_layout,
            DisplayTransferLayout::Tiled8x8Morton
        );

        let mut actual_tiled = vec![0u8; report.bytes_written as usize];
        memory.read(SOURCE, &mut actual_tiled).unwrap();
        for y in 0..output_height {
            for x in 0..output_width {
                let offset = pixel_offset(
                    x,
                    y,
                    output_width,
                    tile_count(output_width, DisplayTransferLayout::Tiled8x8Morton).unwrap(),
                    4,
                    DisplayTransferLayout::Tiled8x8Morton,
                )
                .unwrap();
                let expected = [
                    (x * 3) as u8 + 1,
                    (y * 5) as u8 + 1,
                    ((x ^ y) * 3) as u8 + 1,
                    200,
                ];
                assert_eq!(&actual_tiled[offset..offset + 4], &expected);
            }
        }
    }

    #[test]
    fn tiled_to_linear_box_filters_2x1_and_2x2_with_equal_register_dimensions() {
        let input_width = 128usize;
        let input_height = 64usize;
        let mut memory = GpuPhysicalMemory::new();
        let mut linear = vec![0u8; input_width * input_height * 4];
        for y in 0..input_height {
            for x in 0..input_width {
                let pair_x = x / 2;
                let sample_x = x % 2;
                let offset = (y * input_width + x) * 4;
                linear[offset..offset + 4].copy_from_slice(&[
                    (pair_x * 3) as u8 + (sample_x * 2) as u8,
                    (y * 2) as u8,
                    (pair_x * 4) as u8 + (sample_x * 2) as u8,
                    255,
                ]);
            }
        }
        memory.write(SOURCE, &linear).unwrap();

        let mut prepare_tiled = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_LINEAR_TO_TILED);
        prepare_tiled.input_width = input_width as u16;
        prepare_tiled.input_height = input_height as u16;
        prepare_tiled.output_width = input_width as u16;
        prepare_tiled.output_height = input_height as u16;
        execute_display_transfer(&mut memory, prepare_tiled).unwrap();

        for (scale_flag, expected_height) in [
            (DISPLAY_TRANSFER_SCALE_X, input_height),
            (DISPLAY_TRANSFER_SCALE_XY, input_height / 2),
        ] {
            let mut transfer = request(DESTINATION, SOURCE, scale_flag);
            transfer.input_width = input_width as u16;
            transfer.input_height = input_height as u16;
            transfer.output_width = input_width as u16;
            transfer.output_height = input_height as u16;

            let report = execute_display_transfer(&mut memory, transfer).unwrap();
            assert_eq!(report.width, (input_width / 2) as u16);
            assert_eq!(report.height, expected_height as u16);
            assert_eq!(
                report.pixels_transferred,
                ((input_width / 2) * expected_height) as u64
            );
            assert_eq!(
                report.bytes_written,
                (input_width / 2 * expected_height * 4) as u64
            );

            let mut actual = vec![0u8; input_width / 2 * expected_height * 4];
            memory.read(SOURCE, &mut actual).unwrap();
            for y in 0..expected_height {
                for x in 0..input_width / 2 {
                    let offset = (y * (input_width / 2) + x) * 4;
                    let expected = [
                        (x * 3) as u8 + 1,
                        (y * if scale_flag == DISPLAY_TRANSFER_SCALE_X {
                            2
                        } else {
                            4
                        } + usize::from(u8::from(scale_flag == DISPLAY_TRANSFER_SCALE_XY)))
                            as u8,
                        (x * 4) as u8 + 1,
                        255,
                    ];
                    assert_eq!(&actual[offset..offset + 4], &expected);
                }
            }
        }
    }

    #[test]
    fn tiled_to_linear_downscale_requires_equal_register_dimensions_and_aligned_half_width() {
        let mut bad = request(
            SOURCE,
            DESTINATION,
            DISPLAY_TRANSFER_SCALE_X | DISPLAY_TRANSFER_CROP,
        );
        bad.input_width = 128;
        bad.input_height = 64;
        bad.output_width = 64;
        bad.output_height = 64;
        assert_eq!(
            display_transfer_buffer_sizes(bad),
            Err(DisplayTransferError::UnsupportedScaling(1))
        );

        let mut misaligned = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_SCALE_X | (1 << 12));
        misaligned.input_width = 130;
        misaligned.input_height = 64;
        misaligned.output_width = 130;
        misaligned.output_height = 64;
        assert_eq!(
            display_transfer_buffer_sizes(misaligned),
            Err(DisplayTransferError::MisalignedOutputRow {
                width: 65,
                format: DisplayTransferFormat::Rgb8,
                row_bytes: 195,
                required_alignment: 16,
            })
        );

        let mut odd_height = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_SCALE_XY);
        odd_height.input_width = 128;
        odd_height.input_height = 63;
        odd_height.output_width = 128;
        odd_height.output_height = 63;
        assert_eq!(
            display_transfer_buffer_sizes(odd_height),
            Err(DisplayTransferError::UnsupportedScaling(2))
        );
    }

    #[test]
    fn tiled_to_tiled_rejects_missing_2x2_filter_and_mismatched_dimensions() {
        let mut bad = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_TILED_TO_TILED);
        bad.input_width = 128;
        bad.input_height = 64;
        bad.output_width = 128;
        bad.output_height = 64;
        assert_eq!(
            display_transfer_buffer_sizes(bad),
            Err(DisplayTransferError::UnsupportedScaling(0))
        );

        bad.flags |= DISPLAY_TRANSFER_CROP | (2 << 24);
        bad.output_width = 64;
        bad.output_height = 64;
        assert_eq!(
            display_transfer_buffer_sizes(bad),
            Err(DisplayTransferError::UnsupportedScaling(2))
        );

        let mut misaligned = request(
            SOURCE,
            DESTINATION,
            DISPLAY_TRANSFER_TILED_TO_TILED | DISPLAY_TRANSFER_CROP | (2 << 24) | (1 << 12),
        );
        misaligned.input_width = 130;
        misaligned.input_height = 64;
        misaligned.output_width = 65;
        misaligned.output_height = 32;
        assert_eq!(
            display_transfer_buffer_sizes(misaligned),
            Err(DisplayTransferError::MisalignedOutputRow {
                width: 65,
                format: DisplayTransferFormat::Rgb8,
                row_bytes: 195,
                required_alignment: 64,
            })
        );
    }

    #[test]
    fn tiled_to_linear_crop_copies_the_requested_top_left_rectangle() {
        let mut memory = GpuPhysicalMemory::new();
        let input_width = 96usize;
        let output_width = 64usize;
        let output_height = 32usize;
        let expected = make_tiled_with_dimensions(&mut memory, 96, 64);
        let mut cropped = request(DESTINATION, SOURCE, DISPLAY_TRANSFER_CROP);
        cropped.input_width = input_width as u16;
        cropped.output_width = output_width as u16;
        cropped.output_height = output_height as u16;

        let report = execute_display_transfer(&mut memory, cropped).unwrap();
        let mut actual = vec![0; output_width * output_height * 4];
        memory.read(SOURCE, &mut actual).unwrap();

        for y in 0..output_height {
            let expected_start = y * input_width * 4;
            let actual_start = y * output_width * 4;
            assert_eq!(
                &actual[actual_start..actual_start + output_width * 4],
                &expected[expected_start..expected_start + output_width * 4],
            );
        }
        assert_eq!(report.width, output_width as u16);
        assert_eq!(report.height, output_height as u16);
        assert_eq!(
            report.pixels_transferred,
            (output_width * output_height) as u64
        );
        assert_eq!(report.bytes_read, (input_width * 64 * 4) as u64);
        assert_eq!(
            report.bytes_written,
            (output_width * output_height * 4) as u64
        );
    }

    #[test]
    fn horizontal_crop_requires_the_guest_crop_flag() {
        let mut memory = GpuPhysicalMemory::new();
        let _ = make_tiled_with_dimensions(&mut memory, 96, 64);
        let mut cropped = request(DESTINATION, SOURCE, 0);
        cropped.input_width = 96;
        cropped.output_width = 64;
        cropped.output_height = 32;

        let sentinel = [0xA5; 32];
        memory.write(SOURCE, &sentinel).unwrap();
        assert_eq!(
            execute_display_transfer(&mut memory, cropped),
            Err(DisplayTransferError::UnsupportedCropMode)
        );
        let mut actual = [0; 32];
        memory.read(SOURCE, &mut actual).unwrap();
        assert_eq!(actual, sentinel);
    }

    #[test]
    fn tiled_to_linear_rgb8_requires_sixteen_byte_output_rows() {
        let mut bad = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_CROP | (1 << 12));
        bad.input_width = 80;
        bad.output_width = 65;
        assert_eq!(
            display_transfer_buffer_sizes(bad),
            Err(DisplayTransferError::MisalignedOutputRow {
                width: 65,
                format: DisplayTransferFormat::Rgb8,
                row_bytes: 195,
                required_alignment: 16,
            })
        );
    }

    #[test]
    fn tiled_to_linear_non_rgb8_requires_eight_byte_output_rows() {
        let mut bad = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_CROP);
        bad.input_width = 80;
        bad.output_width = 65;
        assert_eq!(
            display_transfer_buffer_sizes(bad),
            Err(DisplayTransferError::MisalignedOutputRow {
                width: 65,
                format: DisplayTransferFormat::Rgba8,
                row_bytes: 260,
                required_alignment: 8,
            })
        );
    }

    #[test]
    fn invalid_source_range_leaves_destination_untouched() {
        let mut memory = GpuPhysicalMemory::new();
        let sentinel = [0x5A; 16];
        memory.write(DESTINATION, &sentinel).unwrap();
        let mut bad = request(SOURCE, DESTINATION, 0);
        bad.input_address = 0x1400_0000;
        assert!(matches!(
            execute_display_transfer(&mut memory, bad),
            Err(DisplayTransferError::PhysicalMemory(_))
        ));
        let mut actual = [0; 16];
        memory.read(DESTINATION, &mut actual).unwrap();
        assert_eq!(actual, sentinel);
    }

    #[test]
    fn rejects_tiled_to_linear_output_below_documented_dimension_minimum() {
        let mut bad = request(SOURCE, DESTINATION, DISPLAY_TRANSFER_CROP);
        bad.output_width = 48;
        assert_eq!(
            display_transfer_buffer_sizes(bad),
            Err(DisplayTransferError::OutputDimensionsTooSmall {
                width: 48,
                height: 64,
            })
        );
    }
}
