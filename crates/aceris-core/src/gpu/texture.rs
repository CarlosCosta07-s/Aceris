//! PICA200 2D texture-unit decoding and software sampling.
//!
//! Supported storage includes RGBA8/RGB8, HILO8, packed 16-bit color,
//! intensity and alpha formats, I4/A4, ETC1 and ETC1A4. Texels use 8x8 Morton
//! tiles; the sampler supports wrap modes, nearest/bilinear filtering and
//! mip-level selection/blending. Cube-map face selection and sampling exist
//! as building blocks ([`cube_face_coordinates`], [`PicaTextureUnit::sample_cube`])
//! and the fragment pipeline uses them for unit 0 (direction = s, t, texcoord0
//! w); 2D/cube shadow comparison and projected 2D coordinates are handled by
//! the fragment pipeline. Reserved unit types remain explicit unsupported cases.
//!
//! The fragment pipeline consumes perspective-correct interpolated coordinates
//! and screen-derivative LOD values to connect texture sampling to TEV.

use super::physical_memory::{
    GpuPhysicalMemory, GpuPhysicalMemoryError, GpuPhysicalMemoryRangeRevision,
};
use super::pica200::Pica200;
use std::collections::{HashMap, VecDeque};

/// PICA register selecting enabled texture units and shared texture routing.
pub const REG_TEXUNIT_CONFIG: u16 = 0x080;
/// Number of ordinary sampled 2D texture units.
pub const PICA_TEXTURE_UNIT_COUNT: usize = 3;
const TILE_EDGE: usize = 8;
const TILE_PIXELS: usize = TILE_EDGE * TILE_EDGE;
/// Azahar's PICA surface representation stores at most eight mip levels.
const MAX_PICA_MIP_LEVELS: u8 = 8;

/// Register addresses for border color, dimensions, parameters, base address
/// and pixel format, respectively, for texture units 0, 1 and 2.
const UNIT_REGISTERS: [[u16; 5]; PICA_TEXTURE_UNIT_COUNT] = [
    [0x081, 0x082, 0x083, 0x085, 0x08E],
    [0x091, 0x092, 0x093, 0x095, 0x096],
    [0x099, 0x09A, 0x09B, 0x09D, 0x09E],
];

/// GPUREG_TEXUNITn_LOD: bias in bits 0..12, max level in 16..19, min level in
/// 24..27. Layout from public documentation, not verified on hardware.
const LOD_REGISTERS: [u16; PICA_TEXTURE_UNIT_COUNT] = [0x084, 0x094, 0x09C];

/// Texture formats implemented by the software sampler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PicaTextureFormat {
    Rgba8,
    Rgb8,
    Rgba5551,
    Rgb565,
    Rgba4444,
    IntensityAlpha8,
    /// Two 8-bit components: HI is returned as red, LO as green.
    HiLo8,
    Intensity8,
    Alpha8,
    IntensityAlpha44,
    /// 4-bit intensity, two texels per byte (even texel in the low nibble).
    Intensity4,
    /// 4-bit alpha, two texels per byte (even texel in the low nibble).
    Alpha4,
    /// ETC1 4x4 blocks, 8 bytes each.
    Etc1,
    /// ETC1 color block preceded by an 8-byte 4-bit alpha block.
    Etc1A4,
}

impl PicaTextureFormat {
    fn decode(unit: usize, value: u32) -> Result<Self, PicaTextureError> {
        match value & 0xF {
            0x0 => Ok(Self::Rgba8),
            0x1 => Ok(Self::Rgb8),
            0x2 => Ok(Self::Rgba5551),
            0x3 => Ok(Self::Rgb565),
            0x4 => Ok(Self::Rgba4444),
            0x5 => Ok(Self::IntensityAlpha8),
            0x6 => Ok(Self::HiLo8),
            0x7 => Ok(Self::Intensity8),
            0x8 => Ok(Self::Alpha8),
            0x9 => Ok(Self::IntensityAlpha44),
            0xA => Ok(Self::Intensity4),
            0xB => Ok(Self::Alpha4),
            0xC => Ok(Self::Etc1),
            0xD => Ok(Self::Etc1A4),
            other => Err(PicaTextureError::UnsupportedFormat {
                unit,
                format: other as u8,
            }),
        }
    }

    /// Storage size of one texel in bits (block formats are averaged).
    const fn bits_per_texel(self) -> usize {
        match self {
            Self::Intensity4 | Self::Alpha4 | Self::Etc1 => 4,
            Self::Etc1A4 => 8,
            other => other.bytes_per_texel() * 8,
        }
    }

    const fn bytes_per_texel(self) -> usize {
        match self {
            // Sub-byte and block formats are addressed through bits_per_texel.
            Self::Intensity4 | Self::Alpha4 | Self::Etc1 | Self::Etc1A4 => 0,
            Self::Rgba8 => 4,
            Self::Rgb8 => 3,
            Self::Rgba5551
            | Self::Rgb565
            | Self::Rgba4444
            | Self::IntensityAlpha8
            | Self::HiLo8 => 2,
            Self::Intensity8 | Self::Alpha8 | Self::IntensityAlpha44 => 1,
        }
    }

    // DERIVED FROM AZAHAR
    // Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/texture/texture_decode.cpp
    // Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/common/color.h
    // Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
    // Upstream file license: texture_decode.cpp GPL-2.0-or-later; color.h GPL-3.0-or-later
    // Ported on: 2026-12-16
    // Aceris changes: re-express the RGB8, HILO8, IA8 and A8 channel layouts in Rust.
    // See docs/AZAHAR_PROVENANCE.md for details.
    fn decode_texel(self, data: &[u8]) -> [u8; 4] {
        match self {
            // PICA RGBA8 is stored in little-endian ABGR byte order.
            Self::Rgba8 => [data[3], data[2], data[1], data[0]],
            Self::Rgb8 => [data[2], data[1], data[0], 255],
            // PICA HILO8 stores LO first and HI second; HI maps to red.
            Self::HiLo8 => [data[1], data[0], 0, 255],
            Self::Rgba5551 => {
                let packed = u16::from_le_bytes([data[0], data[1]]);
                [
                    expand_5((packed >> 11) & 0x1F),
                    expand_5((packed >> 6) & 0x1F),
                    expand_5((packed >> 1) & 0x1F),
                    if packed & 1 != 0 { 255 } else { 0 },
                ]
            }
            Self::Rgb565 => {
                let packed = u16::from_le_bytes([data[0], data[1]]);
                [
                    expand_5((packed >> 11) & 0x1F),
                    expand_6((packed >> 5) & 0x3F),
                    expand_5(packed & 0x1F),
                    255,
                ]
            }
            Self::Rgba4444 => {
                let packed = u16::from_le_bytes([data[0], data[1]]);
                [
                    expand_4((packed >> 12) & 0xF),
                    expand_4((packed >> 8) & 0xF),
                    expand_4((packed >> 4) & 0xF),
                    expand_4(packed & 0xF),
                ]
            }
            Self::IntensityAlpha8 => [data[1], data[1], data[1], data[0]],
            Self::Intensity8 => [data[0], data[0], data[0], 255],
            Self::Alpha8 => [0, 0, 0, data[0]],
            Self::IntensityAlpha44 => {
                let intensity = (data[0] >> 4) * 17;
                let alpha = (data[0] & 0xF) * 17;
                [intensity, intensity, intensity, alpha]
            }
            // Handled by the nibble and block readers; never reached through
            // the byte-addressed path.
            Self::Intensity4 | Self::Alpha4 | Self::Etc1 | Self::Etc1A4 => [0; 4],
        }
    }
}

const fn expand_4(value: u16) -> u8 {
    ((value << 4) | value) as u8
}

const fn expand_5(value: u16) -> u8 {
    ((value << 3) | (value >> 2)) as u8
}

const fn expand_6(value: u16) -> u8 {
    ((value << 2) | (value >> 4)) as u8
}

/// PICA texture types selected by the texture-0 parameter register.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PicaTextureType {
    Texture2D,
    TextureCube,
    Shadow2D,
    Projection2D,
    ShadowCube,
    Disabled,
    Reserved(u8),
}

impl PicaTextureType {
    pub(crate) const fn from_register(value: u32) -> Self {
        match value & 0x7 {
            0 => Self::Texture2D,
            1 => Self::TextureCube,
            2 => Self::Shadow2D,
            3 => Self::Projection2D,
            4 => Self::ShadowCube,
            5 => Self::Disabled,
            other => Self::Reserved(other as u8),
        }
    }

    pub(crate) const fn raw_value(self) -> u8 {
        match self {
            Self::Texture2D => 0,
            Self::TextureCube => 1,
            Self::Shadow2D => 2,
            Self::Projection2D => 3,
            Self::ShadowCube => 4,
            Self::Disabled => 5,
            Self::Reserved(value) => value,
        }
    }
}

/// Texture-coordinate wrapping mode selected by the three-bit S/T fields.
///
/// Values 4 and 5 are asymmetric modes; values 6 and 7 are repeat aliases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicaTextureWrap {
    ClampToEdge,
    ClampToBorder,
    Repeat,
    MirroredRepeat,
    ClampToEdge2,
    ClampToBorder2,
    Repeat2,
    Repeat3,
}

impl PicaTextureWrap {
    fn decode(unit: usize, axis: PicaTextureAxis, value: u32) -> Result<Self, PicaTextureError> {
        match value {
            0 => Ok(Self::ClampToEdge),
            1 => Ok(Self::ClampToBorder),
            2 => Ok(Self::Repeat),
            3 => Ok(Self::MirroredRepeat),
            4 => Ok(Self::ClampToEdge2),
            5 => Ok(Self::ClampToBorder2),
            6 => Ok(Self::Repeat2),
            7 => Ok(Self::Repeat3),
            other => Err(PicaTextureError::UnsupportedWrap {
                unit,
                axis,
                mode: other as u8,
            }),
        }
    }
}

/// Texture-coordinate axis used in configuration errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicaTextureAxis {
    S,
    T,
}

/// Texture filtering mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicaTextureFilter {
    Nearest,
    Linear,
}

impl PicaTextureFilter {
    fn decode(unit: usize, minifying: bool, value: u32) -> Result<Self, PicaTextureError> {
        match value {
            0 => Ok(Self::Nearest),
            1 => Ok(Self::Linear),
            other => Err(PicaTextureError::UnsupportedFilter {
                unit,
                minifying,
                value: other as u8,
            }),
        }
    }
}

/// Register holding the first additional cube-map face address (-X).
/// Positive X uses the ordinary texture-unit-0 base-address register.
pub const REG_TEXUNIT0_CUBE_FACE_BASE: u16 = 0x086;

/// Cube-map faces in hardware order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicaCubeFace {
    PositiveX,
    NegativeX,
    PositiveY,
    NegativeY,
    PositiveZ,
    NegativeZ,
}

impl PicaCubeFace {
    pub const ALL: [Self; 6] = [
        Self::PositiveX,
        Self::NegativeX,
        Self::PositiveY,
        Self::NegativeY,
        Self::PositiveZ,
        Self::NegativeZ,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Reads the six physical face addresses of texture unit 0.
///
/// Positive X uses TEXUNIT0's ordinary base address. The five additional
/// face registers contain only the low 22 address bits; bits 22..27 are
/// shared with the base address. Registers store addresses in 8-byte units.
pub fn cube_face_addresses(pica: &Pica200) -> [u32; 6] {
    const ADDRESS_MASK: u32 = 0x0FFF_FFFF;
    const CUBE_FACE_MASK: u32 = 0x003F_FFFF;
    let base_address = pica.register(UNIT_REGISTERS[0][3]).unwrap_or(0) & ADDRESS_MASK;
    let shared_high_bits = base_address & !CUBE_FACE_MASK;
    let mut addresses = [0u32; 6];
    addresses[0] = base_address << 3;

    for (index, address) in addresses.iter_mut().enumerate().skip(1) {
        let face_address = pica
            .register(REG_TEXUNIT0_CUBE_FACE_BASE + (index as u16 - 1))
            .unwrap_or(0)
            & CUBE_FACE_MASK;
        *address = (shared_high_bits | face_address) << 3;
    }
    addresses
}

/// Returns the six face addresses when texture unit 0 is configured as
/// TextureCube or ShadowCube, otherwise `None`.
pub fn unit0_cube_faces(pica: &Pica200) -> Option<[u32; 6]> {
    let enabled = pica.register(REG_TEXUNIT_CONFIG).unwrap_or(0) & 1 != 0;
    let parameters = pica.register(UNIT_REGISTERS[0][2]).unwrap_or(0);
    let texture_type = PicaTextureType::from_register(parameters >> 28);
    (enabled
        && matches!(
            texture_type,
            PicaTextureType::TextureCube | PicaTextureType::ShadowCube
        ))
    .then(|| cube_face_addresses(pica))
}

/// Shadow-map sampling parameters for texture unit 0 (GPUREG_TEXUNIT0_SHADOW).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PicaShadowTexture {
    /// Shadow2D coordinates may be divided by texcoord0 W; ShadowCube always
    /// derives its face, UVs and comparison depth from the 3D direction.
    pub orthographic: bool,
    /// True when the depth map is stored across the six cube faces.
    pub cube: bool,
    /// 23-bit depth bias, applied at 24-bit depth scale as `bias << 1`.
    pub bias: u32,
}

/// Returns the shadow-sampling parameters for Shadow2D and ShadowCube unit 0.
pub fn unit0_shadow_texture(pica: &Pica200) -> Option<PicaShadowTexture> {
    let enabled = pica.register(REG_TEXUNIT_CONFIG).unwrap_or(0) & 1 != 0;
    let parameters = pica.register(UNIT_REGISTERS[0][2]).unwrap_or(0);
    let cube = match PicaTextureType::from_register(parameters >> 28) {
        PicaTextureType::Shadow2D => false,
        PicaTextureType::ShadowCube => true,
        _ => return None,
    };
    if !enabled {
        return None;
    }
    let shadow = pica.register(0x08B).unwrap_or(0);
    Some(PicaShadowTexture {
        orthographic: shadow & 1 != 0,
        cube,
        bias: (shadow >> 1) & 0x7F_FFFF,
    })
}

/// Maps a direction vector to a cube face and normalized face coordinates
/// using the conventional major-axis projection. Returns `None` for a zero or
/// non-finite vector.
pub fn cube_face_coordinates(x: f32, y: f32, z: f32) -> Option<(PicaCubeFace, f32, f32)> {
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return None;
    }
    let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
    let major = ax.max(ay).max(az);
    if major == 0.0 {
        return None;
    }
    // Match the PICA face selector: X wins only when strictly greater
    // than both other axes, then Y wins when strictly greater than Z;
    // ties fall through to Z.
    let (face, sc, tc) = if ax > ay && ax > az {
        if x > 0.0 {
            (PicaCubeFace::PositiveX, -z, -y)
        } else {
            (PicaCubeFace::NegativeX, z, -y)
        }
    } else if ay > az {
        if y > 0.0 {
            (PicaCubeFace::PositiveY, x, z)
        } else {
            (PicaCubeFace::NegativeY, x, -z)
        }
    } else if z > 0.0 {
        (PicaCubeFace::PositiveZ, x, -y)
    } else {
        (PicaCubeFace::NegativeZ, -x, -y)
    };
    Some((face, 0.5 * (sc / major + 1.0), 0.5 * (tc / major + 1.0)))
}

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_clipper.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-16
// Aceris changes: expose ConvertCubeCoord's major-axis projection for a caller-selected face so neighbouring directions can be differentiated in one face space.
// See docs/AZAHAR_PROVENANCE.md for details.
/// Projects a direction into an explicitly selected cubemap face.
///
/// Keeping the face fixed is useful when differentiating cube coordinates:
/// neighbouring fragments must be compared in the current fragment's face
/// coordinate system instead of independently switching faces at an edge.
pub(crate) fn cube_face_coordinates_on_face(
    face: PicaCubeFace,
    x: f32,
    y: f32,
    z: f32,
) -> Option<(f32, f32)> {
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return None;
    }

    let (major, sc, tc) = match face {
        PicaCubeFace::PositiveX => (x.abs(), -z, -y),
        PicaCubeFace::NegativeX => (x.abs(), z, -y),
        PicaCubeFace::PositiveY => (y.abs(), x, z),
        PicaCubeFace::NegativeY => (y.abs(), x, -z),
        PicaCubeFace::PositiveZ => (z.abs(), x, -y),
        PicaCubeFace::NegativeZ => (z.abs(), -x, -y),
    };
    if major == 0.0 {
        return None;
    }

    let coordinates = (0.5 * (sc / major + 1.0), 0.5 * (tc / major + 1.0));
    (coordinates.0.is_finite() && coordinates.1.is_finite()).then_some(coordinates)
}

/// Maximum number of decoded 8x8 tiles retained by one fragment render session.
/// At 256 bytes per decoded tile this bounds the payload to 256 KiB.
const MAX_CACHED_TEXTURE_TILES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TextureTileCacheKey {
    address: u32,
    format: PicaTextureFormat,
    tile_width: u8,
    tile_height: u8,
}

#[derive(Debug)]
struct CachedTextureTile {
    revision: GpuPhysicalMemoryRangeRevision,
    pixels: Box<[[u8; 4]; TILE_PIXELS]>,
}

/// Cumulative counters for a PICA software texture-tile cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicaTextureCacheStats {
    /// Texel requests served by a resident decoded tile.
    pub hits: u64,
    /// Texel requests that required a cache miss.
    pub misses: u64,
    /// Successful source-tile decodes.
    pub decoded_tiles: u64,
    /// Resident tiles removed to make room for a new entry.
    pub evicted_tiles: u64,
    /// Times a memory revision cleared at least one resident tile.
    pub invalidations: u64,
    /// Source bytes requested for successful tile decodes.
    pub physical_bytes_read: u64,
    /// Number of decoded tiles currently resident.
    pub resident_tiles: usize,
}

/// Bounded cache of decoded PICA texture tiles.
///
/// The cache is shared across draws in one fragment render session. Each decoded
/// tile carries the revisions of the physical pages it spans, so writes to
/// unrelated pages do not flush useful texture data.
#[derive(Debug, Default)]
pub struct PicaTextureCache {
    tiles: HashMap<TextureTileCacheKey, CachedTextureTile>,
    insertion_order: VecDeque<TextureTileCacheKey>,
    hits: u64,
    misses: u64,
    decoded_tiles: u64,
    evicted_tiles: u64,
    invalidations: u64,
    physical_bytes_read: u64,
}

impl PicaTextureCache {
    fn texel(
        &mut self,
        memory: &GpuPhysicalMemory,
        tile_address: u32,
        format: PicaTextureFormat,
        x: usize,
        y: usize,
        tile_width: usize,
        tile_height: usize,
    ) -> Result<[u8; 4], PicaTextureError> {
        let key = TextureTileCacheKey {
            address: tile_address,
            format,
            tile_width: tile_width as u8,
            tile_height: tile_height as u8,
        };
        let source_bytes = texture_tile_storage_bytes(format, tile_width, tile_height);
        let revision = memory
            .resource_revision_for_range(tile_address, source_bytes)
            .map_err(PicaTextureError::Memory)?;
        if let Some(tile) = self.tiles.get(&key) {
            if tile.revision == revision {
                self.hits = self.hits.saturating_add(1);
                return Ok(tile.pixels[morton_index(x, y)]);
            }
            self.invalidations = self.invalidations.saturating_add(1);
        } else if self.tiles.len() >= MAX_CACHED_TEXTURE_TILES {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.tiles.remove(&oldest);
                self.evicted_tiles = self.evicted_tiles.saturating_add(1);
            }
        }

        self.misses = self.misses.saturating_add(1);
        let decoded = decode_texture_tile(memory, tile_address, format, tile_width, tile_height)?;
        self.decoded_tiles = self.decoded_tiles.saturating_add(1);
        self.physical_bytes_read = self.physical_bytes_read.saturating_add(source_bytes as u64);
        let pixel = decoded[morton_index(x, y)];
        if !self.tiles.contains_key(&key) {
            self.insertion_order.push_back(key);
        }
        self.tiles.insert(
            key,
            CachedTextureTile {
                revision,
                pixels: decoded,
            },
        );
        Ok(pixel)
    }

    pub fn stats(&self) -> PicaTextureCacheStats {
        PicaTextureCacheStats {
            hits: self.hits,
            misses: self.misses,
            decoded_tiles: self.decoded_tiles,
            evicted_tiles: self.evicted_tiles,
            invalidations: self.invalidations,
            physical_bytes_read: self.physical_bytes_read,
            resident_tiles: self.tiles.len(),
        }
    }
}

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/texture/texture_decode.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-16
// Aceris changes: decode valid partial mip tiles only and read exact Morton/ETC storage extents; preserves alpha-only channel layouts.
// See docs/AZAHAR_PROVENANCE.md for details.
/// Returns the byte footprint of a Morton tile or ETC block grid with these dimensions.
fn texture_tile_storage_bytes(format: PicaTextureFormat, width: usize, height: usize) -> usize {
    match format {
        PicaTextureFormat::Etc1 => width.div_ceil(4) * height.div_ceil(4) * 8,
        PicaTextureFormat::Etc1A4 => width.div_ceil(4) * height.div_ceil(4) * 16,
        _ => width * height * format.bits_per_texel() / 8,
    }
}

/// Reads a Morton-ordered tile (up to 8x8) and converts its valid texels to RGBA8.
fn decode_texture_tile(
    memory: &GpuPhysicalMemory,
    tile_address: u32,
    format: PicaTextureFormat,
    tile_width: usize,
    tile_height: usize,
) -> Result<Box<[[u8; 4]; TILE_PIXELS]>, PicaTextureError> {
    debug_assert!((1..=TILE_EDGE).contains(&tile_width));
    debug_assert!((1..=TILE_EDGE).contains(&tile_height));
    let tile_bytes = texture_tile_storage_bytes(format, tile_width, tile_height);
    let mut raw = [0u8; 256];
    memory
        .read(tile_address, &mut raw[..tile_bytes])
        .map_err(PicaTextureError::Memory)?;
    let mut decoded = Box::new([[0u8; 4]; TILE_PIXELS]);

    for y in 0..tile_height {
        for x in 0..tile_width {
            let texel = morton_index(x, y);
            decoded[texel] = match format {
                PicaTextureFormat::Intensity4 | PicaTextureFormat::Alpha4 => {
                    let byte = raw[texel / 2];
                    let nibble = if texel.is_multiple_of(2) {
                        byte & 0xF
                    } else {
                        byte >> 4
                    };
                    let value = nibble * 17;
                    if format == PicaTextureFormat::Intensity4 {
                        [value, value, value, 255]
                    } else {
                        [0, 0, 0, value]
                    }
                }
                PicaTextureFormat::Etc1 | PicaTextureFormat::Etc1A4 => {
                    let blocks_per_row = tile_width.div_ceil(4);
                    let block = (y / 4) * blocks_per_row + x / 4;
                    let block_bytes = if format == PicaTextureFormat::Etc1A4 {
                        16
                    } else {
                        8
                    };
                    let block_start = block * block_bytes;
                    let (alpha_start, color_start) = if format == PicaTextureFormat::Etc1A4 {
                        (Some(block_start), block_start + 8)
                    } else {
                        (None, block_start)
                    };
                    let pixel = (x & 3) * 4 + (y & 3);
                    let color_word =
                        u64::from_le_bytes(raw[color_start..color_start + 8].try_into().unwrap());
                    let [red, green, blue] = etc1_texel(color_word, pixel);
                    let alpha = alpha_start.map_or(255, |start| {
                        let word = u64::from_le_bytes(raw[start..start + 8].try_into().unwrap());
                        (((word >> (pixel * 4)) & 0xF) as u8) * 17
                    });
                    [red, green, blue, alpha]
                }
                _ => {
                    let bytes_per_texel = format.bytes_per_texel();
                    let start = texel * bytes_per_texel;
                    format.decode_texel(&raw[start..start + bytes_per_texel])
                }
            };
        }
    }

    Ok(decoded)
}

/// Decoded PICA200 texture-unit state for a 2D texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PicaTextureUnit {
    pub unit: usize,
    pub enabled: bool,
    pub address: u32,
    pub width: u16,
    pub height: u16,
    pub format: PicaTextureFormat,
    pub wrap_s: PicaTextureWrap,
    pub wrap_t: PicaTextureWrap,
    pub magnification_filter: PicaTextureFilter,
    pub minification_filter: PicaTextureFilter,
    pub mipmap_filter_linear: bool,
    /// Highest mip level stored after level 0 (0 means no mipmaps).
    pub max_level: u8,
    /// Lowest mip level the sampler may select.
    pub min_level: u8,
    /// LOD bias as signed fixed point with 8 fractional bits.
    pub lod_bias_fixed: i16,
    pub border_color: [u8; 4],
}

impl PicaTextureUnit {
    fn disabled(unit: usize, border_color: [u8; 4]) -> Self {
        Self {
            unit,
            enabled: false,
            address: 0,
            width: 0,
            height: 0,
            format: PicaTextureFormat::Rgba8,
            wrap_s: PicaTextureWrap::ClampToEdge,
            wrap_t: PicaTextureWrap::ClampToEdge,
            magnification_filter: PicaTextureFilter::Nearest,
            minification_filter: PicaTextureFilter::Nearest,
            mipmap_filter_linear: false,
            max_level: 0,
            min_level: 0,
            lod_bias_fixed: 0,
            border_color,
        }
    }

    /// Returns a neutral disabled unit when this draw does not reference it.
    ///
    /// Skipping descriptor decoding is intentional: games may leave stale or
    /// invalid registers in enabled units that are not consumed by TEV/lighting.
    pub(crate) fn from_pica_if_sampled(
        pica: &Pica200,
        unit: usize,
        sampled: bool,
    ) -> Result<Self, PicaTextureError> {
        if sampled {
            return Self::from_pica(pica, unit);
        }
        if unit >= PICA_TEXTURE_UNIT_COUNT {
            return Err(PicaTextureError::InvalidUnit { unit });
        }
        Ok(Self::disabled(unit, [0; 4]))
    }

    /// Decodes one of the three guest-configured 2D texture units.
    ///
    /// The address register stores the physical base in 8-byte units. Width
    /// and height are taken directly from the documented 11-bit fields.
    pub fn from_pica(pica: &Pica200, unit: usize) -> Result<Self, PicaTextureError> {
        let registers = UNIT_REGISTERS
            .get(unit)
            .ok_or(PicaTextureError::InvalidUnit { unit })?;
        let config = pica.register(REG_TEXUNIT_CONFIG).unwrap_or(0);
        let enabled = config & (1 << unit) != 0;
        let border = pica.register(registers[0]).unwrap_or(0);
        let border_color = [
            border as u8,
            (border >> 8) as u8,
            (border >> 16) as u8,
            (border >> 24) as u8,
        ];
        if !enabled {
            // Disabled units may legitimately have zero dimensions and an
            // uninitialized format register. Preserve their disabled state
            // without interpreting irrelevant register contents.
            return Ok(Self::disabled(unit, border_color));
        }

        let dimensions = pica.register(registers[1]).unwrap_or(0);
        let parameters = pica.register(registers[2]).unwrap_or(0);
        let address_register = pica.register(registers[3]).unwrap_or(0);
        let format_register = pica.register(registers[4]).unwrap_or(0);
        let lod = pica.register(LOD_REGISTERS[unit]).unwrap_or(0);

        let texture_type = PicaTextureType::from_register(parameters >> 28);
        // Only unit 0 consumes this selector. Cube maps and shadow maps
        // decode their common 2D image layout here; the fragment pipeline
        // applies face selection and depth comparison from the captured type.
        if unit == 0 && texture_type == PicaTextureType::Disabled {
            // The texture-0 type selector can disable this unit even while
            // its ordinary enable bit remains set. The shader samples zero.
            return Ok(Self::disabled(unit, border_color));
        }
        if unit == 0
            && !matches!(
                texture_type,
                PicaTextureType::Texture2D
                    | PicaTextureType::Projection2D
                    | PicaTextureType::TextureCube
                    | PicaTextureType::Shadow2D
                    | PicaTextureType::ShadowCube
            )
        {
            return Err(PicaTextureError::UnsupportedType {
                unit,
                texture_type: texture_type.raw_value(),
            });
        }

        let width = ((dimensions >> 16) & 0x7FF) as u16;
        let height = (dimensions & 0x7FF) as u16;
        if !(8..=1024).contains(&width)
            || !(8..=1024).contains(&height)
            || !width.is_power_of_two()
            || !height.is_power_of_two()
        {
            return Err(PicaTextureError::InvalidDimensions {
                unit,
                width,
                height,
            });
        }

        Ok(Self {
            unit,
            enabled,
            address: (address_register & 0x0FFF_FFFF) << 3,
            width,
            height,
            format: PicaTextureFormat::decode(unit, format_register)?,
            wrap_t: PicaTextureWrap::decode(unit, PicaTextureAxis::T, (parameters >> 8) & 0x7)?,
            wrap_s: PicaTextureWrap::decode(unit, PicaTextureAxis::S, (parameters >> 12) & 0x7)?,
            magnification_filter: PicaTextureFilter::decode(unit, false, (parameters >> 1) & 1)?,
            minification_filter: PicaTextureFilter::decode(unit, true, (parameters >> 2) & 1)?,
            mipmap_filter_linear: parameters & (1 << 24) != 0,
            max_level: ((lod >> 16) & 0xF) as u8,
            min_level: ((lod >> 24) & 0xF) as u8,
            // Sign-extend the 13-bit field.
            lod_bias_fixed: (((lod & 0x1FFF) << 3) as u16 as i16) >> 3,
            border_color,
        })
    }

    /// Samples a cube map: picks the face for the direction, then samples that
    /// face's 2D image (same size/format/filters as this unit) at the derived
    /// coordinates. `faces` holds the six physical byte addresses in
    /// [`PicaCubeFace`] order.
    pub fn sample_cube(
        &self,
        memory: &GpuPhysicalMemory,
        faces: &[u32; 6],
        direction: [f32; 3],
        lod: f32,
    ) -> Result<[f32; 4], PicaTextureError> {
        let mut cache = PicaTextureCache::default();
        self.sample_cube_with_cache(memory, faces, direction, lod, &mut cache)
    }

    pub(crate) fn sample_cube_with_cache(
        &self,
        memory: &GpuPhysicalMemory,
        faces: &[u32; 6],
        direction: [f32; 3],
        lod: f32,
        cache: &mut PicaTextureCache,
    ) -> Result<[f32; 4], PicaTextureError> {
        let [x, y, z] = direction;
        let Some((face, s, t)) = cube_face_coordinates(x, y, z) else {
            return Err(PicaTextureError::InvalidCoordinates { s: x, t: y });
        };
        let mut face_unit = *self;
        face_unit.address = faces[face.index()];
        // Face edges must not wrap into the opposite side of the same image.
        face_unit.wrap_s = PicaTextureWrap::ClampToEdge;
        face_unit.wrap_t = PicaTextureWrap::ClampToEdge;
        face_unit.sample_lod_with_limit(
            memory,
            s.clamp(0.0, 1.0),
            t.clamp(0.0, 1.0),
            lod,
            face_unit.highest_cube_level(),
            cache,
        )
    }

    /// Samples normalized texture coordinates using the selected min/mag filter.
    ///
    /// This samples mip level zero. Use [`Self::sample_lod`] when the caller
    /// has a level-of-detail estimate.
    pub fn sample(
        &self,
        memory: &GpuPhysicalMemory,
        s: f32,
        t: f32,
        minifying: bool,
    ) -> Result<[f32; 4], PicaTextureError> {
        let mut cache = PicaTextureCache::default();
        self.sample_with_cache(memory, s, t, minifying, &mut cache)
    }

    /// Samples this texture using a caller-owned cache that can be reused
    /// across many texel requests and draws. Physical-memory writes invalidate
    /// cached decoded tiles before the next lookup.
    pub fn sample_with_cache(
        &self,
        memory: &GpuPhysicalMemory,
        s: f32,
        t: f32,
        minifying: bool,
        cache: &mut PicaTextureCache,
    ) -> Result<[f32; 4], PicaTextureError> {
        self.check_sample_input(s, t)?;
        let filter = if minifying {
            self.minification_filter
        } else {
            self.magnification_filter
        };
        self.sample_level(memory, cache, 0, filter, s, t)
    }

    /// Samples with an explicit level of detail (log2 of texels per pixel).
    ///
    /// The guest bias is added before clamping the LOD to the configured
    /// min/max levels and the levels available in the texture. The clamped LOD
    /// then selects magnification (at or below zero) or minification; linear
    /// mip filtering blends the two neighbouring levels. Level layout,
    /// rounding and the LOD register encoding are not verified on hardware.
    pub fn sample_lod(
        &self,
        memory: &GpuPhysicalMemory,
        s: f32,
        t: f32,
        lod: f32,
    ) -> Result<[f32; 4], PicaTextureError> {
        let mut cache = PicaTextureCache::default();
        self.sample_lod_with_cache(memory, s, t, lod, &mut cache)
    }

    pub(crate) fn sample_lod_with_cache(
        &self,
        memory: &GpuPhysicalMemory,
        s: f32,
        t: f32,
        lod: f32,
        cache: &mut PicaTextureCache,
    ) -> Result<[f32; 4], PicaTextureError> {
        self.sample_lod_with_limit(memory, s, t, lod, self.highest_level(), cache)
    }

    fn sample_lod_with_limit(
        &self,
        memory: &GpuPhysicalMemory,
        s: f32,
        t: f32,
        lod: f32,
        highest_valid_level: u8,
        cache: &mut PicaTextureCache,
    ) -> Result<[f32; 4], PicaTextureError> {
        self.check_sample_input(s, t)?;
        if !lod.is_finite() {
            return Err(PicaTextureError::InvalidCoordinates { s, t });
        }
        let lod = lod + f32::from(self.lod_bias_fixed) / 256.0;
        let top = f32::from(highest_valid_level.min(self.max_level));
        let bottom = f32::from(self.min_level).min(top);
        // Azahar maps PICA min_level/max_level to GL_TEXTURE_MIN_LOD/MAX_LOD.
        // OpenGL clamps lambda before deciding between magnification/minification.
        // See OpenGL 2.0 specification, section 3.8.8:
        // https://registry.khronos.org/OpenGL/specs/gl/glspec20.pdf
        let lod = lod.clamp(bottom, top);
        if lod <= 0.0 {
            return self.sample_level(memory, cache, 0, self.magnification_filter, s, t);
        }
        let filter = self.minification_filter;
        if self.mipmap_filter_linear {
            let lower = lod.floor();
            let upper = lod.ceil();
            let first = self.sample_level(memory, cache, lower as usize, filter, s, t)?;
            if lower == upper {
                return Ok(first);
            }
            let second = self.sample_level(memory, cache, upper as usize, filter, s, t)?;
            let amount = lod - lower;
            Ok(std::array::from_fn(|channel| {
                first[channel] + (second[channel] - first[channel]) * amount
            }))
        } else {
            self.sample_level(memory, cache, lod.round() as usize, filter, s, t)
        }
    }

    /// Largest valid PICA level for ordinary 2D textures.
    ///
    /// Azahar's 2D texture cache caps its mip chain when either dimension
    /// reaches one 8x8 tile; cubemaps use their configured full face chain.
    fn highest_level(&self) -> u8 {
        let (mut width, mut height, mut level) = (self.width, self.height, 0u8);
        while width > TILE_EDGE as u16 && height > TILE_EDGE as u16 {
            level += 1;
            width >>= 1;
            height >>= 1;
        }
        level
    }

    // DERIVED FROM AZAHAR
    // Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/rasterizer_cache/surface_params.h
    // Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_opengl/gl_rasterizer.cpp
    // Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
    // Upstream file license: surface_params.h and gl_rasterizer.cpp GPL-3.0-or-later
    // Ported on: 2026-12-16
    // Aceris changes: cap cube mip levels to the eight entries supported by the reference surface cache.
    // See docs/AZAHAR_PROVENANCE.md for details.
    /// Cubemap faces retain mip levels down to 4x4, subject to the eight-level
    /// PICA surface limit (maximum level index 7).
    fn highest_cube_level(&self) -> u8 {
        const MIN_CUBE_MIP_EDGE: u16 = 4;
        let mut dimension = self.width.min(self.height);
        let mut level = 0u8;
        while dimension > MIN_CUBE_MIP_EDGE && level < MAX_PICA_MIP_LEVELS - 1 {
            level += 1;
            dimension >>= 1;
        }
        level
    }

    fn check_sample_input(&self, s: f32, t: f32) -> Result<(), PicaTextureError> {
        if !self.enabled {
            return Err(PicaTextureError::Disabled { unit: self.unit });
        }
        if !s.is_finite() || !t.is_finite() {
            return Err(PicaTextureError::InvalidCoordinates { s, t });
        }
        Ok(())
    }

    fn sample_level(
        &self,
        memory: &GpuPhysicalMemory,
        cache: &mut PicaTextureCache,
        level: usize,
        filter: PicaTextureFilter,
        s: f32,
        t: f32,
    ) -> Result<[f32; 4], PicaTextureError> {
        let geometry = self.level_geometry(level)?;
        let rgba = match filter {
            PicaTextureFilter::Nearest => self.sample_nearest(memory, cache, geometry, s, t)?,
            PicaTextureFilter::Linear => self.sample_linear(memory, cache, geometry, s, t)?,
        };
        Ok(rgba.map(|channel| f32::from(channel) / 255.0))
    }

    /// Address and dimensions of a mip level. Levels are tightly packed after
    /// the preceding level using the actual halved dimensions.
    fn level_geometry(&self, level: usize) -> Result<LevelGeometry, PicaTextureError> {
        let mut address = u64::from(self.address);
        let mut width = usize::from(self.width);
        let mut height = usize::from(self.height);
        for _ in 0..level {
            let texels = width
                .checked_mul(height)
                .ok_or(PicaTextureError::AddressOverflow)?;
            let bits = texels
                .checked_mul(self.format.bits_per_texel())
                .ok_or(PicaTextureError::AddressOverflow)?;
            let bytes =
                u64::try_from(bits.div_ceil(8)).map_err(|_| PicaTextureError::AddressOverflow)?;
            address = address
                .checked_add(bytes)
                .ok_or(PicaTextureError::AddressOverflow)?;
            width = (width / 2).max(1);
            height = (height / 2).max(1);
        }
        let address = u32::try_from(address).map_err(|_| PicaTextureError::AddressOverflow)?;
        Ok(LevelGeometry {
            address,
            width,
            height,
        })
    }

    fn sample_nearest(
        &self,
        memory: &GpuPhysicalMemory,
        cache: &mut PicaTextureCache,
        level: LevelGeometry,
        s: f32,
        t: f32,
    ) -> Result<[u8; 4], PicaTextureError> {
        let Some(s) = wrap_coordinate(s, self.wrap_s) else {
            return Ok(self.border_color);
        };
        let Some(t) = wrap_coordinate(t, self.wrap_t) else {
            return Ok(self.border_color);
        };

        let mut x = (s * level.width as f32).floor() as i64;
        let mut y = (t * level.height as f32).floor() as i64;
        if s == 1.0
            && matches!(
                self.wrap_s,
                PicaTextureWrap::ClampToEdge | PicaTextureWrap::ClampToEdge2
            )
        {
            x = level.width as i64 - 1;
        }
        if t == 1.0
            && matches!(
                self.wrap_t,
                PicaTextureWrap::ClampToEdge | PicaTextureWrap::ClampToEdge2
            )
        {
            y = level.height as i64 - 1;
        }
        // Texture rows are stored bottom to top: t = 0 selects the last row
        // of the stored data.
        y = level.height as i64 - 1 - y;
        self.read_wrapped_texel(memory, cache, level, x, y)
    }

    fn sample_linear(
        &self,
        memory: &GpuPhysicalMemory,
        cache: &mut PicaTextureCache,
        level: LevelGeometry,
        s: f32,
        t: f32,
    ) -> Result<[u8; 4], PicaTextureError> {
        let Some(s) = wrap_coordinate(s, self.wrap_s) else {
            return Ok(self.border_color);
        };
        let Some(t) = wrap_coordinate(t, self.wrap_t) else {
            return Ok(self.border_color);
        };

        // Same bottom-to-top row order as the nearest path.
        let t = 1.0 - t;
        let x = f64::from(s) * level.width as f64 - 0.5;
        let y = f64::from(t) * level.height as f64 - 0.5;
        if !x.is_finite() || !y.is_finite() {
            return Err(PicaTextureError::InvalidCoordinates { s, t });
        }
        let x_floor = x.floor();
        let y_floor = y.floor();
        let x0 = x_floor as i64;
        let y0 = y_floor as i64;
        let x1 = x0.saturating_add(1);
        let y1 = y0.saturating_add(1);
        let amount_x = (x - x_floor) as f32;
        let amount_y = (y - y_floor) as f32;

        let c00 = self.read_wrapped_texel(memory, cache, level, x0, y0)?;
        let c10 = self.read_wrapped_texel(memory, cache, level, x1, y0)?;
        let c01 = self.read_wrapped_texel(memory, cache, level, x0, y1)?;
        let c11 = self.read_wrapped_texel(memory, cache, level, x1, y1)?;

        let mut result = [0; 4];
        for channel in 0..4 {
            let top = f32::from(c00[channel])
                + (f32::from(c10[channel]) - f32::from(c00[channel])) * amount_x;
            let bottom = f32::from(c01[channel])
                + (f32::from(c11[channel]) - f32::from(c01[channel])) * amount_x;
            result[channel] = (top + (bottom - top) * amount_y).round().clamp(0.0, 255.0) as u8;
        }
        Ok(result)
    }

    fn read_wrapped_texel(
        &self,
        memory: &GpuPhysicalMemory,
        cache: &mut PicaTextureCache,
        level: LevelGeometry,
        x: i64,
        y: i64,
    ) -> Result<[u8; 4], PicaTextureError> {
        let Some(x) = wrap_index(x, level.width, self.wrap_s) else {
            return Ok(self.border_color);
        };
        let Some(y) = wrap_index(y, level.height, self.wrap_t) else {
            return Ok(self.border_color);
        };

        let tiles_per_row = level.width.div_ceil(TILE_EDGE);
        let tile_index = (y / TILE_EDGE)
            .checked_mul(tiles_per_row)
            .and_then(|value| value.checked_add(x / TILE_EDGE))
            .ok_or(PicaTextureError::AddressOverflow)?;
        let in_tile_x = x & 7;
        let in_tile_y = y & 7;
        let format = self.format;
        let tile_bytes = texture_tile_storage_bytes(format, TILE_EDGE, TILE_EDGE);
        let tile_address = tile_index
            .checked_mul(tile_bytes)
            .and_then(|offset| u64::from(level.address).checked_add(offset as u64))
            .filter(|&value| value <= u64::from(u32::MAX))
            .ok_or(PicaTextureError::AddressOverflow)? as u32;
        let tile_origin_x = (x / TILE_EDGE) * TILE_EDGE;
        let tile_origin_y = (y / TILE_EDGE) * TILE_EDGE;
        let tile_width = (level.width - tile_origin_x).min(TILE_EDGE);
        let tile_height = (level.height - tile_origin_y).min(TILE_EDGE);
        cache.texel(
            memory,
            tile_address,
            format,
            in_tile_x,
            in_tile_y,
            tile_width,
            tile_height,
        )
    }
}

/// Location and size of one mip level.
#[derive(Clone, Copy, Debug)]
struct LevelGeometry {
    address: u32,
    width: usize,
    height: usize,
}

const ETC1_MODIFIERS: [[i16; 4]; 8] = [
    [2, 8, -2, -8],
    [5, 17, -5, -17],
    [9, 29, -9, -29],
    [13, 42, -13, -42],
    [18, 60, -18, -60],
    [24, 80, -24, -80],
    [33, 106, -33, -106],
    [47, 183, -47, -183],
];

/// Decodes one ETC1 texel. `word` is the 64-bit block with the fields laid out
/// as in the public ETC1 definition; `pixel` is `x * 4 + y` within the block.
/// The 3DS stores the word little-endian; that byte order is unverified.
fn etc1_texel(word: u64, pixel: usize) -> [u8; 3] {
    // The public definition numbers bytes most-significant first, so byte 0
    // of the block is bits 63..56 of the word.
    let byte = |index: usize| ((word >> (56 - index * 8)) & 0xFF) as i32;
    let flags = byte(3);
    let differential = flags & 2 != 0;
    let flip = flags & 1 != 0;
    let (base1, base2) = if differential {
        let channel = |index: usize| {
            let first = byte(index) >> 3;
            let delta = ((byte(index) & 7) << 5) as i8 as i32 >> 5;
            (
                (first << 3) | (first >> 2),
                (((first + delta) & 0x1F) << 3) | (((first + delta) & 0x1F) >> 2),
            )
        };
        let (r1, r2) = channel(0);
        let (g1, g2) = channel(1);
        let (b1, b2) = channel(2);
        ([r1, g1, b1], [r2, g2, b2])
    } else {
        let channel = |index: usize| {
            let high = byte(index) >> 4;
            let low = byte(index) & 0xF;
            ((high << 4) | high, (low << 4) | low)
        };
        let (r1, r2) = channel(0);
        let (g1, g2) = channel(1);
        let (b1, b2) = channel(2);
        ([r1, g1, b1], [r2, g2, b2])
    };

    let x = pixel / 4;
    let y = pixel % 4;
    let second = if flip { y >= 2 } else { x >= 2 };
    let (base, table) = if second {
        (base2, (flags >> 2) & 7)
    } else {
        (base1, (flags >> 5) & 7)
    };
    let indices = (word & 0xFFFF_FFFF) as u32;
    let lsb = (indices >> pixel) & 1;
    let msb = (indices >> (pixel + 16)) & 1;
    let modifier = i32::from(ETC1_MODIFIERS[table as usize][(msb * 2 + lsb) as usize]);
    base.map(|value| (value + modifier).clamp(0, 255) as u8)
}

fn wrap_coordinate(value: f32, mode: PicaTextureWrap) -> Option<f32> {
    match mode {
        PicaTextureWrap::ClampToEdge => Some(value.clamp(0.0, 1.0)),
        PicaTextureWrap::ClampToEdge2 => Some(if value < 0.0 {
            value.rem_euclid(1.0)
        } else {
            value.clamp(0.0, 1.0)
        }),
        PicaTextureWrap::ClampToBorder => Some(value),
        PicaTextureWrap::ClampToBorder2 => Some(if value < 0.0 {
            value.rem_euclid(1.0)
        } else {
            value
        }),
        PicaTextureWrap::Repeat | PicaTextureWrap::Repeat2 | PicaTextureWrap::Repeat3 => {
            Some(value.rem_euclid(1.0))
        }
        PicaTextureWrap::MirroredRepeat => {
            let mirrored = value.rem_euclid(2.0);
            Some(if mirrored > 1.0 {
                2.0 - mirrored
            } else {
                mirrored
            })
        }
    }
}

fn wrap_index(value: i64, extent: usize, mode: PicaTextureWrap) -> Option<usize> {
    let extent = i64::try_from(extent).ok()?;
    match mode {
        PicaTextureWrap::ClampToEdge => Some(value.clamp(0, extent - 1) as usize),
        PicaTextureWrap::ClampToEdge2 if value < 0 => Some(value.rem_euclid(extent) as usize),
        PicaTextureWrap::ClampToEdge2 => Some(value.min(extent - 1) as usize),
        PicaTextureWrap::ClampToBorder => {
            if value < 0 || value >= extent {
                None
            } else {
                Some(value as usize)
            }
        }
        PicaTextureWrap::ClampToBorder2 if value < 0 => Some(value.rem_euclid(extent) as usize),
        PicaTextureWrap::ClampToBorder2 => {
            if value >= extent {
                None
            } else {
                Some(value as usize)
            }
        }
        PicaTextureWrap::Repeat | PicaTextureWrap::Repeat2 | PicaTextureWrap::Repeat3 => {
            Some(value.rem_euclid(extent) as usize)
        }
        PicaTextureWrap::MirroredRepeat => {
            let period = extent.checked_mul(2)?;
            let position = value.rem_euclid(period);
            Some(if position >= extent {
                (period - position - 1) as usize
            } else {
                position as usize
            })
        }
    }
}

fn morton_index(x: usize, y: usize) -> usize {
    let mut index = 0usize;
    for bit in 0..3 {
        index |= ((x >> bit) & 1) << (bit * 2);
        index |= ((y >> bit) & 1) << (bit * 2 + 1);
    }
    index
}

/// Errors from texture configuration, memory reads or sampling.
#[derive(Clone, Debug, PartialEq)]
pub enum PicaTextureError {
    InvalidUnit {
        unit: usize,
    },
    Disabled {
        unit: usize,
    },
    UnsupportedType {
        unit: usize,
        texture_type: u8,
    },
    UnsupportedFormat {
        unit: usize,
        format: u8,
    },
    UnsupportedWrap {
        unit: usize,
        axis: PicaTextureAxis,
        mode: u8,
    },
    UnsupportedFilter {
        unit: usize,
        minifying: bool,
        value: u8,
    },
    InvalidDimensions {
        unit: usize,
        width: u16,
        height: u16,
    },
    InvalidCoordinates {
        s: f32,
        t: f32,
    },
    AddressOverflow,
    Memory(GpuPhysicalMemoryError),
}

impl std::fmt::Display for PicaTextureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUnit { unit } => write!(formatter, "PICA texture unit {unit} is invalid"),
            Self::Disabled { unit } => write!(formatter, "PICA texture unit {unit} is disabled"),
            Self::UnsupportedType { unit, texture_type } => write!(
                formatter,
                "PICA texture unit {unit} uses unsupported texture type {texture_type}"
            ),
            Self::UnsupportedFormat { unit, format } => write!(
                formatter,
                "PICA texture unit {unit} uses unsupported format {format:#x}"
            ),
            Self::UnsupportedWrap { unit, axis, mode } => write!(
                formatter,
                "PICA texture unit {unit} uses unsupported {axis:?} wrap mode {mode}"
            ),
            Self::UnsupportedFilter {
                unit,
                minifying,
                value,
            } => write!(
                formatter,
                "PICA texture unit {unit} uses unsupported {} filter {value}",
                if *minifying {
                    "minification"
                } else {
                    "magnification"
                }
            ),
            Self::InvalidDimensions {
                unit,
                width,
                height,
            } => write!(
                formatter,
                "PICA texture unit {unit} has invalid dimensions {width}x{height}"
            ),
            Self::InvalidCoordinates { s, t } => {
                write!(
                    formatter,
                    "PICA texture coordinates ({s}, {t}) are not finite"
                )
            }
            Self::AddressOverflow => {
                formatter.write_str("PICA texture address calculation overflowed")
            }
            Self::Memory(error) => write!(formatter, "PICA texture memory read failed: {error}"),
        }
    }
}

impl std::error::Error for PicaTextureError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::physical_memory::VRAM_BASE;

    fn sample_unit(format: PicaTextureFormat) -> PicaTextureUnit {
        PicaTextureUnit {
            unit: 0,
            enabled: true,
            address: VRAM_BASE,
            width: 8,
            height: 8,
            format,
            wrap_s: PicaTextureWrap::ClampToEdge,
            wrap_t: PicaTextureWrap::ClampToEdge,
            magnification_filter: PicaTextureFilter::Nearest,
            minification_filter: PicaTextureFilter::Nearest,
            mipmap_filter_linear: false,
            max_level: 0,
            min_level: 0,
            lod_bias_fixed: 0,
            border_color: [7, 11, 13, 17],
        }
    }

    #[test]
    fn disabled_texture_units_ignore_uninitialized_dimensions_and_format() {
        let pica = Pica200::new();
        let unit = PicaTextureUnit::from_pica(&pica, 1).unwrap();
        assert!(!unit.enabled);
        assert_eq!(
            unit.sample(&GpuPhysicalMemory::new(), 0.5, 0.5, false),
            Err(PicaTextureError::Disabled { unit: 1 })
        );
    }

    #[test]
    fn texture0_disabled_type_skips_uninitialized_surface_registers() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(UNIT_REGISTERS[0][2], 5 << 28).unwrap();

        let unit = PicaTextureUnit::from_pica(&pica, 0).unwrap();
        assert!(!unit.enabled);
        assert_eq!(unit.address, 0);
        assert_eq!((unit.width, unit.height), (0, 0));
        assert_eq!(
            unit.sample(&GpuPhysicalMemory::new(), 0.5, 0.5, false),
            Err(PicaTextureError::Disabled { unit: 0 })
        );
    }

    #[test]
    fn pica_texture_registers_decode_address_dimensions_and_filters() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(0x081, 0x8040_2010).unwrap();
        pica.write_register(0x082, (64 << 16) | 32).unwrap();
        pica.write_register(
            0x083,
            (1 << 1) | (1 << 2) | (2 << 8) | (3 << 12) | (1 << 24),
        )
        .unwrap();
        pica.write_register(0x085, 0x0123_4567).unwrap();
        pica.write_register(0x08E, 0).unwrap();

        let unit = PicaTextureUnit::from_pica(&pica, 0).unwrap();
        assert!(unit.enabled);
        assert_eq!(unit.address, 0x091A_2B38);
        assert_eq!((unit.width, unit.height), (64, 32));
        assert_eq!(unit.wrap_t, PicaTextureWrap::Repeat);
        assert_eq!(unit.wrap_s, PicaTextureWrap::MirroredRepeat);
        assert_eq!(unit.magnification_filter, PicaTextureFilter::Linear);
        assert_eq!(unit.minification_filter, PicaTextureFilter::Linear);
        assert!(unit.mipmap_filter_linear);
        assert_eq!(unit.border_color, [0x10, 0x20, 0x40, 0x80]);
    }

    #[test]
    fn cube_face_selection_follows_the_major_axis() {
        use PicaCubeFace::*;
        let cases = [
            ([1.0, 0.0, 0.0], PositiveX),
            ([-2.0, 0.5, 0.5], NegativeX),
            ([0.1, 3.0, 0.2], PositiveY),
            ([0.0, -1.0, 0.0], NegativeY),
            ([0.2, 0.1, 5.0], PositiveZ),
            ([0.0, 0.0, -1.0], NegativeZ),
        ];
        for (direction, expected) in cases {
            let (face, s, t) =
                cube_face_coordinates(direction[0], direction[1], direction[2]).unwrap();
            assert_eq!(face, expected);
            assert!((0.0..=1.0).contains(&s) && (0.0..=1.0).contains(&t));
        }
        // The face centre maps to (0.5, 0.5).
        let (_, s, t) = cube_face_coordinates(0.0, 0.0, 1.0).unwrap();
        assert_eq!((s, t), (0.5, 0.5));
        // PICA resolves equal major-axis magnitudes to the Z face.
        assert_eq!(cube_face_coordinates(1.0, 1.0, 1.0).unwrap().0, PositiveZ);
        assert!(cube_face_coordinates(0.0, 0.0, 0.0).is_none());
        assert!(cube_face_coordinates(f32::NAN, 0.0, 1.0).is_none());
    }

    #[test]
    fn fixed_cube_face_projection_matches_each_face_and_tracks_w() {
        let directions = [
            [1.0, 0.2, 0.3],
            [-1.0, 0.2, 0.3],
            [0.2, 1.0, 0.3],
            [0.2, -1.0, 0.3],
            [0.2, 0.3, 1.0],
            [0.2, 0.3, -1.0],
        ];

        for direction in directions {
            let (face, s, t) =
                cube_face_coordinates(direction[0], direction[1], direction[2]).unwrap();
            let fixed =
                cube_face_coordinates_on_face(face, direction[0], direction[1], direction[2])
                    .unwrap();
            assert!((fixed.0 - s).abs() < 1.0e-6);
            assert!((fixed.1 - t).abs() < 1.0e-6);
        }

        let (face, _, _) = cube_face_coordinates(0.2, 0.1, 1.0).unwrap();
        assert_eq!(face, PicaCubeFace::PositiveZ);
        let base = cube_face_coordinates_on_face(face, 0.2, 0.1, 1.0).unwrap();
        let neighbour = cube_face_coordinates_on_face(face, 0.2, 0.1, 0.5).unwrap();
        assert!((base.0 - 0.6).abs() < 1.0e-6);
        assert!((base.1 - 0.45).abs() < 1.0e-6);
        assert!((neighbour.0 - 0.7).abs() < 1.0e-6);
        assert!((neighbour.1 - 0.4).abs() < 1.0e-6);

        // Crossing the +X/+Z major-axis boundary changes the dynamically
        // selected face. Derivatives must stay in the current +X face chart,
        // where the projected coordinate remains continuous.
        let (before_face, before_s, _) = cube_face_coordinates(1.0, 0.0, 0.99).unwrap();
        let (after_face, after_s, _) = cube_face_coordinates(1.0, 0.0, 1.01).unwrap();
        assert_eq!(before_face, PicaCubeFace::PositiveX);
        assert_eq!(after_face, PicaCubeFace::PositiveZ);
        assert!((before_s - after_s).abs() > 0.9);

        let fixed_before =
            cube_face_coordinates_on_face(PicaCubeFace::PositiveX, 1.0, 0.0, 0.99).unwrap();
        let fixed_after =
            cube_face_coordinates_on_face(PicaCubeFace::PositiveX, 1.0, 0.0, 1.01).unwrap();
        assert!((fixed_before.0 - fixed_after.0).abs() < 0.02);
    }

    #[test]
    fn cube_sampling_reads_the_selected_face_image() {
        let mut memory = GpuPhysicalMemory::new();
        let face_bytes = 8 * 8 * 4;
        let mut faces = [0u32; 6];
        for (index, face) in faces.iter_mut().enumerate() {
            *face = VRAM_BASE + (index * face_bytes) as u32;
            let texel = [index as u8 + 1, 0, 0, 255];
            for pixel in 0..64 {
                memory.write(*face + (pixel * 4) as u32, &texel).unwrap();
            }
        }
        let unit = sample_unit(PicaTextureFormat::Rgba8);
        for (face, direction) in [
            (PicaCubeFace::PositiveX, [1.0, 0.0, 0.0]),
            (PicaCubeFace::NegativeY, [0.0, -1.0, 0.1]),
            (PicaCubeFace::NegativeZ, [0.1, 0.0, -1.0]),
        ] {
            let texel = unit.sample_cube(&memory, &faces, direction, 0.0).unwrap();
            // Stored as RGBA bytes [index+1, 0, 0, 255] -> alpha first in the
            // decoded order used by this module.
            let expected = (face.index() + 1) as f32 / 255.0;
            assert!(
                texel.iter().any(|c| (*c - expected).abs() < 1e-6),
                "face {face:?} produced {texel:?}"
            );
        }
        assert!(unit.sample_cube(&memory, &faces, [0.0; 3], 0.0).is_err());
    }

    #[test]
    fn cube_sampling_uses_independent_mip_chains_for_all_six_faces() {
        const LEVEL_BYTES: [u32; 4] = [1024, 256, 64, 16];
        const CHAIN_BYTES: u32 = 1360;
        const FACE_STRIDE: u32 = 1360;

        let mut memory = GpuPhysicalMemory::new();
        let mut faces = [0u32; 6];
        for (index, address) in faces.iter_mut().enumerate() {
            let face = index as u8;
            *address = VRAM_BASE + index as u32 * FACE_STRIDE;
            let values = [10, 20, 30, 40];
            let mut level_address = *address;
            for (level_index, byte_count) in LEVEL_BYTES.into_iter().enumerate() {
                memory
                    .write(
                        level_address,
                        &vec![values[level_index] + face; byte_count as usize],
                    )
                    .unwrap();
                level_address += byte_count;
            }
            assert_eq!(level_address, *address + CHAIN_BYTES);
        }

        let mut unit = sample_unit(PicaTextureFormat::Intensity8);
        unit.width = 32;
        unit.height = 32;
        unit.max_level = 5;
        unit.mipmap_filter_linear = true;

        let directions = [
            [1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -1.0],
        ];
        for (index, direction) in directions.into_iter().enumerate() {
            // 2.5 blends 8x8 and 4x4. LOD values beyond that clamp to 4x4.
            let sampled = unit.sample_cube(&memory, &faces, direction, 2.5).unwrap();
            let expected = level(35 + index as u8);
            assert!(
                sampled
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| (actual - expected).abs() < 1.0e-6),
                "cube face {index} sampled {sampled:?}, expected {expected:?}"
            );
            assert_eq!(
                unit.sample_cube(&memory, &faces, direction, 7.0).unwrap(),
                level(40 + index as u8)
            );
        }
    }

    #[test]
    fn cube_mip_chain_respects_the_eight_level_pica_surface_limit() {
        let mut unit = sample_unit(PicaTextureFormat::Intensity8);
        unit.width = 1024;
        unit.height = 1024;
        unit.max_level = 15;

        // Eight stored levels are 1024, 512, 256, 128, 64, 32, 16 and 8.
        assert_eq!(unit.highest_cube_level(), 7);

        unit.width = 512;
        unit.height = 512;
        // The last supported level can reach 4x4 for a smaller base image.
        assert_eq!(unit.highest_cube_level(), 7);
    }

    #[test]
    fn compressed_cube_sampling_clamps_to_the_smallest_complete_etc_block() {
        let color = etc1_block([0x88, 0x88, 0x88, 0, 0, 0, 0, 0]);
        let cases = [
            (PicaTextureFormat::Etc1, 32u32, 8usize),
            (PicaTextureFormat::Etc1A4, 64u32, 16usize),
        ];

        for (format, base_level_bytes, block_bytes) in cases {
            let mut memory = GpuPhysicalMemory::new();
            memory
                .write(VRAM_BASE, &vec![0; base_level_bytes as usize])
                .unwrap();
            let mut block = vec![0; block_bytes];
            if format == PicaTextureFormat::Etc1A4 {
                block[..8].fill(0xFF);
                block[8..].copy_from_slice(&color);
            } else {
                block.copy_from_slice(&color);
            }
            memory.write(VRAM_BASE + base_level_bytes, &block).unwrap();

            let mut unit = sample_unit(format);
            unit.width = 8;
            unit.height = 8;
            unit.max_level = 15;
            let sampled = unit
                .sample_cube(&memory, &[VRAM_BASE; 6], [1.0, 0.0, 0.0], 7.0)
                .unwrap();
            let rgba = sampled.map(|channel| (channel * 255.0).round() as u8);
            assert_eq!(rgba, [0x8A, 0x8A, 0x8A, 255], "{format:?}");
        }
    }

    #[test]
    fn unit0_cube_configuration_exposes_six_face_addresses() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(0x082, (8 << 16) | 8).unwrap();
        pica.write_register(0x083, 1 << 28).unwrap();
        let base_address_units = VRAM_BASE >> 3;
        pica.write_register(0x085, base_address_units).unwrap();
        for face in 1..6u32 {
            // Additional face registers carry only the lower 22 address bits.
            pica.write_register(0x085 + face as u16, face * 32).unwrap();
        }
        pica.write_register(0x08E, 0).unwrap();
        assert!(PicaTextureUnit::from_pica(&pica, 0).is_ok());
        let faces = unit0_cube_faces(&pica).unwrap();
        assert_eq!(faces[0], VRAM_BASE);
        assert_eq!(faces[5], VRAM_BASE + 5 * 8 * 8 * 4);
        // A plain 2D configuration is not a cube map.
        pica.write_register(0x083, 0).unwrap();
        assert!(unit0_cube_faces(&pica).is_none());
        // ShadowCube shares the six-face addressing layout and is decoded
        // for the fragment pipeline's depth-comparison path.
        pica.write_register(0x083, 4 << 28).unwrap();
        assert!(PicaTextureUnit::from_pica(&pica, 0).is_ok());
        assert_eq!(unit0_cube_faces(&pica), Some(faces));
        assert_eq!(
            unit0_shadow_texture(&pica),
            Some(PicaShadowTexture {
                orthographic: false,
                cube: true,
                bias: 0,
            })
        );
    }

    #[test]
    fn cube_face_registers_replace_only_the_low_22_shared_address_bits() {
        const CUBE_FACE_MASK: u32 = 0x003F_FFFF;
        let base_units = 0x0ABC_DEF0;
        let face_units = [
            0x0012_3456,
            0x0023_4567,
            0x0004_5678,
            0x0035_6789,
            0x0006_789A,
        ];

        let mut pica = Pica200::new();
        pica.write_register(0x085, base_units).unwrap();
        for (index, address) in face_units.into_iter().enumerate() {
            pica.write_register(REG_TEXUNIT0_CUBE_FACE_BASE + index as u16, address)
                .unwrap();
        }

        let decoded = cube_face_addresses(&pica);
        assert_eq!(decoded[0], base_units << 3);
        let shared_high_bits = base_units & !CUBE_FACE_MASK;
        for (index, address) in face_units.into_iter().enumerate() {
            assert_eq!(
                decoded[index + 1],
                (shared_high_bits | (address & CUBE_FACE_MASK)) << 3
            );
        }
    }

    #[test]
    fn texture_type_selector_table_is_explicit() {
        let expected = [
            PicaTextureType::Texture2D,
            PicaTextureType::TextureCube,
            PicaTextureType::Shadow2D,
            PicaTextureType::Projection2D,
            PicaTextureType::ShadowCube,
            PicaTextureType::Disabled,
            PicaTextureType::Reserved(6),
            PicaTextureType::Reserved(7),
        ];
        for (selector, expected_type) in expected.into_iter().enumerate() {
            let decoded = PicaTextureType::from_register(selector as u32);
            assert_eq!(decoded, expected_type);
            assert_eq!(decoded.raw_value(), selector as u8);
        }
    }

    #[test]
    fn texture_wrap_selector_table_decodes_all_eight_modes() {
        let expected = [
            PicaTextureWrap::ClampToEdge,
            PicaTextureWrap::ClampToBorder,
            PicaTextureWrap::Repeat,
            PicaTextureWrap::MirroredRepeat,
            PicaTextureWrap::ClampToEdge2,
            PicaTextureWrap::ClampToBorder2,
            PicaTextureWrap::Repeat2,
            PicaTextureWrap::Repeat3,
        ];
        for (selector, expected_mode) in expected.into_iter().enumerate() {
            assert_eq!(
                PicaTextureWrap::decode(0, PicaTextureAxis::S, selector as u32),
                Ok(expected_mode)
            );
        }
        assert!(matches!(
            PicaTextureWrap::decode(0, PicaTextureAxis::S, 8),
            Err(PicaTextureError::UnsupportedWrap { mode: 8, .. })
        ));
    }

    #[test]
    fn rejects_texture_dimensions_outside_pica_power_of_two_range() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(0x082, (12 << 16) | 8).unwrap();
        assert!(matches!(
            PicaTextureUnit::from_pica(&pica, 0),
            Err(PicaTextureError::InvalidDimensions {
                unit: 0,
                width: 12,
                height: 8
            })
        ));

        pica.write_register(0x082, (1024 << 16) | 8).unwrap();
        assert!(PicaTextureUnit::from_pica(&pica, 0).is_ok());
        pica.write_register(0x082, (1032 << 16) | 8).unwrap();
        assert!(matches!(
            PicaTextureUnit::from_pica(&pica, 0),
            Err(PicaTextureError::InvalidDimensions {
                unit: 0,
                width: 1032,
                height: 8
            })
        ));
    }

    #[test]
    // Rows are stored bottom to top, so t is inverted: 1 - t addresses the
    // stored row directly in these tests.
    fn samples_rgba8888_from_morton_ordered_8x8_tile() {
        let mut memory = GpuPhysicalMemory::new();
        let morton = morton_index(3, 5);
        memory
            .write(VRAM_BASE + (morton * 4) as u32, &[40, 30, 20, 10])
            .unwrap();
        let unit = sample_unit(PicaTextureFormat::Rgba8);
        assert_eq!(
            unit.sample(&memory, 3.5 / 8.0, 1.0 - (5.5 / 8.0), false)
                .unwrap(),
            [10.0 / 255.0, 20.0 / 255.0, 30.0 / 255.0, 40.0 / 255.0]
        );
    }

    #[test]
    fn decodes_rgb_and_packed_color_formats() {
        assert_eq!(
            PicaTextureFormat::Rgb8.decode_texel(&[1, 2, 3]),
            [3, 2, 1, 255]
        );
        assert_eq!(
            PicaTextureFormat::HiLo8.decode_texel(&[0x12, 0x34]),
            [0x34, 0x12, 0, 255]
        );
        assert_eq!(
            PicaTextureFormat::Rgba5551.decode_texel(&0xFFFFu16.to_le_bytes()),
            [255; 4]
        );
        assert_eq!(
            PicaTextureFormat::Rgb565.decode_texel(&0xFFFFu16.to_le_bytes()),
            [255, 255, 255, 255]
        );
        assert_eq!(
            PicaTextureFormat::Rgba4444.decode_texel(&0xFFFFu16.to_le_bytes()),
            [255; 4]
        );
    }

    #[test]
    fn packed_texture_reads_repeat_high_component_bits_exactly() {
        let packed = ((3u16 << 11) | (15 << 5) | 3).to_le_bytes();
        assert_eq!(
            PicaTextureFormat::Rgb565.decode_texel(&packed),
            [24, 60, 24, 255]
        );
    }

    #[test]
    fn decodes_intensity_alpha_and_alpha_only_formats() {
        assert_eq!(
            PicaTextureFormat::IntensityAlpha8.decode_texel(&[192, 64]),
            [64, 64, 64, 192]
        );
        assert_eq!(
            PicaTextureFormat::Intensity8.decode_texel(&[90]),
            [90, 90, 90, 255]
        );
        assert_eq!(PicaTextureFormat::Alpha8.decode_texel(&[70]), [0, 0, 0, 70]);
        assert_eq!(
            PicaTextureFormat::IntensityAlpha44.decode_texel(&[0xA3]),
            [170, 170, 170, 51]
        );
    }

    #[test]
    fn supports_repeat_mirrored_repeat_and_border_sampling() {
        let mut memory = GpuPhysicalMemory::new();
        let mut tiled = vec![0; TILE_PIXELS * 4];
        for y in 0..8 {
            for x in 0..8 {
                let offset = morton_index(x, y) * 4;
                tiled[offset..offset + 4].copy_from_slice(&[255, 0, y as u8 * 20, x as u8 * 20]);
            }
        }
        memory.write(VRAM_BASE, &tiled).unwrap();

        let mut unit = sample_unit(PicaTextureFormat::Rgba8);
        unit.wrap_s = PicaTextureWrap::Repeat;
        let repeated = unit
            .sample(&memory, 1.0 + 1.5 / 8.0, 0.5 / 8.0, false)
            .unwrap();
        assert_eq!(repeated[0], 20.0 / 255.0);

        unit.wrap_s = PicaTextureWrap::MirroredRepeat;
        let mirrored = unit
            .sample(&memory, 1.0 + 1.5 / 8.0, 0.5 / 8.0, false)
            .unwrap();
        assert_eq!(mirrored[0], 120.0 / 255.0);

        unit.wrap_s = PicaTextureWrap::ClampToBorder;
        assert_eq!(
            unit.sample(&memory, -0.1, 0.5, false).unwrap(),
            [7.0 / 255.0, 11.0 / 255.0, 13.0 / 255.0, 17.0 / 255.0]
        );
    }

    #[test]
    fn asymmetric_and_alias_wrap_modes_sample_expected_texels() {
        let mut memory = GpuPhysicalMemory::new();
        let mut tiled = vec![0; TILE_PIXELS * 4];
        for y in 0..8 {
            for x in 0..8 {
                let offset = morton_index(x, y) * 4;
                tiled[offset..offset + 4].copy_from_slice(&[255, 0, 0, x as u8 * 20]);
            }
        }
        memory.write(VRAM_BASE, &tiled).unwrap();

        let mut unit = sample_unit(PicaTextureFormat::Rgba8);
        let negative = -1.0 + 1.5 / 8.0;
        let positive_outside = 1.0 + 1.5 / 8.0;
        let t = 0.5 / 8.0;

        unit.wrap_s = PicaTextureWrap::ClampToEdge2;
        assert_eq!(
            unit.sample(&memory, negative, t, false).unwrap()[0],
            20.0 / 255.0
        );
        assert_eq!(
            unit.sample(&memory, positive_outside, t, false).unwrap()[0],
            140.0 / 255.0
        );

        unit.wrap_s = PicaTextureWrap::ClampToBorder2;
        assert_eq!(
            unit.sample(&memory, negative, t, false).unwrap()[0],
            20.0 / 255.0
        );
        let border = [7.0 / 255.0, 11.0 / 255.0, 13.0 / 255.0, 17.0 / 255.0];
        assert_eq!(
            unit.sample(&memory, positive_outside, t, false).unwrap(),
            border
        );
        assert_eq!(unit.sample(&memory, 1.0, t, false).unwrap(), border);

        for mode in [PicaTextureWrap::Repeat2, PicaTextureWrap::Repeat3] {
            unit.wrap_s = mode;
            assert_eq!(
                unit.sample(&memory, positive_outside, t, false).unwrap()[0],
                20.0 / 255.0
            );
        }

        unit.wrap_s = PicaTextureWrap::ClampToBorder;
        assert_eq!(unit.sample(&memory, 1.0, t, false).unwrap(), border);
    }

    #[test]
    fn linear_filter_interpolates_four_texels_and_edge_clamp_is_stable() {
        let mut memory = GpuPhysicalMemory::new();
        let mut tiled = vec![0; TILE_PIXELS * 4];
        for (x, color) in [(0u8, [255, 0, 0, 0]), (1u8, [255, 0, 0, 255])] {
            let offset = morton_index(x as usize, 0) * 4;
            tiled[offset..offset + 4].copy_from_slice(&color);
        }
        memory.write(VRAM_BASE, &tiled).unwrap();

        let mut unit = sample_unit(PicaTextureFormat::Rgba8);
        unit.magnification_filter = PicaTextureFilter::Linear;
        let filtered = unit
            .sample(&memory, 1.0 / 8.0, 1.0 - (0.5 / 8.0), false)
            .unwrap();
        assert!((filtered[0] - 128.0 / 255.0).abs() < 1.0e-6);
        assert_eq!(&filtered[1..], &[0.0, 0.0, 1.0]);
        assert_eq!(
            unit.sample(&memory, 0.0, 1.0 - (0.0), false).unwrap(),
            [0.0, 0.0, 0.0, 1.0]
        );
    }

    #[test]
    fn decodes_hilo8_from_guest_texture_registers() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(0x082, (8 << 16) | 8).unwrap();
        pica.write_register(0x083, 0).unwrap();
        pica.write_register(0x085, VRAM_BASE >> 3).unwrap();
        pica.write_register(0x08E, 0x6).unwrap();

        let unit = PicaTextureUnit::from_pica(&pica, 0).unwrap();
        assert_eq!(unit.format, PicaTextureFormat::HiLo8);
        assert_eq!(unit.address, VRAM_BASE);
    }

    #[test]
    fn samples_hilo8_hi_red_and_lo_green_from_morton_tile() {
        let mut memory = GpuPhysicalMemory::new();
        let morton = morton_index(3, 5);
        memory
            .write(VRAM_BASE + (morton * 2) as u32, &[0xE4, 0x12])
            .unwrap();
        let unit = sample_unit(PicaTextureFormat::HiLo8);

        assert_eq!(
            unit.sample(&memory, 3.5 / 8.0, 1.0 - (5.5 / 8.0), false)
                .unwrap(),
            [0x12 as f32 / 255.0, 0xE4 as f32 / 255.0, 0.0, 1.0]
        );
    }

    #[test]
    fn samples_hilo8_bilinearly_in_red_and_green_channels() {
        let mut memory = GpuPhysicalMemory::new();

        for y in 0..8 {
            for x in 0..8 {
                let morton = morton_index(x, y);
                let hi = (x * 30 + y * 40) as u8;
                let lo = (x * 20 + y * 60) as u8;
                memory
                    .write(VRAM_BASE + (morton * 2) as u32, &[lo, hi])
                    .unwrap();
            }
        }

        let mut unit = sample_unit(PicaTextureFormat::HiLo8);
        unit.magnification_filter = PicaTextureFilter::Linear;

        // At (4/8, 1/8), four neighboring texels contribute equally.
        let sampled = unit
            .sample(&memory, 4.0 / 8.0, 1.0 - (1.0 / 8.0), false)
            .unwrap();
        assert!((sampled[0] - 125.0 / 255.0).abs() < 1.0e-6);
        assert!((sampled[1] - 100.0 / 255.0).abs() < 1.0e-6);
        assert_eq!(&sampled[2..], &[0.0, 1.0]);
    }

    #[test]
    fn hilo8_supports_linear_mipmap_blending_for_both_channels() {
        let mut memory = GpuPhysicalMemory::new();
        // 16x16 level zero occupies four 8x8 Morton tiles (256 texels).
        memory.write(VRAM_BASE, &[40, 20].repeat(256)).unwrap();
        // The contiguous 8x8 mip level follows level zero.
        memory
            .write(VRAM_BASE + 512, &[200, 100].repeat(64))
            .unwrap();

        let mut unit = sample_unit(PicaTextureFormat::HiLo8);
        unit.width = 16;
        unit.height = 16;
        unit.max_level = 1;
        unit.mipmap_filter_linear = true;

        let sampled = unit.sample_lod(&memory, 0.5, 0.5, 0.5).unwrap();
        assert!((sampled[0] - 60.0 / 255.0).abs() < 1.0e-6);
        assert!((sampled[1] - 120.0 / 255.0).abs() < 1.0e-6);
        assert_eq!(&sampled[2..], &[0.0, 1.0]);
    }

    fn mip_unit(max_level: u8) -> PicaTextureUnit {
        let mut unit = sample_unit(PicaTextureFormat::Intensity8);
        unit.width = 32;
        unit.height = 32;
        unit.max_level = max_level;
        unit
    }

    /// Valid PICA levels: 32x32 = 10, 16x16 = 100 and 8x8 = 200.
    fn mip_memory() -> GpuPhysicalMemory {
        let mut memory = GpuPhysicalMemory::new();
        memory.write(VRAM_BASE, &[10; 1024]).unwrap();
        memory.write(VRAM_BASE + 1024, &[100; 256]).unwrap();
        memory.write(VRAM_BASE + 1280, &[200; 64]).unwrap();
        memory
    }

    fn level(value: u8) -> [f32; 4] {
        let v = f32::from(value) / 255.0;
        [v, v, v, 1.0]
    }

    #[test]
    fn sample_lod_selects_the_mip_level_and_clamps_to_the_guest_maximum() {
        let memory = mip_memory();
        let unit = mip_unit(2);
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 0.0).unwrap(), level(10));
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, -3.0).unwrap(), level(10));
        // 0.4 rounds to level 0; 0.6 and 1.0 select level 1.
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 0.4).unwrap(), level(10));
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 0.6).unwrap(), level(100));
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 1.0).unwrap(), level(100));
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 2.0).unwrap(), level(200));
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 9.0).unwrap(), level(200));
        // Without stored mip levels every LOD reads level 0.
        assert_eq!(
            mip_unit(0).sample_lod(&memory, 0.5, 0.5, 3.0).unwrap(),
            level(10)
        );
    }

    #[test]
    fn sample_lod_stops_when_either_dimension_reaches_an_8x8_tile() {
        let mut memory = GpuPhysicalMemory::new();
        // 16x16 level zero and its only valid 8x8 mip level.
        memory.write(VRAM_BASE, &[10; 256]).unwrap();
        memory.write(VRAM_BASE + 256, &[100; 64]).unwrap();
        // This sentinel occupies the address where an invalid 4x4 level
        // would have been read by the old dimension-limit calculation.
        memory.write(VRAM_BASE + 320, &[200; 64]).unwrap();

        let mut square = sample_unit(PicaTextureFormat::Intensity8);
        square.width = 16;
        square.height = 16;
        square.max_level = 7;
        assert_eq!(
            square.sample_lod(&memory, 0.5, 0.5, 7.0).unwrap(),
            level(100)
        );

        // A 32x8 texture has no mip chain: its smaller dimension is already
        // one complete PICA tile even though its larger dimension is 32.
        square.width = 32;
        square.height = 8;
        assert_eq!(
            square.sample_lod(&memory, 0.5, 0.5, 7.0).unwrap(),
            level(10)
        );
    }

    #[test]
    fn sample_lod_applies_bias_min_level_and_linear_mip_blending() {
        let memory = mip_memory();
        let mut unit = mip_unit(2);
        unit.lod_bias_fixed = -256;
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 2.0).unwrap(), level(100));

        let mut unit = mip_unit(2);
        unit.min_level = 1;
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 0.6).unwrap(), level(100));

        let mut unit = mip_unit(2);
        unit.mipmap_filter_linear = true;
        let blended = unit.sample_lod(&memory, 0.5, 0.5, 1.5).unwrap();
        assert!((blended[0] - 150.0 / 255.0).abs() < 1.0e-6);
        assert_eq!(unit.sample_lod(&memory, 0.5, 0.5, 1.0).unwrap(), level(100));
    }

    #[test]
    fn lod_range_clamp_precedes_mag_min_filter_selection() {
        let memory = mip_memory();
        let mut unit = mip_unit(2);
        unit.min_level = 1;

        // A negative derivative LOD is raised to min_level before choosing
        // the minification path, so mip level 1 is selected.
        assert_eq!(
            unit.sample_lod(&memory, 0.5, 0.5, -0.5).unwrap(),
            level(100)
        );

        // With max_level zero, a positive LOD clamps to zero and uses the
        // magnification filter rather than the minification filter.
        let mut memory = GpuPhysicalMemory::new();
        let mut tile = [0u8; TILE_PIXELS];
        tile[morton_index(1, 3)] = 200;
        memory.write(VRAM_BASE, &tile).unwrap();

        let mut unit = sample_unit(PicaTextureFormat::Intensity8);
        unit.minification_filter = PicaTextureFilter::Linear;
        unit.magnification_filter = PicaTextureFilter::Nearest;
        unit.max_level = 0;
        assert_eq!(
            unit.sample_lod(&memory, 1.0 / 8.0, 1.0 - (3.5 / 8.0), 2.0)
                .unwrap(),
            level(200)
        );
    }

    #[test]
    fn sample_lod_rejects_non_finite_lod_and_disabled_units() {
        let memory = mip_memory();
        let mut unit = mip_unit(2);
        assert!(unit.sample_lod(&memory, 0.5, 0.5, f32::NAN).is_err());
        unit.enabled = false;
        assert!(matches!(
            unit.sample_lod(&memory, 0.5, 0.5, 0.0),
            Err(PicaTextureError::Disabled { .. })
        ));
    }

    #[test]
    fn lod_registers_decode_levels_and_signed_bias() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(0x082, (16 << 16) | 16).unwrap();
        pica.write_register(0x083, 0).unwrap();
        pica.write_register(0x08E, 7).unwrap();
        pica.write_register(0x084, (3 << 16) | (1 << 24) | 0x1F00)
            .unwrap();
        let unit = PicaTextureUnit::from_pica(&pica, 0).unwrap();
        assert_eq!((unit.max_level, unit.min_level), (3, 1));
        assert_eq!(unit.lod_bias_fixed, -256);
        pica.write_register(0x084, 0x0100).unwrap();
        assert_eq!(
            PicaTextureUnit::from_pica(&pica, 0).unwrap().lod_bias_fixed,
            256
        );
    }

    #[test]
    fn four_bit_intensity_and_alpha_formats_read_nibbles_in_morton_order() {
        let mut memory = GpuPhysicalMemory::new();
        let even = morton_index(2, 5);
        let odd = morton_index(3, 5);
        assert_eq!((even % 2, odd % 2), (0, 1));
        let mut tile = [0u8; 32];
        tile[even / 2] |= 0x3;
        tile[odd / 2] |= 0xC << 4;
        memory.write(VRAM_BASE, &tile).unwrap();
        for format in [PicaTextureFormat::Intensity4, PicaTextureFormat::Alpha4] {
            let unit = sample_unit(format);
            let low = unit
                .sample(&memory, 2.5 / 8.0, 1.0 - (5.5 / 8.0), false)
                .unwrap();
            let high = unit
                .sample(&memory, 3.5 / 8.0, 1.0 - (5.5 / 8.0), false)
                .unwrap();
            if format == PicaTextureFormat::Intensity4 {
                assert_eq!(low, [51.0 / 255.0, 51.0 / 255.0, 51.0 / 255.0, 1.0]);
                assert_eq!(high[0], 204.0 / 255.0);
            } else {
                assert_eq!(low, [0.0, 0.0, 0.0, 51.0 / 255.0]);
                assert_eq!(high, [0.0, 0.0, 0.0, 204.0 / 255.0]);
            }
        }
    }

    /// Builds an ETC1 block from its public byte layout (byte 0 first) and
    /// returns it in the little-endian order the sampler expects.
    fn etc1_block(bytes: [u8; 8]) -> [u8; 8] {
        u64::from_be_bytes(bytes).to_le_bytes()
    }

    #[test]
    fn etc1_individual_mode_applies_per_subblock_tables_and_pixel_indices() {
        // R1=0x8 R2=0xF, G1=0x4 G2=0x0, B1=B2=0; tables 0 and 1; no flip.
        let mut bytes = [0x8F, 0x40, 0x00, 0b0000_0100, 0, 0, 0, 0];
        // Pixel (x=0, y=1) is index 1: both index bits set -> -8 on table 0.
        let word_indices: u32 = (1 << 1) | (1 << 17);
        bytes[4..8].copy_from_slice(&word_indices.to_be_bytes());
        let mut memory = GpuPhysicalMemory::new();
        memory.write(VRAM_BASE, &etc1_block(bytes)).unwrap();
        let unit = sample_unit(PicaTextureFormat::Etc1);
        let rgba = |x: f32, y: f32| {
            unit.sample(&memory, x / 8.0, 1.0 - (y / 8.0), false)
                .unwrap()
                .map(|channel| (channel * 255.0).round() as i32)
        };
        // Left sub-block, index 0: +2 on base (0x88, 0x44, 0).
        assert_eq!(rgba(0.5, 0.5), [138, 70, 2, 255]);
        // Left sub-block, index 3: -8 (clamped at zero for blue).
        assert_eq!(rgba(0.5, 1.5), [128, 60, 0, 255]);
        // Right sub-block uses table 1 (+5): (0xFF, 0, 0) clamps to (255, 5, 5).
        assert_eq!(rgba(2.5, 0.5), [255, 5, 5, 255]);
    }

    #[test]
    fn etc1_differential_mode_and_flip_split_the_block() {
        // R1=16, dR=+1; G and B base 16 with zero delta; differential, flip.
        let bytes = [0x81, 0x80, 0x80, 0b0000_0011, 0, 0, 0, 0];
        let mut memory = GpuPhysicalMemory::new();
        memory.write(VRAM_BASE, &etc1_block(bytes)).unwrap();
        let unit = sample_unit(PicaTextureFormat::Etc1);
        let rgb = |x: f32, y: f32| {
            let c = unit
                .sample(&memory, x / 8.0, 1.0 - (y / 8.0), false)
                .unwrap();
            [c[0], c[1], c[2]].map(|channel| (channel * 255.0).round() as i32)
        };
        // Base 1: 5-bit 16 -> 132; base 2: 5-bit 17 -> 140; modifier +2.
        assert_eq!(rgb(0.5, 0.5), [134, 134, 134]);
        assert_eq!(rgb(0.5, 2.5), [142, 134, 134]);
    }

    #[test]
    fn etc1_blocks_are_placed_in_z_order_inside_the_tile_and_a4_adds_alpha() {
        let color = etc1_block([0x88, 0x88, 0x88, 0, 0, 0, 0, 0]);
        let mut memory = GpuPhysicalMemory::new();
        // ETC1A4: 8-byte alpha block, then the color block; block 1 is x 4..8.
        let mut tile = vec![0u8; 64];
        tile[16..24].copy_from_slice(&0xAu64.to_le_bytes());
        tile[24..32].copy_from_slice(&color);
        memory.write(VRAM_BASE, &tile).unwrap();
        let unit = sample_unit(PicaTextureFormat::Etc1A4);
        let texel = unit
            .sample(&memory, 4.5 / 8.0, 1.0 - (0.5 / 8.0), false)
            .unwrap();
        assert_eq!(texel[3], 170.0 / 255.0);
        assert_eq!((texel[0] * 255.0).round() as i32, 0x88 + 2);
        // Block 0 is empty memory: alpha 0.
        assert_eq!(
            unit.sample(&memory, 0.5 / 8.0, 1.0 - (0.5 / 8.0), false)
                .unwrap()[3],
            0.0
        );
    }
    #[test]
    fn partial_cube_mip_tile_reads_only_its_valid_morton_texels() {
        let mut memory = GpuPhysicalMemory::new();
        let mut tile = [0u8; 16];
        for y in 0..4 {
            for x in 0..4 {
                tile[morton_index(x, y)] = (y * 4 + x + 1) as u8;
            }
        }
        memory.write(VRAM_BASE, &tile).unwrap();

        let mut cache = PicaTextureCache::default();
        let sampled = cache
            .texel(
                &memory,
                VRAM_BASE,
                PicaTextureFormat::Intensity8,
                3,
                3,
                4,
                4,
            )
            .unwrap();
        assert_eq!(sampled, [16, 16, 16, 255]);
        assert_eq!(cache.stats().physical_bytes_read, 16);
    }

    #[test]
    fn partial_cube_etc_mip_reads_only_complete_4x4_blocks() {
        for (format, payload_bytes) in [
            (PicaTextureFormat::Etc1, 8usize),
            (PicaTextureFormat::Etc1A4, 16usize),
        ] {
            let mut memory = GpuPhysicalMemory::new();
            let mut payload = vec![0u8; payload_bytes];
            if format == PicaTextureFormat::Etc1A4 {
                payload[..8].fill(0xFF);
                payload[8..].copy_from_slice(&etc1_block([0x88, 0x88, 0x88, 0, 0, 0, 0, 0]));
            } else {
                payload.copy_from_slice(&etc1_block([0x88, 0x88, 0x88, 0, 0, 0, 0, 0]));
            }
            memory.write(VRAM_BASE, &payload).unwrap();

            let mut cache = PicaTextureCache::default();
            let sampled = cache.texel(&memory, VRAM_BASE, format, 3, 3, 4, 4).unwrap();
            assert_eq!(cache.stats().physical_bytes_read, payload_bytes as u64);
            assert_eq!(sampled[3], 255);
        }
    }

    #[test]
    fn decoded_texture_tiles_are_reused_and_invalidated_by_shared_memory_writes() {
        let mut memory = GpuPhysicalMemory::new();
        let mut tile = vec![0u8; TILE_PIXELS * 4];
        for y in 0..8 {
            for x in 0..8 {
                let offset = morton_index(x, y) * 4;
                // PICA RGBA8 is stored in ABGR byte order.
                tile[offset..offset + 4].copy_from_slice(&[20, 0, 0, 255]);
            }
        }
        memory.write(VRAM_BASE, &tile).unwrap();

        let unit = sample_unit(PicaTextureFormat::Rgba8);
        let mut cache = PicaTextureCache::default();
        let first = unit
            .sample_with_cache(&memory, 0.1, 0.1, false, &mut cache)
            .unwrap();
        let second = unit
            .sample_with_cache(&memory, 0.2, 0.2, false, &mut cache)
            .unwrap();
        assert_eq!(first, second);
        let warm_stats = cache.stats();
        assert_eq!(warm_stats.hits, 1);
        assert_eq!(warm_stats.misses, 1);
        assert_eq!(warm_stats.decoded_tiles, 1);
        assert_eq!(warm_stats.physical_bytes_read, 256);
        assert_eq!(warm_stats.resident_tiles, 1);

        // A device write to an unrelated page must preserve this decoded tile.
        memory.write(VRAM_BASE + 0x1000, &[0xAA]).unwrap();
        let unaffected = unit
            .sample_with_cache(&memory, 0.1, 0.1, false, &mut cache)
            .unwrap();
        assert_eq!(unaffected, first);
        let unaffected_stats = cache.stats();
        assert_eq!(unaffected_stats.hits, 2);
        assert_eq!(unaffected_stats.invalidations, 0);

        let texel = morton_index(0, 7);
        memory
            .write(VRAM_BASE + (texel * 4) as u32, &[200, 0, 0, 255])
            .unwrap();
        let updated = unit
            .sample_with_cache(&memory, 0.1, 0.1, false, &mut cache)
            .unwrap();
        assert_ne!(updated, first);
        assert_eq!(updated[3], 200.0 / 255.0);
        let invalidated_stats = cache.stats();
        assert_eq!(invalidated_stats.hits, 2);
        assert_eq!(invalidated_stats.misses, 2);
        assert_eq!(invalidated_stats.decoded_tiles, 2);
        assert_eq!(invalidated_stats.invalidations, 1);
        assert_eq!(invalidated_stats.physical_bytes_read, 512);
        assert_eq!(invalidated_stats.resident_tiles, 1);
    }
}
