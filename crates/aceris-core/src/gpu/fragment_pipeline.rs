//! Connects PICA200 texture sampling, the six-stage TEV combiner and fragment
//! output state.
//!
//! The PICA fragment rasterizer supplies perspective-correct interpolated
//! colors/coordinates and derivative-based LOD. This pipeline evaluates texture
//! fetch and TEV, captures linear or LUT fog state per draw, and exposes
//! alpha/depth-independent output operations for the rasterizer to apply in
//! the intended fragment-stage order.

use super::lighting::{PicaLightingError, PicaLightingInput, PicaLightingState};
use super::texture::{
    PicaCubeFace, PicaShadowTexture, PicaTextureCache, PicaTextureType, cube_face_coordinates,
    cube_face_coordinates_on_face,
};
use super::{
    FOG_LUT_ENTRY_COUNT, GpuPhysicalMemory, Pica200, PicaFragmentInputs, PicaFragmentOutputError,
    PicaFragmentOutputState, PicaOutputMapError, PicaProceduralTextureError,
    PicaProceduralTextureSampler, PicaResolvedVertex, PicaShadedDraw, PicaTevError,
    PicaTextureEnvironment, PicaTextureError, PicaTextureUnit, PicaTextureUsage,
    PicaVertexOutputMap, REG_TEXUNIT_CONFIG,
};

/// GPUREG_TEXENV_UPDATE_BUFFER: fog mode and depth-flip control.
pub const REG_TEXENV_UPDATE_BUFFER: u16 = 0x0E0;
/// GPUREG_FOG_COLOR: packed RGB fog color.
pub const REG_FOG_COLOR: u16 = 0x0E1;
/// GPUREG_FOG_LINEAR_SLOPE: signed 1.4.11 linear-fog slope.
pub const REG_FOG_LINEAR_SLOPE: u16 = 0x0E2;
/// GPUREG_FOG_LINEAR_OFFSET: signed 1.4.11 linear-fog offset.
pub const REG_FOG_LINEAR_OFFSET: u16 = 0x0E3;

const FOG_MODE_MASK: u32 = 0x7;
const FOG_MODE_DISABLED: u32 = 0;
const FOG_MODE_LINEAR: u32 = 1;
const FOG_MODE_LUT: u32 = 5;
const FOG_Z_FLIP: u32 = 1 << 16;
const TEXTURE0_PARAM_REGISTER: u16 = 0x083;
const REG_COLOR_OPERATION_SHADOW: u16 = 0x100;
const REG_FRAGOP_SHADOW: u16 = 0x130;
const TEXTURE0_W_EPSILON: f32 = 1.0e-8;

/// Fog/gas selector stored in GPUREG_TEXENV_UPDATE_BUFFER bits 0..2.
///
/// This enum names the complete documented three-bit selector table. Gas is
/// recognized here but is not evaluated by the fragment pipeline yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PicaFogMode {
    Disabled,
    Linear,
    FogLut,
    Gas,
    Reserved(u8),
}

impl PicaFogMode {
    /// Decodes the fog-mode field, ignoring unrelated update-buffer bits.
    pub const fn from_register(value: u32) -> Self {
        match value & FOG_MODE_MASK {
            FOG_MODE_DISABLED => Self::Disabled,
            FOG_MODE_LINEAR => Self::Linear,
            FOG_MODE_LUT => Self::FogLut,
            7 => Self::Gas,
            other => Self::Reserved(other as u8),
        }
    }

    /// Returns the raw three-bit selector represented by this value.
    pub const fn raw_value(self) -> u8 {
        match self {
            Self::Disabled => 0,
            Self::Linear => 1,
            Self::FogLut => 5,
            Self::Gas => 7,
            Self::Reserved(value) => value,
        }
    }
}

/// Captured linear-fog state.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PicaLinearFog {
    slope: f32,
    offset: f32,
    color: [f32; 3],
    z_flip: bool,
}

/// Captured fog lookup table and its fragment depth transform.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PicaFogLut {
    entries: [u32; FOG_LUT_ENTRY_COUNT],
    color: [f32; 3],
    z_flip: bool,
}

fn decode_fog_state(
    pica: &Pica200,
) -> Result<(Option<PicaLinearFog>, Option<PicaFogLut>, bool), PicaFragmentPipelineError> {
    let update = pica.register(REG_TEXENV_UPDATE_BUFFER).unwrap_or(0);
    let packed_color = pica.register(REG_FOG_COLOR).unwrap_or(0);
    let color = [
        (packed_color & 0xFF) as f32 / 255.0,
        ((packed_color >> 8) & 0xFF) as f32 / 255.0,
        ((packed_color >> 16) & 0xFF) as f32 / 255.0,
    ];
    let z_flip = update & FOG_Z_FLIP != 0;

    match PicaFogMode::from_register(update) {
        PicaFogMode::Disabled => Ok((None, None, false)),
        PicaFogMode::Linear => {
            let decode_fixed = |value: u32| (value as u16 as i16) as f32 / 2048.0;
            Ok((
                Some(PicaLinearFog {
                    slope: decode_fixed(pica.register(REG_FOG_LINEAR_SLOPE).unwrap_or(0)),
                    offset: decode_fixed(pica.register(REG_FOG_LINEAR_OFFSET).unwrap_or(0)),
                    color,
                    z_flip,
                }),
                None,
                false,
            ))
        }
        PicaFogMode::FogLut => Ok((
            None,
            Some(PicaFogLut {
                entries: std::array::from_fn(|index| pica.fog_lut_entry(index).unwrap_or(0)),
                color,
                z_flip,
            }),
            false,
        )),
        // Azahar does not implement the PICA GAS algorithm either. Its GLSL/SPIR-V
        // generators emit a transparent fragment and return, rather than failing
        // shader creation and dropping the whole draw. The rasterizer applies the
        // same explicit fallback; this is compatibility behavior, not GAS emulation.
        PicaFogMode::Gas => Ok((None, None, true)),
        mode => Err(PicaFragmentPipelineError::UnsupportedFogMode {
            mode: mode.raw_value(),
        }),
    }
}

impl PicaLinearFog {
    /// Applies the documented linear RGB blend. Alpha is passed through.
    ///
    /// PICA's fog factor has approximately eight bits of precision. This
    /// software path currently evaluates the formula in f32 and does not claim
    /// bit-exact hardware quantization.
    fn apply(self, mut color: [f32; 4], depth: f32) -> [f32; 4] {
        let depth = if self.z_flip { 1.0 - depth } else { depth };
        let factor = self.slope.mul_add(depth, self.offset).clamp(0.0, 1.0);
        for (channel, fog_channel) in color[..3].iter_mut().zip(self.color) {
            *channel = fog_factor_blend(*channel, fog_channel, factor);
        }
        color
    }
}

impl PicaFogLut {
    fn apply(self, mut color: [f32; 4], depth: f32) -> [f32; 4] {
        let depth = if self.z_flip { 1.0 - depth } else { depth };
        let fog_index = depth * FOG_LUT_ENTRY_COUNT as f32;
        let base = fog_index
            .floor()
            .clamp(0.0, (FOG_LUT_ENTRY_COUNT - 1) as f32);
        let fraction = fog_index - base;
        let entry = self.entries[base as usize] & 0x00FF_FFFF;
        let value = ((entry >> 13) & 0x7FF) as f32;
        let raw_difference = (entry & 0x1FFF) as i32;
        let difference = (raw_difference << 19) >> 19;
        // The table value is fixed0.0.11, so its unit denominator is 2^11.
        let factor = ((value + difference as f32 * fraction) / 2048.0).clamp(0.0, 1.0);

        for (channel, fog_channel) in color[..3].iter_mut().zip(self.color) {
            *channel = fog_factor_blend(*channel, fog_channel, factor);
        }
        color
    }
}

fn fog_factor_blend(source: f32, fog: f32, factor: f32) -> f32 {
    factor.mul_add(source, (1.0 - factor) * fog)
}

fn project_texture0_coordinate(coordinate: [f32; 2], w: f32) -> Option<[f32; 2]> {
    if !w.is_finite() || w.abs() <= TEXTURE0_W_EPSILON {
        return None;
    }
    let projected = [coordinate[0] / w, coordinate[1] / w];
    projected
        .iter()
        .all(|value| value.is_finite())
        .then_some(projected)
}

// LOD extension: derive screen-space gradients from Azahar's PICA cube-face
// projection, keeping the face selected at the current sample for its neighbours.
fn texture_lod_coordinates(
    sample: &PicaFragmentVaryings,
    coordinate_index: usize,
    texture_unit: usize,
    texture0_projection: bool,
    cube_map: bool,
    cube_face: Option<PicaCubeFace>,
) -> Option<[f32; 2]> {
    let coordinate = sample.texture_coordinates[coordinate_index];
    if texture_unit == 0 && cube_map {
        let face = cube_face?;
        return cube_face_coordinates_on_face(
            face,
            coordinate[0],
            coordinate[1],
            sample.texcoord0_w,
        )
        .map(|(s, t)| [s, t]);
    }
    if texture_unit == 0 && texture0_projection {
        return project_texture0_coordinate(coordinate, sample.texcoord0_w);
    }
    Some(coordinate)
}

fn texture_lod_cube_face(
    sample: &PicaFragmentVaryings,
    coordinate_index: usize,
) -> Option<PicaCubeFace> {
    let direction = sample.texture_coordinates[coordinate_index];
    cube_face_coordinates(direction[0], direction[1], sample.texcoord0_w).map(|(face, _, _)| face)
}

/// Perspective-correct attributes at one fragment sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicaFragmentVaryings {
    pub primary_color: [f32; 4],
    pub fragment_primary_color: [f32; 4],
    pub fragment_secondary_color: [f32; 4],
    /// oTexCoord0, oTexCoord1 and oTexCoord2 in shader-output-map order.
    pub texture_coordinates: [[f32; 2]; 3],
    /// Dedicated PICA TexCoord0 W semantic, perspective-correctly interpolated.
    pub texcoord0_w: f32,
    /// Normal quaternion (x, y, z, w) for fragment lighting.
    pub quaternion: [f32; 4],
    /// View vector for fragment lighting.
    pub view: [f32; 3],
    /// Caller-provided LOD classification for texture units 0, 1 and 2.
    pub minifying: [bool; 3],
    /// Screen-derivative LOD per texture unit; `Some` takes precedence over
    /// `minifying` and selects mip levels through `PicaTextureUnit::sample_lod`.
    pub texture_lod: [Option<f32>; 3],
    /// Screen-derivative LOD for procedural texture unit 3.
    pub procedural_texture_lod: Option<f32>,
}

impl Default for PicaFragmentVaryings {
    fn default() -> Self {
        Self {
            primary_color: [1.0; 4],
            fragment_primary_color: [1.0; 4],
            fragment_secondary_color: [0.0; 4],
            texture_coordinates: [[0.0; 2]; 3],
            texcoord0_w: 1.0,
            quaternion: [0.0, 0.0, 0.0, 1.0],
            view: [0.0, 0.0, 1.0],
            minifying: [false; 3],
            texture_lod: [None; 3],
            procedural_texture_lod: None,
        }
    }
}

/// Vertex-shader varyings before perspective-correct interpolation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicaFragmentVertex {
    pub clip_position: [f32; 4],
    pub primary_color: [f32; 4],
    pub fragment_primary_color: [f32; 4],
    pub fragment_secondary_color: [f32; 4],
    pub texture_coordinates: [[f32; 2]; 3],
    /// Dedicated PICA TexCoord0 W semantic.
    pub texcoord0_w: f32,
    /// Normal quaternion (x, y, z, w); identity when the shader omits it.
    pub quaternion: [f32; 4],
    /// View vector; +Z when the shader omits it.
    pub view: [f32; 3],
}

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/9103e90217ea1ca7252dd03e2cc73d366fe0c91f/src/video_core/pica/output_vertex.cpp
// Upstream commit: 9103e90217ea1ca7252dd03e2cc73d366fe0c91f
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-18
// Aceris changes: apply the guest color rule at the vertex-to-varying boundary.
fn normalize_pica_vertex_color(color: [f32; 4]) -> [f32; 4] {
    color.map(|channel| {
        let absolute = channel.abs();
        if absolute < 1.0 { absolute } else { 1.0 }
    })
}

impl PicaFragmentVertex {
    /// Converts output-map data into fragment varyings with explicit defaults.
    pub fn from_resolved(
        vertex: &PicaResolvedVertex,
        default_primary_color: [f32; 4],
        default_texture_coordinates: [[f32; 2]; 3],
    ) -> Self {
        Self {
            clip_position: vertex.position,
            primary_color: vertex
                .color
                .map(normalize_pica_vertex_color)
                .unwrap_or(default_primary_color),
            fragment_primary_color: [1.0; 4],
            fragment_secondary_color: [0.0; 4],
            texture_coordinates: std::array::from_fn(|index| {
                vertex.texcoords[index].unwrap_or(default_texture_coordinates[index])
            }),
            texcoord0_w: vertex.texcoord0_w,
            quaternion: vertex.quaternion.unwrap_or([0.0, 0.0, 0.0, 1.0]),
            view: vertex.view.unwrap_or([0.0, 0.0, 1.0]),
        }
    }
}

/// One vertex-shaded draw after semantic output-map resolution.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaFragmentDraw {
    vertices: Vec<PicaFragmentVertex>,
    source_indices: Vec<u32>,
    triangles: Vec<[usize; 3]>,
    executed_instructions: u64,
}

impl PicaFragmentDraw {
    /// Adapts a completed guest vertex-shader draw without changing its producer.
    pub fn from_shaded_draw(
        shaded: &PicaShadedDraw,
        output_map: &PicaVertexOutputMap,
        default_primary_color: [f32; 4],
        default_texture_coordinates: [[f32; 2]; 3],
    ) -> Result<Self, PicaFragmentDrawError> {
        let mut vertices = Vec::with_capacity(shaded.vertices.len());
        let mut source_indices = Vec::with_capacity(shaded.vertices.len());

        for shaded_vertex in &shaded.vertices {
            let resolved = output_map
                .resolve(&shaded_vertex.outputs)
                .map_err(PicaFragmentDrawError::OutputMap)?;
            vertices.push(PicaFragmentVertex::from_resolved(
                &resolved,
                default_primary_color,
                default_texture_coordinates,
            ));
            source_indices.push(shaded_vertex.source_index);
        }

        for (triangle_index, triangle) in shaded.triangles.iter().enumerate() {
            for &vertex_index in triangle {
                if vertex_index >= vertices.len() {
                    return Err(PicaFragmentDrawError::InvalidTriangleVertex {
                        triangle: triangle_index,
                        vertex: vertex_index,
                        vertex_count: vertices.len(),
                    });
                }
            }
        }

        Ok(Self {
            vertices,
            source_indices,
            triangles: shaded.triangles.clone(),
            executed_instructions: shaded.executed_instructions,
        })
    }

    pub fn vertices(&self) -> &[PicaFragmentVertex] {
        &self.vertices
    }

    pub fn source_indices(&self) -> &[u32] {
        &self.source_indices
    }

    pub fn triangles(&self) -> &[[usize; 3]] {
        &self.triangles
    }

    pub fn executed_instructions(&self) -> u64 {
        self.executed_instructions
    }
}

/// Failure while adapting a shaded draw to fragment-stage vertices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PicaFragmentDrawError {
    OutputMap(PicaOutputMapError),
    InvalidTriangleVertex {
        triangle: usize,
        vertex: usize,
        vertex_count: usize,
    },
}

impl std::fmt::Display for PicaFragmentDrawError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutputMap(error) => write!(formatter, "PICA output map failed: {error}"),
            Self::InvalidTriangleVertex {
                triangle,
                vertex,
                vertex_count,
            } => write!(
                formatter,
                "PICA triangle {triangle} references vertex {vertex}, but draw has {vertex_count} vertices"
            ),
        }
    }
}

impl std::error::Error for PicaFragmentDrawError {}

/// Failure while interpolating vertex outputs for one covered fragment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicaFragmentInterpolationError {
    InvalidBarycentricCoordinates,
    InvalidClipW { vertex: usize },
    InvalidPerspectiveDenominator,
}

impl std::fmt::Display for PicaFragmentInterpolationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBarycentricCoordinates => {
                formatter.write_str("PICA fragment barycentric coordinates are invalid")
            }
            Self::InvalidClipW { vertex } => {
                write!(
                    formatter,
                    "PICA fragment vertex {vertex} has invalid clip-space W"
                )
            }
            Self::InvalidPerspectiveDenominator => {
                formatter.write_str("PICA fragment perspective denominator is invalid")
            }
        }
    }
}

impl std::error::Error for PicaFragmentInterpolationError {}

/// Decoded fixed-function fragment state for one PICA draw.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaFragmentPipeline {
    texture_environment: PicaTextureEnvironment,
    texture_units: [PicaTextureUnit; 3],
    texture_usage: PicaTextureUsage,
    procedural_texture: Option<PicaProceduralTextureSampler>,
    output_state: PicaFragmentOutputState,
    linear_fog: Option<PicaLinearFog>,
    fog_lut: Option<PicaFogLut>,
    /// PICA GAS mode currently uses Azahar's transparent-fragment fallback.
    gas_mode: bool,
    fog_mode: PicaFogMode,
    texture0_type: PicaTextureType,
    /// Unit 2 can read either oTexCoord2 or oTexCoord1.
    texture2_coordinate_index: usize,
    /// Unit 0 interprets its coordinates as projected 2D when type 3 is selected.
    texture0_projection: bool,
    /// Face addresses when unit 0 is a cube map or ShadowCube; its coordinates
    /// are then the direction (s, t, texcoord0 w).
    cube_faces: Option<[u32; 6]>,
    /// Fragment lighting captured from the light environment, when enabled.
    lighting: Option<PicaLightingState>,
    /// Unit 0 shadow-map comparison, for both Shadow2D and ShadowCube.
    shadow_texture: Option<super::texture::PicaShadowTexture>,
    /// Shadow-map write parameters (GPUREG_FRAGOP_SHADOW) when the fragment
    /// operation is Shadow: raw float1.5.10 constant and linear terms.
    shadow_write: Option<(u16, u16)>,
}

impl PicaFragmentPipeline {
    /// Captures TEV, lighting and only the texture units consumed by this draw.
    pub fn from_pica(pica: &Pica200) -> Result<Self, PicaFragmentPipelineError> {
        let config = pica.register(REG_TEXUNIT_CONFIG).unwrap_or(0);
        let update_buffer = pica.register(REG_TEXENV_UPDATE_BUFFER).unwrap_or(0);
        let fog_mode = PicaFogMode::from_register(update_buffer);
        let texture0_type = PicaTextureType::from_register(
            pica.register(TEXTURE0_PARAM_REGISTER).unwrap_or(0) >> 28,
        );
        let texture0_projection = texture0_type == PicaTextureType::Projection2D;
        let (linear_fog, fog_lut, gas_mode) = decode_fog_state(pica)?;

        let texture_environment = pica
            .texture_environment()
            .map_err(PicaFragmentPipelineError::Tev)?;
        let lighting =
            PicaLightingState::from_pica(pica).map_err(PicaFragmentPipelineError::Lighting)?;

        let mut enabled_units = (config & 0x7) as u8;
        if texture0_type == PicaTextureType::Disabled {
            enabled_units &= !1;
        }
        let texture_usage =
            PicaTextureUsage::for_draw(&texture_environment.stages, lighting.as_ref(), enabled_units);

        let texture_units = [
            PicaTextureUnit::from_pica_if_sampled(pica, 0, texture_usage.samples_unit(0))
                .map_err(PicaFragmentPipelineError::Texture)?,
            PicaTextureUnit::from_pica_if_sampled(pica, 1, texture_usage.samples_unit(1))
                .map_err(PicaFragmentPipelineError::Texture)?,
            PicaTextureUnit::from_pica_if_sampled(pica, 2, texture_usage.samples_unit(2))
                .map_err(PicaFragmentPipelineError::Texture)?,
        ];

        let procedural_texture = if config & (1 << 10) != 0 {
            Some(
                PicaProceduralTextureSampler::from_pica(pica)
                    .map_err(PicaFragmentPipelineError::ProceduralTexture)?,
            )
        } else {
            None
        };

        Ok(Self {
            texture_environment,
            texture_units,
            texture_usage,
            procedural_texture,
            output_state: pica
                .fragment_output_state()
                .map_err(PicaFragmentPipelineError::Output)?,
            linear_fog,
            fog_lut,
            gas_mode,
            fog_mode,
            texture0_type,
            texture2_coordinate_index: if config & (1 << 13) != 0 { 1 } else { 2 },
            texture0_projection,
            cube_faces: texture_usage
                .samples_unit(0)
                .then(|| super::texture::unit0_cube_faces(pica))
                .flatten(),
            lighting,
            shadow_texture: texture_usage
                .samples_unit(0)
                .then(|| super::texture::unit0_shadow_texture(pica))
                .flatten(),
            shadow_write: (pica.register(REG_COLOR_OPERATION_SHADOW).unwrap_or(0) & 0x3 == 3).then(
                || {
                    let raw = pica.register(REG_FRAGOP_SHADOW).unwrap_or(0);
                    (raw as u16, (raw >> 16) as u16)
                },
            ),
        })
    }

    /// Evaluates one fragment after texture fetch, using the captured draw state.
    ///
    /// Texture unit 3 uses the captured procedural generator and its interpolated LOD.
    pub fn shade_fragment(
        &self,
        memory: &GpuPhysicalMemory,
        varyings: &PicaFragmentVaryings,
    ) -> Result<[f32; 4], PicaFragmentPipelineError> {
        let mut texture_cache = PicaTextureCache::default();
        self.shade_fragment_with_texture_cache(memory, varyings, &mut texture_cache)
    }

    pub(crate) fn shade_fragment_with_texture_cache(
        &self,
        memory: &GpuPhysicalMemory,
        varyings: &PicaFragmentVaryings,
        texture_cache: &mut PicaTextureCache,
    ) -> Result<[f32; 4], PicaFragmentPipelineError> {
        validate_color("primary color", varyings.primary_color)?;
        validate_color("fragment primary color", varyings.fragment_primary_color)?;
        validate_color(
            "fragment secondary color",
            varyings.fragment_secondary_color,
        )?;

        let mut inputs = PicaFragmentInputs {
            primary_color: varyings.primary_color,
            fragment_primary_color: varyings.fragment_primary_color,
            fragment_secondary_color: varyings.fragment_secondary_color,
            ..PicaFragmentInputs::default()
        };

        for (index, unit) in self.texture_units.iter().enumerate() {
            if !unit.enabled || !self.texture_usage.samples_unit(index) {
                continue;
            }
            let coordinate_index = if index == 2 {
                self.texture2_coordinate_index
            } else {
                index
            };
            let [mut s, mut t] = varyings.texture_coordinates[coordinate_index];
            if index == 0 && self.texture0_projection {
                [s, t] = project_texture0_coordinate([s, t], varyings.texcoord0_w)
                    .ok_or(PicaFragmentPipelineError::InvalidTexture0W)?;
            }
            if let (0, Some(shadow)) = (index, self.shadow_texture) {
                // Depth is stored in the texel, so shadow samples are always nearest.
                let mut nearest = *unit;
                nearest.magnification_filter = super::texture::PicaTextureFilter::Nearest;
                nearest.minification_filter = super::texture::PicaTextureFilter::Nearest;

                let (texel, depth) = if shadow.cube {
                    // ShadowCube selects a face from the full (s, t, texcoord0 W)
                    // direction. Its comparison depth is the major-axis magnitude,
                    // matching PICA's cube-coordinate conversion.
                    let faces = self
                        .cube_faces
                        .as_ref()
                        .ok_or(PicaFragmentPipelineError::MissingCubeFaceAddresses)?;
                    let direction = [s, t, varyings.texcoord0_w];
                    let texel = nearest
                        .sample_cube_with_cache(memory, faces, direction, 0.0, texture_cache)
                        .map_err(PicaFragmentPipelineError::Texture)?;
                    let depth = direction[0]
                        .abs()
                        .max(direction[1].abs())
                        .max(direction[2].abs())
                        .min(1.0);
                    (texel, depth)
                } else {
                    if !shadow.orthographic {
                        [s, t] = project_texture0_coordinate([s, t], varyings.texcoord0_w)
                            .ok_or(PicaFragmentPipelineError::InvalidTexture0W)?;
                    }
                    let texel = nearest
                        .sample_lod_with_cache(memory, s, t, 0.0, texture_cache)
                        .map_err(PicaFragmentPipelineError::Texture)?;
                    (texel, varyings.texcoord0_w.abs().min(1.0))
                };

                let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0 + 0.5) as i32;
                let z = (depth * 0xFF_FFFF as f32) as i32 - ((shadow.bias as i32) << 1);
                let reference = (byte(texel[3]) << 16) | (byte(texel[2]) << 8) | byte(texel[1]);
                let density = if reference >= z { texel[0] } else { 0.0 };
                inputs.textures[0] = [density; 4];
                continue;
            }
            inputs.textures[index] = match (index, self.cube_faces) {
                (0, Some(faces)) => unit.sample_cube_with_cache(
                    memory,
                    &faces,
                    [s, t, varyings.texcoord0_w],
                    varyings.texture_lod[0].unwrap_or(0.0),
                    texture_cache,
                ),
                _ => match varyings.texture_lod[index] {
                    Some(lod) => unit.sample_lod_with_cache(memory, s, t, lod, texture_cache),
                    None => unit.sample_with_cache(
                        memory,
                        s,
                        t,
                        varyings.minifying[index],
                        texture_cache,
                    ),
                },
            }
            .map_err(PicaFragmentPipelineError::Texture)?;
        }

        if let Some(procedural_texture) = &self.procedural_texture {
            inputs.textures[3] = procedural_texture
                .sample_with_lod(
                    &varyings.texture_coordinates,
                    varyings.procedural_texture_lod,
                )
                .map_err(PicaFragmentPipelineError::ProceduralTexture)?;
        }

        if let Some(lighting) = &self.lighting {
            let bump_texel = lighting
                .bump_texture_unit()
                .map(|unit| inputs.textures[unit]);
            let shadow_texel = lighting
                .shadow_texture_unit()
                .map(|unit| inputs.textures[unit]);
            let lit = lighting.evaluate(&PicaLightingInput {
                quaternion: varyings.quaternion,
                view: varyings.view,
                bump_texel,
                shadow_texel,
            });
            inputs.fragment_primary_color = lit.primary;
            inputs.fragment_secondary_color = lit.secondary;
        }

        self.texture_environment
            .evaluate(&inputs)
            .map_err(PicaFragmentPipelineError::Tev)
    }

    /// Interpolates one covered triangle sample and evaluates textures/TEV.
    ///
    /// Barycentric coordinates are measured in screen space after clipping and
    /// viewport conversion. Varyings use reciprocal clip W; depth and coverage
    /// remain the responsibility of the rasterizer.
    pub fn shade_triangle_sample(
        &self,
        memory: &GpuPhysicalMemory,
        vertices: [PicaFragmentVertex; 3],
        barycentric: [f32; 3],
        minifying: [bool; 3],
    ) -> Result<[f32; 4], PicaFragmentSampleError> {
        let varyings = interpolate_triangle_varyings(vertices, barycentric, minifying)?;
        self.shade_fragment(memory, &varyings)
            .map_err(PicaFragmentSampleError::Pipeline)
    }

    /// Like [`Self::shade_triangle_sample`], but derives each texture unit's
    /// level of detail from screen-space derivatives.
    ///
    /// `barycentric_dx` and `barycentric_dy` are the barycentric coordinates of
    /// the pixels one step to the right and one step down. The LOD is the log2
    /// of the larger of the two coordinate steps measured in texels. A unit
    /// whose neighbouring samples cannot be interpolated falls back to the
    /// `minifying` flag. Derivative noise below `LOD_EPSILON` counts as zero.
    pub fn shade_triangle_sample_with_derivatives(
        &self,
        memory: &GpuPhysicalMemory,
        vertices: [PicaFragmentVertex; 3],
        barycentric: [f32; 3],
        barycentric_dx: [f32; 3],
        barycentric_dy: [f32; 3],
        minifying: [bool; 3],
    ) -> Result<[f32; 4], PicaFragmentSampleError> {
        let mut texture_cache = PicaTextureCache::default();
        self.shade_triangle_sample_with_derivatives_and_cache(
            memory,
            vertices,
            barycentric,
            barycentric_dx,
            barycentric_dy,
            minifying,
            &mut texture_cache,
        )
    }

    pub(crate) fn shade_triangle_sample_with_derivatives_and_cache(
        &self,
        memory: &GpuPhysicalMemory,
        vertices: [PicaFragmentVertex; 3],
        barycentric: [f32; 3],
        barycentric_dx: [f32; 3],
        barycentric_dy: [f32; 3],
        minifying: [bool; 3],
        texture_cache: &mut PicaTextureCache,
    ) -> Result<[f32; 4], PicaFragmentSampleError> {
        let mut varyings = interpolate_triangle_varyings(vertices, barycentric, minifying)?;
        let neighbours = (
            interpolate_triangle_varyings(vertices, barycentric_dx, minifying),
            interpolate_triangle_varyings(vertices, barycentric_dy, minifying),
        );
        if let (Ok(dx), Ok(dy)) = neighbours {
            for (index, unit) in self.texture_units.iter().enumerate() {
                if !unit.enabled || !self.texture_usage.samples_unit(index) {
                    continue;
                }
                let coordinate = if index == 2 {
                    self.texture2_coordinate_index
                } else {
                    index
                };
                let cube_map = index == 0 && self.cube_faces.is_some();
                let cube_lod_face = if cube_map {
                    texture_lod_cube_face(&varyings, coordinate)
                } else {
                    None
                };
                let project = |sample: &PicaFragmentVaryings| {
                    texture_lod_coordinates(
                        sample,
                        coordinate,
                        index,
                        self.texture0_projection,
                        cube_map,
                        cube_lod_face,
                    )
                };
                if let (Some(current), Some(dx_coordinate), Some(dy_coordinate)) =
                    (project(&varyings), project(&dx), project(&dy))
                {
                    let step = |other: [f32; 2]| {
                        let ds = (other[0] - current[0]) * f32::from(unit.width);
                        let dt = (other[1] - current[1]) * f32::from(unit.height);
                        ds.hypot(dt)
                    };
                    let longest = step(dx_coordinate).max(step(dy_coordinate));
                    if longest.is_finite() {
                        let lod = longest.max(f32::MIN_POSITIVE).log2();
                        varyings.texture_lod[index] =
                            Some(if lod < LOD_EPSILON { 0.0 } else { lod });
                    }
                }
            }
            if let Some(procedural_texture) = &self.procedural_texture {
                varyings.procedural_texture_lod = procedural_texture.lod_from_derivatives(
                    &varyings.texture_coordinates,
                    &dx.texture_coordinates,
                    &dy.texture_coordinates,
                );
            }
        }
        self.shade_fragment_with_texture_cache(memory, &varyings, texture_cache)
            .map_err(PicaFragmentSampleError::Pipeline)
    }

    /// Shades one triangle from an already resolved vertex-shader draw.
    pub fn shade_draw_triangle_sample(
        &self,
        memory: &GpuPhysicalMemory,
        draw: &PicaFragmentDraw,
        triangle_index: usize,
        barycentric: [f32; 3],
        minifying: [bool; 3],
    ) -> Result<[f32; 4], PicaFragmentSampleError> {
        let triangle =
            draw.triangles
                .get(triangle_index)
                .ok_or(PicaFragmentSampleError::InvalidTriangle {
                    triangle: triangle_index,
                })?;
        let vertices = [
            draw.vertices[triangle[0]],
            draw.vertices[triangle[1]],
            draw.vertices[triangle[2]],
        ];
        self.shade_triangle_sample(memory, vertices, barycentric, minifying)
    }

    /// Resolves output-map vertices directly into a perspective-correct fragment.
    ///
    /// This adapter keeps the existing vertex output-map and rasterizer modules
    /// untouched. The caller supplies screen-space barycentrics from its
    /// coverage stage and explicit defaults for unmapped color/UV semantics.
    pub fn shade_resolved_triangle_sample(
        &self,
        memory: &GpuPhysicalMemory,
        vertices: [PicaResolvedVertex; 3],
        barycentric: [f32; 3],
        default_primary_color: [f32; 4],
        default_texture_coordinates: [[f32; 2]; 3],
        minifying: [bool; 3],
    ) -> Result<[f32; 4], PicaFragmentSampleError> {
        let vertices = vertices.map(|vertex| {
            PicaFragmentVertex::from_resolved(
                &vertex,
                default_primary_color,
                default_texture_coordinates,
            )
        });
        self.shade_triangle_sample(memory, vertices, barycentric, minifying)
    }

    /// Returns whether this draw uses the explicit, non-emulated GAS fallback.
    pub(super) const fn gas_mode(&self) -> bool {
        self.gas_mode
    }

    /// Applies the draw's captured fog state after TEV and before fragment output.
    pub(super) fn apply_fog(&self, color: [f32; 4], depth: f32) -> [f32; 4] {
        if let Some(fog) = self.linear_fog {
            fog.apply(color, depth)
        } else if let Some(fog) = self.fog_lut {
            fog.apply(color, depth)
        } else {
            color
        }
    }

    /// Guest texture-unit descriptors captured for this draw.
    ///
    /// Addresses remain guest physical addresses and must be resolved/read
    /// through the GPU memory model; they are never host pointers.
    pub const fn texture_units(&self) -> &[PicaTextureUnit; 3] {
        &self.texture_units
    }

    /// Six TEV stages. Constant colors are runtime data and are not part of a pipeline key.
    pub const fn texture_environment(&self) -> &PicaTextureEnvironment {
        &self.texture_environment
    }

    /// Stage update masks alter combiner sequencing and therefore belong to pipeline identity.
    pub const fn tev_update_masks(&self) -> (u8, u8) {
        (
            self.texture_environment.update_mask_rgb(),
            self.texture_environment.update_mask_alpha(),
        )
    }

    /// Initial combiner buffer color is dynamic data, not pipeline identity.
    pub const fn tev_combiner_buffer_color(&self) -> [f32; 4] {
        self.texture_environment.combiner_buffer_color()
    }

    /// Fixed-function blend, logic, alpha-test and stencil selectors.
    pub const fn output_state(&self) -> PicaFragmentOutputState {
        self.output_state
    }

    pub const fn fog_mode(&self) -> PicaFogMode {
        self.fog_mode
    }

    pub const fn texture0_type(&self) -> PicaTextureType {
        self.texture0_type
    }

    pub const fn texture2_coordinate_index(&self) -> usize {
        self.texture2_coordinate_index
    }

    pub const fn cube_face_addresses(&self) -> Option<[u32; 6]> {
        self.cube_faces
    }

    /// Hardware-enabled ordinary texture units actually read by this draw.
    pub const fn sampled_texture_units(&self) -> u8 {
        self.texture_usage.sampled_units()
    }

    pub const fn shadow_texture(&self) -> Option<PicaShadowTexture> {
        self.shadow_texture
    }

    pub const fn procedural_texture_enabled(&self) -> bool {
        self.procedural_texture.is_some()
    }

    pub(crate) fn lighting_pipeline_key(&self) -> Option<super::lighting::PicaLightingPipelineKey> {
        self.lighting.as_ref().map(PicaLightingState::pipeline_key)
    }

    /// Returns the complete per-draw lighting values and LUT data.
    pub fn lighting_runtime_state(&self) -> Option<super::lighting::PicaLightingRuntimeState> {
        self.lighting.as_ref().map(PicaLightingState::runtime_state)
    }

    /// Linear fog values captured from guest registers, if selected.
    pub const fn linear_fog_runtime(&self) -> Option<(f32, f32, [f32; 3], bool)> {
        match self.linear_fog {
            Some(fog) => Some((fog.slope, fog.offset, fog.color, fog.z_flip)),
            None => None,
        }
    }

    /// Fog LUT values and color captured from guest registers, if selected.
    pub const fn fog_lut_runtime(&self) -> Option<([u32; FOG_LUT_ENTRY_COUNT], [f32; 3], bool)> {
        match self.fog_lut {
            Some(fog) => Some((fog.entries, fog.color, fog.z_flip)),
            None => None,
        }
    }

    /// Returns whether this draw has alpha testing enabled.
    pub const fn alpha_test_enabled(&self) -> bool {
        self.output_state.alpha_test_enabled
    }

    /// Shadow-map write terms (raw float1.5.10 constant, linear) when the
    /// fragment operation is Shadow.
    pub const fn shadow_write(&self) -> Option<(u16, u16)> {
        self.shadow_write
    }

    /// Returns the guest's stencil-test and stencil-operation snapshot.
    pub const fn stencil_state(&self) -> super::PicaStencilState {
        self.output_state.stencil
    }

    /// Evaluates the guest-configured alpha test for a shaded fragment.
    pub fn alpha_test_passes(&self, source: [f32; 4]) -> Result<bool, PicaFragmentPipelineError> {
        self.output_state
            .alpha_test_passes(source[3])
            .map_err(PicaFragmentPipelineError::Output)
    }

    /// Applies the captured blend or logic operation to a shaded fragment and
    /// the destination pixel already stored in the RGBA8 color target.
    pub fn apply_fragment_output(
        &self,
        source: [f32; 4],
        destination: [f32; 4],
    ) -> Result<[u8; 4], PicaFragmentPipelineError> {
        self.output_state
            .apply(source, destination)
            .map_err(PicaFragmentPipelineError::Output)
    }
}

impl Pica200 {
    /// Decodes the current fragment-stage state for reuse across one draw.
    pub fn fragment_pipeline(&self) -> Result<PicaFragmentPipeline, PicaFragmentPipelineError> {
        PicaFragmentPipeline::from_pica(self)
    }
}

fn validate_color(name: &'static str, color: [f32; 4]) -> Result<(), PicaFragmentPipelineError> {
    for (channel, value) in color.into_iter().enumerate() {
        if !value.is_finite() {
            return Err(PicaFragmentPipelineError::NonFiniteColor {
                attribute: name,
                channel,
            });
        }
    }
    Ok(())
}

/// Error while interpolating or shading a fragment sample.
#[derive(Clone, Debug, PartialEq)]
pub enum PicaFragmentSampleError {
    Interpolation(PicaFragmentInterpolationError),
    Pipeline(PicaFragmentPipelineError),
    InvalidTriangle { triangle: usize },
}

impl std::fmt::Display for PicaFragmentSampleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interpolation(error) => {
                write!(formatter, "PICA fragment interpolation failed: {error}")
            }
            Self::Pipeline(error) => write!(formatter, "{error}"),
            Self::InvalidTriangle { triangle } => {
                write!(formatter, "PICA fragment draw has no triangle {triangle}")
            }
        }
    }
}

impl std::error::Error for PicaFragmentSampleError {}

/// Failures while preparing or evaluating the fixed-function fragment stage.
#[derive(Clone, Debug, PartialEq)]
pub enum PicaFragmentPipelineError {
    Texture(PicaTextureError),
    Tev(PicaTevError),
    Output(PicaFragmentOutputError),
    ProceduralTexture(PicaProceduralTextureError),
    Lighting(PicaLightingError),
    UnsupportedFogMode {
        mode: u8,
    },
    InvalidTexture0W,
    MissingCubeFaceAddresses,
    NonFiniteColor {
        attribute: &'static str,
        channel: usize,
    },
}

impl std::fmt::Display for PicaFragmentPipelineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Texture(error) => {
                write!(formatter, "PICA fragment texture stage failed: {error}")
            }
            Self::Tev(error) => write!(formatter, "PICA TEV combiner failed: {error}"),
            Self::Output(error) => write!(formatter, "PICA fragment output stage failed: {error}"),
            Self::ProceduralTexture(error) => {
                write!(formatter, "PICA procedural texture stage failed: {error}")
            }
            Self::Lighting(error) => {
                write!(formatter, "PICA fragment lighting failed: {error}")
            }
            Self::UnsupportedFogMode { mode } => write!(
                formatter,
                "PICA fog mode {mode} is reserved and not implemented"
            ),
            Self::InvalidTexture0W => {
                formatter.write_str("PICA projected texture unit 0 has an invalid TexCoord0 W")
            }
            Self::MissingCubeFaceAddresses => {
                formatter.write_str("PICA cube texture unit 0 has no face addresses")
            }
            Self::NonFiniteColor { attribute, channel } => write!(
                formatter,
                "PICA fragment {attribute} channel {channel} is not finite"
            ),
        }
    }
}

impl std::error::Error for PicaFragmentPipelineError {}

/// Derivative noise below this LOD is treated as exact 1:1 sampling.
const LOD_EPSILON: f32 = 1.0e-3;

/// Perspective-correct interpolation of one triangle sample.
fn interpolate_triangle_varyings(
    vertices: [PicaFragmentVertex; 3],
    barycentric: [f32; 3],
    minifying: [bool; 3],
) -> Result<PicaFragmentVaryings, PicaFragmentSampleError> {
    let weight_sum = barycentric.iter().sum::<f32>();
    if barycentric.iter().any(|value| !value.is_finite())
        || !weight_sum.is_finite()
        || weight_sum.abs() <= f32::EPSILON
    {
        return Err(PicaFragmentSampleError::Interpolation(
            PicaFragmentInterpolationError::InvalidBarycentricCoordinates,
        ));
    }

    let weights = barycentric.map(|value| value / weight_sum);
    let mut reciprocal_w = [0.0; 3];
    for (index, vertex) in vertices.iter().enumerate() {
        let w = vertex.clip_position[3];
        if !w.is_finite() || w <= 0.0 {
            return Err(PicaFragmentSampleError::Interpolation(
                PicaFragmentInterpolationError::InvalidClipW { vertex: index },
            ));
        }
        reciprocal_w[index] = 1.0 / w;
    }

    let denominator = (0..3)
        .map(|index| weights[index] * reciprocal_w[index])
        .sum::<f32>();
    if !denominator.is_finite() || denominator.abs() <= f32::EPSILON {
        return Err(PicaFragmentSampleError::Interpolation(
            PicaFragmentInterpolationError::InvalidPerspectiveDenominator,
        ));
    }

    // Perspective-correct weights, fetched once per vertex. The products are
    // evaluated in the same order as a per-lane sum so results are identical.
    let coefficients: [f32; 3] = std::array::from_fn(|index| weights[index] * reciprocal_w[index]);
    let interpolate4 = |select: fn(&PicaFragmentVertex) -> [f32; 4]| {
        let values = [
            select(&vertices[0]),
            select(&vertices[1]),
            select(&vertices[2]),
        ];
        std::array::from_fn(|lane| {
            (coefficients[0] * values[0][lane]
                + coefficients[1] * values[1][lane]
                + coefficients[2] * values[2][lane])
                / denominator
        })
    };
    let interpolate2 = |coordinate: usize| {
        let values = [
            vertices[0].texture_coordinates[coordinate],
            vertices[1].texture_coordinates[coordinate],
            vertices[2].texture_coordinates[coordinate],
        ];
        std::array::from_fn(|lane| {
            (coefficients[0] * values[0][lane]
                + coefficients[1] * values[1][lane]
                + coefficients[2] * values[2][lane])
                / denominator
        })
    };

    let interpolate_scalar = |select: fn(&PicaFragmentVertex) -> f32| {
        (0..3)
            .map(|index| weights[index] * reciprocal_w[index] * select(&vertices[index]))
            .sum::<f32>()
            / denominator
    };

    let varyings = PicaFragmentVaryings {
        primary_color: interpolate4(|vertex| vertex.primary_color),
        fragment_primary_color: interpolate4(|vertex| vertex.fragment_primary_color),
        fragment_secondary_color: interpolate4(|vertex| vertex.fragment_secondary_color),
        texture_coordinates: [interpolate2(0), interpolate2(1), interpolate2(2)],
        texcoord0_w: interpolate_scalar(|vertex| vertex.texcoord0_w),
        quaternion: [
            interpolate_scalar(|vertex| vertex.quaternion[0]),
            interpolate_scalar(|vertex| vertex.quaternion[1]),
            interpolate_scalar(|vertex| vertex.quaternion[2]),
            interpolate_scalar(|vertex| vertex.quaternion[3]),
        ],
        view: [
            interpolate_scalar(|vertex| vertex.view[0]),
            interpolate_scalar(|vertex| vertex.view[1]),
            interpolate_scalar(|vertex| vertex.view[2]),
        ],
        minifying,
        texture_lod: [None; 3],
        procedural_texture_lod: None,
    };
    Ok(varyings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::PicaShadedVertex;
    use crate::gpu::physical_memory::VRAM_BASE;
    use crate::gpu::{
        PicaTevSource, REG_BLEND_FUNC, REG_COLOR_OPERATION, REG_FOG_COLOR, REG_FOG_LINEAR_OFFSET,
        REG_FOG_LINEAR_SLOPE, REG_FOG_LUT_DATA0, REG_FOG_LUT_INDEX, REG_TEXENV_UPDATE_BUFFER,
        TEXENV_STAGE_SOURCE_REGISTERS,
    };

    fn configure_texture(pica: &mut Pica200, unit: usize, address: u32, width: u16, height: u16) {
        let registers = match unit {
            0 => [0x081, 0x082, 0x083, 0x085, 0x08E],
            1 => [0x091, 0x092, 0x093, 0x095, 0x096],
            2 => [0x099, 0x09A, 0x09B, 0x09D, 0x09E],
            _ => panic!("test texture unit out of range"),
        };
        pica.write_register(registers[0], 0).unwrap();
        pica.write_register(registers[1], (u32::from(width) << 16) | u32::from(height))
            .unwrap();
        pica.write_register(registers[2], 0).unwrap();
        pica.write_register(registers[3], address >> 3).unwrap();
        pica.write_register(registers[4], 0).unwrap();
    }

    fn configure_tev(pica: &mut Pica200, first_source: PicaTevSource) {
        for stage in 0..6u16 {
            let base = TEXENV_STAGE_SOURCE_REGISTERS[stage as usize];
            let source = if stage == 0 {
                let value = match first_source {
                    PicaTevSource::PrimaryColor => 0,
                    PicaTevSource::FragmentPrimaryColor => 1,
                    PicaTevSource::FragmentSecondaryColor => 2,
                    PicaTevSource::Texture0 => 3,
                    PicaTevSource::Texture1 => 4,
                    PicaTevSource::Texture2 => 5,
                    PicaTevSource::Texture3 => 6,
                    PicaTevSource::PreviousBuffer => 13,
                    PicaTevSource::Constant => 14,
                    PicaTevSource::Previous => 15,
                };
                value | (value << 16)
            } else {
                15 | (15 << 16)
            };
            pica.write_register(base, source).unwrap();
            pica.write_register(base + 1, 0).unwrap();
            pica.write_register(base + 2, 0).unwrap();
            pica.write_register(base + 3, 0).unwrap();
            pica.write_register(base + 4, 0).unwrap();
        }
    }

    #[test]
    fn bump_mapping_keeps_its_selected_texture_unit_active() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1 << 1).unwrap();
        configure_texture(&mut pica, 1, VRAM_BASE, 8, 8);
        configure_tev(&mut pica, PicaTevSource::PrimaryColor);

        // Enable lighting and select texture unit 1 for normal-map bump mapping.
        pica.write_register(0x08F, 1).unwrap();
        pica.write_register(0x1C3, (1 << 28) | (1 << 22)).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        assert_eq!(pipeline.sampled_texture_units(), 0b010);
    }

    #[test]
    fn ignores_enabled_texture_unit_when_tev_and_lighting_do_not_reference_it() {
        let mut pica = Pica200::new();
        // Unit 1 is enabled, but its zeroed descriptor has invalid dimensions.
        pica.write_register(REG_TEXUNIT_CONFIG, 1 << 1).unwrap();
        configure_tev(&mut pica, PicaTevSource::PrimaryColor);

        let pipeline = pica.fragment_pipeline().unwrap();
        assert_eq!(pipeline.sampled_texture_units(), 0);
        let output = pipeline
            .shade_fragment(&GpuPhysicalMemory::new(), &PicaFragmentVaryings::default())
            .unwrap();
        assert_eq!(output, [1.0; 4]);
    }

    #[test]
    fn texture_fetch_flows_through_all_six_tev_stages() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        configure_texture(&mut pica, 0, VRAM_BASE, 8, 8);
        configure_tev(&mut pica, PicaTevSource::Texture0);

        let mut memory = GpuPhysicalMemory::new();
        let mut texture = Vec::with_capacity(8 * 8 * 4);
        for _ in 0..64 {
            texture.extend_from_slice(&[40, 30, 20, 10]);
        }
        memory.write(VRAM_BASE, &texture).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        let varyings = PicaFragmentVaryings {
            texture_coordinates: [[2.5 / 8.0, 3.5 / 8.0]; 3],
            ..PicaFragmentVaryings::default()
        };
        assert_eq!(
            pipeline.shade_fragment(&memory, &varyings).unwrap(),
            [10.0 / 255.0, 20.0 / 255.0, 30.0 / 255.0, 40.0 / 255.0]
        );
    }

    #[test]
    fn shadow2d_texture_compares_projected_depth_with_the_stored_map() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        configure_texture(&mut pica, 0, VRAM_BASE, 8, 8);
        // Shadow2D, clamp-to-edge, perspective divide enabled.
        pica.write_register(0x083, 2 << 28).unwrap();
        pica.write_register(0x08B, 0).unwrap();
        configure_tev(&mut pica, PicaTevSource::Texture0);

        // Bytes are A,B,G,R: stored depth 0x800000 and density 200.
        let mut memory = GpuPhysicalMemory::new();
        let mut texture = Vec::new();
        for _ in 0..64 {
            texture.extend_from_slice(&[0x80, 0x00, 0x00, 200]);
        }
        memory.write(VRAM_BASE, &texture).unwrap();

        let shade = |pica: &Pica200, w: f32| {
            pica.fragment_pipeline()
                .unwrap()
                .shade_fragment(
                    &memory,
                    &PicaFragmentVaryings {
                        texture_coordinates: [[0.5 * w, 0.5 * w]; 3],
                        texcoord0_w: w,
                        ..PicaFragmentVaryings::default()
                    },
                )
                .unwrap()
        };
        let lit = 200.0 / 255.0;
        // Nearer than the stored depth: density passes. Farther: shadowed.
        assert_eq!(shade(&pica, 0.25), [lit; 4]);
        assert_eq!(shade(&pica, 0.75), [0.0; 4]);
        // A bias moves the comparison depth toward the light.
        pica.write_register(0x08B, 0x7F_FFFF << 1).unwrap();
        assert_eq!(shade(&pica, 0.75), [lit; 4]);
    }

    #[test]
    fn shadow_cube_uses_selected_face_and_major_axis_depth_with_bias() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        configure_texture(&mut pica, 0, VRAM_BASE, 8, 8);
        // ShadowCube, nearest sampling; each face stores a distinct density.
        pica.write_register(0x083, 4 << 28).unwrap();
        pica.write_register(0x08B, 0).unwrap();
        for face in 1..6u32 {
            let face_address = ((VRAM_BASE >> 3) + face * 32) & 0x003F_FFFF;
            pica.write_register(0x085 + face as u16, face_address)
                .unwrap();
        }
        configure_tev(&mut pica, PicaTevSource::Texture0);

        let mut memory = GpuPhysicalMemory::new();
        for face in 0..6u32 {
            let address = VRAM_BASE + face * 8 * 8 * 4;
            // Stored depth is 0x800000; R/density differs by face.
            let density = 200 + face as u8;
            let mut texture = Vec::with_capacity(8 * 8 * 4);
            for _ in 0..64 {
                texture.extend_from_slice(&[0x80, 0x00, 0x00, density]);
            }
            memory.write(address, &texture).unwrap();
        }

        let pipeline = pica.fragment_pipeline().unwrap();
        assert!(pipeline.shadow_texture.unwrap().cube);
        let shade = |coordinates: [[f32; 2]; 3], w: f32| {
            pipeline
                .shade_fragment(
                    &memory,
                    &PicaFragmentVaryings {
                        texture_coordinates: coordinates,
                        texcoord0_w: w,
                        ..PicaFragmentVaryings::default()
                    },
                )
                .unwrap()
        };

        // +X is selected from the 3D direction. Its major-axis depth is 1.0,
        // not W=0.5, so the un-biased comparison rejects the stored 0x800000.
        assert_eq!(shade([[1.0, 0.0]; 3], 0.5), [0.0; 4]);

        // A full legal bias moves the comparison depth below the stored value.
        pica.write_register(0x08B, 0x7F_FFFF << 1).unwrap();
        let biased = pica.fragment_pipeline().unwrap();
        assert!(biased.shadow_texture.unwrap().cube);
        // Every face must use its own low-22-bit address register and the
        // correct PICA direction-to-face mapping.
        let directions = [
            ([[1.0, 0.0]; 3], 0.5),  // +X, base address
            ([[-1.0, 0.0]; 3], 0.5), // -X
            ([[0.0, 1.0]; 3], 0.5),  // +Y
            ([[0.0, -1.0]; 3], 0.5), // -Y
            ([[0.0, 0.0]; 3], 1.0),  // +Z
            ([[0.0, 0.0]; 3], -1.0), // -Z
        ];
        for (face, (coordinates, w)) in directions.into_iter().enumerate() {
            let output = biased
                .shade_fragment(
                    &memory,
                    &PicaFragmentVaryings {
                        texture_coordinates: coordinates,
                        texcoord0_w: w,
                        ..PicaFragmentVaryings::default()
                    },
                )
                .unwrap();
            let density = (200 + face as u8) as f32 / 255.0;
            assert_eq!(output, [density; 4], "wrong ShadowCube face {face}");
        }
    }

    #[test]
    fn shadow_cube_density_reaches_fragment_lighting() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        configure_texture(&mut pica, 0, VRAM_BASE, 8, 8);
        pica.write_register(0x083, 4 << 28).unwrap();
        pica.write_register(0x08B, 0).unwrap();

        // A +Z-facing directional light has red diffuse and red scene ambient.
        pica.write_register(0x08F, 1).unwrap();
        pica.write_register(0x1C0, 51 << 20).unwrap();
        pica.write_register(0x142, 255 << 20).unwrap();
        pica.write_register(0x145, 0x3C00).unwrap();
        pica.write_register(0x149, 1).unwrap();
        pica.write_register(0x1C2, 0).unwrap();
        // Enable the shadow mask on primary diffuse; disable spot/distance LUTs.
        pica.write_register(0x1C3, 1 | (1 << 16)).unwrap();
        pica.write_register(0x1C4, 0xFF00_FF00 | (1 << 19)).unwrap();
        pica.write_register(0x1D9, 0).unwrap();
        configure_tev(&mut pica, PicaTevSource::FragmentPrimaryColor);

        // +X face stores a fully passing depth and a 64/255 shadow density.
        let mut memory = GpuPhysicalMemory::new();
        let mut shadow_map = Vec::with_capacity(8 * 8 * 4);
        for _ in 0..64 {
            // PICA RGBA8 is stored as ABGR bytes; decode to R=64, G=B=A=255.
            shadow_map.extend_from_slice(&[255, 255, 255, 64]);
        }
        memory.write(VRAM_BASE, &shadow_map).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        assert_eq!(pipeline.sampled_texture_units(), 1);
        let output = pipeline
            .shade_fragment(
                &memory,
                &PicaFragmentVaryings {
                    texture_coordinates: [[1.0, 0.0]; 3],
                    texcoord0_w: 0.5,
                    ..PicaFragmentVaryings::default()
                },
            )
            .unwrap();

        let expected_red = (51.0 + 64.0) / 255.0;
        assert!(
            (output[0] - expected_red).abs() < 1e-4,
            "output={output:?}, expected red={expected_red}"
        );
        assert_eq!(output[1], 0.0);
        assert_eq!(output[2], 0.0);
        assert_eq!(output[3], 1.0);
    }

    #[test]
    fn projected_texture0_divides_uv_by_texcoord0_w() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        configure_texture(&mut pica, 0, VRAM_BASE, 8, 8);
        // Projection2D with clamp-to-border on both axes.
        pica.write_register(0x083, (3 << 28) | (1 << 12) | (1 << 8))
            .unwrap();
        configure_tev(&mut pica, PicaTevSource::Texture0);

        let mut memory = GpuPhysicalMemory::new();
        let mut texture = Vec::with_capacity(8 * 8 * 4);
        for _ in 0..64 {
            texture.extend_from_slice(&[40, 30, 20, 10]);
        }
        memory.write(VRAM_BASE, &texture).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        let varyings = PicaFragmentVaryings {
            texture_coordinates: [[1.5, 0.25]; 3],
            texcoord0_w: 2.0,
            ..PicaFragmentVaryings::default()
        };
        assert_eq!(
            pipeline.shade_fragment(&memory, &varyings).unwrap(),
            [10.0 / 255.0, 20.0 / 255.0, 30.0 / 255.0, 40.0 / 255.0]
        );
    }

    #[test]
    fn projected_texture0_rejects_zero_or_non_finite_w() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        configure_texture(&mut pica, 0, VRAM_BASE, 8, 8);
        pica.write_register(0x083, 3 << 28).unwrap();
        configure_tev(&mut pica, PicaTevSource::Texture0);
        let pipeline = pica.fragment_pipeline().unwrap();

        for texcoord0_w in [0.0, f32::NAN, f32::INFINITY] {
            let varyings = PicaFragmentVaryings {
                texcoord0_w,
                ..PicaFragmentVaryings::default()
            };
            assert_eq!(
                pipeline.shade_fragment(&GpuPhysicalMemory::new(), &varyings),
                Err(PicaFragmentPipelineError::InvalidTexture0W)
            );
        }
    }

    #[test]
    fn texture_two_uses_the_guest_selected_coordinate_set() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, (1 << 2) | (1 << 13))
            .unwrap();
        configure_texture(&mut pica, 2, VRAM_BASE, 8, 8);
        configure_tev(&mut pica, PicaTevSource::Texture2);

        let mut memory = GpuPhysicalMemory::new();
        let mut texture = vec![0; 8 * 8 * 4];
        for y in 0..8 {
            for x in 0..8 {
                let morton = (x & 1)
                    | ((y & 1) << 1)
                    | ((x & 2) << 1)
                    | ((y & 2) << 2)
                    | ((x & 4) << 2)
                    | ((y & 4) << 3);
                texture[morton * 4..morton * 4 + 4].copy_from_slice(&[
                    255,
                    0,
                    y as u8 * 20,
                    x as u8 * 20,
                ]);
            }
        }
        memory.write(VRAM_BASE, &texture).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        let varyings = PicaFragmentVaryings {
            // t is inverted by the sampler (rows are stored bottom to top),
            // so 1 - t addresses the stored row used to fill the texture.
            texture_coordinates: [
                [0.5 / 8.0, 1.0 - 0.5 / 8.0],
                [1.5 / 8.0, 1.0 - 2.5 / 8.0],
                [5.5 / 8.0, 1.0 - 6.5 / 8.0],
            ],
            ..PicaFragmentVaryings::default()
        };
        let output = pipeline.shade_fragment(&memory, &varyings).unwrap();
        assert_eq!(output[0], 20.0 / 255.0);
        assert_eq!(output[1], 40.0 / 255.0);
    }

    #[test]
    fn applies_guest_configured_framebuffer_blending_after_tev() {
        let mut pica = Pica200::new();
        pica.write_register(REG_COLOR_OPERATION, 1 << 8).unwrap();
        pica.write_register(REG_BLEND_FUNC, (6 << 16) | (7 << 20) | (1 << 24))
            .unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();

        assert_eq!(
            pipeline.apply_fragment_output([1.0, 0.0, 0.0, 0.5], [0.0, 0.0, 1.0, 1.0],),
            Ok([128, 0, 127, 128])
        );
    }

    #[test]
    fn linear_fog_uses_signed_fixed_point_depth_blend_and_preserves_alpha() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 1).unwrap();
        pica.write_register(REG_FOG_COLOR, 0x00FF_8040).unwrap();
        pica.write_register(REG_FOG_LINEAR_SLOPE, 2048).unwrap();
        pica.write_register(REG_FOG_LINEAR_OFFSET, 0).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        let color = pipeline.apply_fog([1.0, 0.5, 0.0, 0.25], 0.25);
        assert!((color[0] - (0.25 + (64.0 / 255.0) * 0.75)).abs() < 1.0e-6);
        assert!((color[1] - (0.5 * 0.25 + (128.0 / 255.0) * 0.75)).abs() < 1.0e-6);
        assert!((color[2] - 0.75).abs() < 1.0e-6);
        assert_eq!(color[3], 0.25);
    }

    #[test]
    fn linear_fog_applies_z_flip_and_clamps_its_factor() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 1 | (1 << 16))
            .unwrap();
        pica.write_register(REG_FOG_COLOR, 0).unwrap();
        pica.write_register(REG_FOG_LINEAR_SLOPE, 2048).unwrap();
        pica.write_register(REG_FOG_LINEAR_OFFSET, 0).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        let flipped = pipeline.apply_fog([1.0, 0.5, 0.25, 1.0], 0.25);
        assert!((flipped[0] - 0.75).abs() < 1.0e-6);
        assert!((flipped[1] - 0.375).abs() < 1.0e-6);
        assert!((flipped[2] - 0.1875).abs() < 1.0e-6);

        pica.write_register(REG_FOG_LINEAR_OFFSET, 0xD000).unwrap();
        let below_range = pica.fragment_pipeline().unwrap().apply_fog([1.0; 4], 0.0);
        assert_eq!(below_range, [0.0, 0.0, 0.0, 1.0]);

        pica.write_register(REG_FOG_LINEAR_OFFSET, 0x4000).unwrap();
        let above_range = pica.fragment_pipeline().unwrap().apply_fog([1.0; 4], 0.0);
        assert_eq!(above_range, [1.0; 4]);
    }

    #[test]
    fn fog_lut_interpolates_the_signed_difference_and_preserves_alpha() {
        let mut pica = Pica200::new();
        pica.write_register(REG_FOG_COLOR, 0x0000_00FF).unwrap();
        pica.write_register(REG_FOG_LUT_INDEX, 0).unwrap();
        // Entry 0 has a value of 512/2048 and a +1024 interpolation delta.
        pica.write_register(REG_FOG_LUT_DATA0, (512 << 13) | 1024)
            .unwrap();
        pica.write_register(REG_FOG_LUT_DATA0 + 1, 1535 << 13)
            .unwrap();
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 5).unwrap();

        let pipeline = pica.fragment_pipeline().unwrap();
        // Depth 1/256 selects half-way between LUT entries 0 and 1.
        let color = pipeline.apply_fog([0.0, 0.0, 1.0, 0.375], 1.0 / 256.0);
        let expected_factor = 1024.0 / 2048.0;
        assert!((color[0] - (1.0 - expected_factor)).abs() < 1.0e-3);
        assert!((color[2] - expected_factor).abs() < 1.0e-3);
        assert_eq!(color[3], 0.375);
    }

    #[test]
    fn fog_lut_clamps_factor_and_respects_z_flip() {
        let mut pica = Pica200::new();
        pica.write_register(REG_FOG_COLOR, 0).unwrap();
        pica.write_register(REG_FOG_LUT_INDEX, 127).unwrap();
        // A negative table delta clamps the resulting fog factor at zero.
        pica.write_register(REG_FOG_LUT_DATA0, 0x1C00).unwrap();
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 5 | (1 << 16))
            .unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();
        let color = pipeline.apply_fog([1.0; 4], 0.0);
        assert_eq!(color, [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn fog_mode_selector_table_covers_all_three_bit_values() {
        let expected = [
            PicaFogMode::Disabled,
            PicaFogMode::Linear,
            PicaFogMode::Reserved(2),
            PicaFogMode::Reserved(3),
            PicaFogMode::Reserved(4),
            PicaFogMode::FogLut,
            PicaFogMode::Reserved(6),
            PicaFogMode::Gas,
        ];

        for (selector, expected_mode) in expected.into_iter().enumerate() {
            assert_eq!(PicaFogMode::from_register(selector as u32), expected_mode);
        }
        // Other GPUREG_TEXENV_UPDATE_BUFFER fields must not affect this selector.
        assert_eq!(PicaFogMode::from_register(0x0001_0001), PicaFogMode::Linear);
    }

    #[test]
    fn gas_fog_mode_builds_pipeline_with_explicit_transparent_fallback() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 7).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();
        assert!(pipeline.gas_mode());
    }

    #[test]
    fn reserved_fog_modes_are_rejected_explicitly() {
        for mode in [2, 3, 4, 6] {
            let mut pica = Pica200::new();
            pica.write_register(REG_TEXENV_UPDATE_BUFFER, mode).unwrap();
            assert_eq!(
                pica.fragment_pipeline(),
                Err(PicaFragmentPipelineError::UnsupportedFogMode { mode: mode as u8 })
            );
        }
    }

    #[test]
    fn perspective_correctly_interpolates_output_map_color_and_uvs() {
        let mut pica = Pica200::new();
        configure_tev(&mut pica, PicaTevSource::PrimaryColor);
        let pipeline = pica.fragment_pipeline().unwrap();

        let vertices = [
            PicaFragmentVertex {
                clip_position: [-1.0, -1.0, 0.0, 1.0],
                primary_color: [1.0, 0.0, 0.0, 1.0],
                fragment_primary_color: [1.0; 4],
                fragment_secondary_color: [0.0; 4],
                texture_coordinates: [[0.0, 0.0]; 3],
                texcoord0_w: 1.0,
                quaternion: [0.0, 0.0, 0.0, 1.0],
                view: [0.0, 0.0, 1.0],
            },
            PicaFragmentVertex {
                clip_position: [2.0, -2.0, 0.0, 2.0],
                primary_color: [0.0, 1.0, 0.0, 1.0],
                fragment_primary_color: [1.0; 4],
                fragment_secondary_color: [0.0; 4],
                texture_coordinates: [[1.0, 0.0]; 3],
                texcoord0_w: 1.0,
                quaternion: [0.0, 0.0, 0.0, 1.0],
                view: [0.0, 0.0, 1.0],
            },
            PicaFragmentVertex {
                clip_position: [0.0, 4.0, 0.0, 4.0],
                primary_color: [0.0, 0.0, 1.0, 1.0],
                fragment_primary_color: [1.0; 4],
                fragment_secondary_color: [0.0; 4],
                texture_coordinates: [[0.0, 1.0]; 3],
                texcoord0_w: 1.0,
                quaternion: [0.0, 0.0, 0.0, 1.0],
                view: [0.0, 0.0, 1.0],
            },
        ];

        let output = pipeline
            .shade_triangle_sample(
                &GpuPhysicalMemory::new(),
                vertices,
                [0.25, 0.5, 0.25],
                [false; 3],
            )
            .unwrap();
        assert!((output[0] - 4.0 / 9.0).abs() < 1.0e-6);
        assert!((output[1] - 4.0 / 9.0).abs() < 1.0e-6);
        assert!((output[2] - 1.0 / 9.0).abs() < 1.0e-6);
    }

    #[test]
    fn resolves_vertex_output_map_values_before_fragment_interpolation() {
        let mut pica = Pica200::new();
        configure_tev(&mut pica, PicaTevSource::PrimaryColor);
        let pipeline = pica.fragment_pipeline().unwrap();
        let vertices = [
            PicaResolvedVertex {
                position: [-1.0, -1.0, 0.0, 1.0],
                color: Some([1.0, 0.0, 0.0, 1.0]),
                texcoords: [Some([0.0, 0.0]), None, None],
                texcoord0_w: 1.0,
                quaternion: None,
                view: None,
            },
            PicaResolvedVertex {
                position: [2.0, -2.0, 0.0, 2.0],
                color: Some([0.0, 1.0, 0.0, 1.0]),
                texcoords: [Some([1.0, 0.0]), None, None],
                texcoord0_w: 1.0,
                quaternion: None,
                view: None,
            },
            PicaResolvedVertex {
                position: [0.0, 4.0, 0.0, 4.0],
                color: Some([0.0, 0.0, 1.0, 1.0]),
                texcoords: [Some([0.0, 1.0]), None, None],
                texcoord0_w: 1.0,
                quaternion: None,
                view: None,
            },
        ];
        let output = pipeline
            .shade_resolved_triangle_sample(
                &GpuPhysicalMemory::new(),
                vertices,
                [0.25, 0.5, 0.25],
                [1.0; 4],
                [[0.0; 2]; 3],
                [false; 3],
            )
            .unwrap();
        assert!((output[0] - 4.0 / 9.0).abs() < 1.0e-6);
        assert!((output[1] - 4.0 / 9.0).abs() < 1.0e-6);
        assert!((output[2] - 1.0 / 9.0).abs() < 1.0e-6);
    }

    #[test]
    fn shaded_draw_output_map_flows_into_perspective_fragment_interpolation() {
        let output_map = PicaVertexOutputMap::from_registers([
            0x0302_0100,
            0x1F1F_1F1F,
            0x0B0A_0908,
            0x1F1F_1F1F,
            0x1F1F_1F1F,
            0x1F1F_1F1F,
            0x1F1F_1F1F,
        ])
        .unwrap();
        let make_vertex = |source_index: u32, position: [f32; 4], color: [f32; 4], uv: [f32; 2]| {
            let mut outputs = [[0.0; 4]; super::super::SHADER_OUTPUT_REGISTERS];
            outputs[0] = position;
            outputs[2] = color;
            outputs[3][0] = uv[0];
            outputs[3][1] = uv[1];
            PicaShadedVertex {
                source_index,
                outputs,
            }
        };
        let shaded = PicaShadedDraw {
            vertices: vec![
                make_vertex(4, [-1.0, -1.0, 0.0, 1.0], [1.0, 0.0, 0.0, 1.0], [0.0, 0.0]),
                make_vertex(7, [2.0, -2.0, 0.0, 2.0], [0.0, 1.0, 0.0, 1.0], [1.0, 0.0]),
                make_vertex(9, [0.0, 4.0, 0.0, 4.0], [0.0, 0.0, 1.0, 1.0], [0.0, 1.0]),
            ],
            triangles: vec![[0, 1, 2]],
            executed_instructions: 42,
        };
        let draw =
            PicaFragmentDraw::from_shaded_draw(&shaded, &output_map, [1.0; 4], [[0.0; 2]; 3])
                .unwrap();
        assert_eq!(draw.source_indices(), &[4, 7, 9]);
        assert_eq!(draw.executed_instructions(), 42);

        let mut pica = Pica200::new();
        configure_tev(&mut pica, PicaTevSource::PrimaryColor);
        let pipeline = pica.fragment_pipeline().unwrap();
        let output = pipeline
            .shade_draw_triangle_sample(
                &GpuPhysicalMemory::new(),
                &draw,
                0,
                [0.25, 0.5, 0.25],
                [false; 3],
            )
            .unwrap();
        assert!((output[0] - 4.0 / 9.0).abs() < 1.0e-6);
        assert!((output[1] - 4.0 / 9.0).abs() < 1.0e-6);
        assert!((output[2] - 1.0 / 9.0).abs() < 1.0e-6);
    }

    #[test]
    fn pica_vertex_color_is_absolute_and_saturated_before_interpolation() {
        let resolved = PicaResolvedVertex {
            position: [0.0, 0.0, 0.0, 1.0],
            color: Some([-1.5, 0.25, -0.0, f32::NAN]),
            texcoords: [None; 3],
            texcoord0_w: 1.0,
            quaternion: None,
            view: None,
        };
        let vertex =
            PicaFragmentVertex::from_resolved(&resolved, [0.1, 0.2, 0.3, 0.4], [[0.0; 2]; 3]);
        assert_eq!(vertex.primary_color, [1.0, 0.25, 0.0, 1.0]);
    }

    #[test]
    fn missing_pica_vertex_color_keeps_the_frontend_default() {
        let resolved = PicaResolvedVertex {
            position: [0.0, 0.0, 0.0, 1.0],
            color: None,
            texcoords: [None; 3],
            texcoord0_w: 1.0,
            quaternion: None,
            view: None,
        };
        let fallback = [0.1, 0.2, 0.3, 0.4];
        let vertex = PicaFragmentVertex::from_resolved(&resolved, fallback, [[0.0; 2]; 3]);
        assert_eq!(vertex.primary_color, fallback);
    }

    #[test]
    fn rejects_invalid_perspective_coordinates_before_texture_fetch() {
        let pipeline = Pica200::new().fragment_pipeline().unwrap();
        let vertex = PicaFragmentVertex {
            clip_position: [0.0, 0.0, 0.0, 0.0],
            primary_color: [1.0; 4],
            fragment_primary_color: [1.0; 4],
            fragment_secondary_color: [0.0; 4],
            texture_coordinates: [[0.0; 2]; 3],
            texcoord0_w: 1.0,
            quaternion: [0.0, 0.0, 0.0, 1.0],
            view: [0.0, 0.0, 1.0],
        };
        assert_eq!(
            pipeline.shade_triangle_sample(
                &GpuPhysicalMemory::new(),
                [vertex; 3],
                [1.0, 0.0, 0.0],
                [false; 3],
            ),
            Err(PicaFragmentSampleError::Interpolation(
                PicaFragmentInterpolationError::InvalidClipW { vertex: 0 }
            ))
        );
    }

    #[test]
    fn cube_map_lod_derivatives_use_projected_current_face_coordinates() {
        let mut current = PicaFragmentVaryings::default();
        current.texture_coordinates[0] = [0.2, 0.1];
        current.texcoord0_w = 1.0;
        let (face, _, _) = cube_face_coordinates(0.2, 0.1, 1.0).unwrap();

        let base = texture_lod_coordinates(&current, 0, 0, false, true, Some(face)).unwrap();
        let mut neighbour = current;
        neighbour.texcoord0_w = 0.5;
        let dx = texture_lod_coordinates(&neighbour, 0, 0, false, true, Some(face)).unwrap();

        // Raw u/v stay unchanged, but the +Z face UV changes because W
        // participates in the major-axis projection used by cube sampling.
        assert_eq!(
            current.texture_coordinates[0],
            neighbour.texture_coordinates[0]
        );
        assert!((base[0] - 0.6).abs() < 1.0e-6);
        assert!((base[1] - 0.45).abs() < 1.0e-6);
        assert!((dx[0] - 0.7).abs() < 1.0e-6);
        assert!((dx[1] - 0.4).abs() < 1.0e-6);

        let unprojected = texture_lod_coordinates(&neighbour, 0, 0, false, false, None).unwrap();
        assert_eq!(unprojected, current.texture_coordinates[0]);
        assert_ne!(dx, unprojected);
    }

    #[test]
    fn cube_map_lod_keeps_current_face_chart_when_neighbor_crosses_edge() {
        let mut current = PicaFragmentVaryings::default();
        current.texture_coordinates[0] = [1.0, 0.0];
        current.texcoord0_w = 0.99;

        let face = texture_lod_cube_face(&current, 0).unwrap();
        assert_eq!(face, PicaCubeFace::PositiveX);

        let mut neighbour = current;
        neighbour.texcoord0_w = 1.01;
        // The adjacent sample selects +Z dynamically, but the derivative for
        // the current +X fragment must remain in the +X face coordinate chart.
        assert_eq!(
            texture_lod_cube_face(&neighbour, 0),
            Some(PicaCubeFace::PositiveZ)
        );

        let current_uv = texture_lod_coordinates(&current, 0, 0, false, true, Some(face)).unwrap();
        let projected_neighbour_uv =
            texture_lod_coordinates(&neighbour, 0, 0, false, true, Some(face)).unwrap();
        let projected_step = ((projected_neighbour_uv[0] - current_uv[0]) * 8.0)
            .hypot((projected_neighbour_uv[1] - current_uv[1]) * 8.0);
        assert!(
            projected_step < 1.0,
            "fixed-face derivative should remain sub-texel, got {projected_step}"
        );

        let neighbour_face = texture_lod_cube_face(&neighbour, 0).unwrap();
        let independently_projected =
            texture_lod_coordinates(&neighbour, 0, 0, false, true, Some(neighbour_face)).unwrap();
        let face_switch_step = ((independently_projected[0] - current_uv[0]) * 8.0)
            .hypot((independently_projected[1] - current_uv[1]) * 8.0);
        assert!(
            face_switch_step > 7.0,
            "independent face selection would create the regression, got {face_switch_step}"
        );
    }

    #[test]
    fn cubemap_lod_derivatives_use_texcoord0_w_to_select_face_mip() {
        const FACE_STRIDE: u32 = 80;
        let mut memory = GpuPhysicalMemory::new();
        let mut faces = [0u32; 6];
        for (index, address) in faces.iter_mut().enumerate() {
            let base = VRAM_BASE + index as u32 * FACE_STRIDE;
            *address = base;
            memory.write(base, &vec![10 + index as u8; 64]).unwrap();
            memory
                .write(base + 64, &vec![200 + index as u8; 16])
                .unwrap();
        }

        let sample = |w0: f32, w1: f32, w2: f32| {
            let mut pica = Pica200::new();
            pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
            pica.write_register(0x082, (8 << 16) | 8).unwrap();
            pica.write_register(0x083, 1 << 28).unwrap();
            pica.write_register(0x084, 1 << 16).unwrap();
            pica.write_register(0x085, faces[0] >> 3).unwrap();
            for (index, address) in faces.iter().enumerate().skip(1) {
                pica.write_register(0x085 + index as u16, address >> 3)
                    .unwrap();
            }
            pica.write_register(0x08E, 7).unwrap();
            configure_tev(&mut pica, PicaTevSource::Texture0);
            let pipeline = pica.fragment_pipeline().unwrap();

            let vertex = |w| PicaFragmentVertex {
                clip_position: [0.0, 0.0, 0.0, 1.0],
                primary_color: [1.0; 4],
                fragment_primary_color: [1.0; 4],
                fragment_secondary_color: [0.0; 4],
                texture_coordinates: [[0.3, 0.3]; 3],
                texcoord0_w: w,
                quaternion: [0.0, 0.0, 0.0, 1.0],
                view: [0.0, 0.0, 1.0],
            };
            pipeline
                .shade_triangle_sample_with_derivatives(
                    &memory,
                    [vertex(w0), vertex(w1), vertex(w2)],
                    [0.875, 0.125, 0.0],
                    [0.75, 0.25, 0.0],
                    [0.875, 0.125, 0.0],
                    [false; 3],
                )
                .unwrap()
        };

        // With constant W, the raw u/v coordinates have no gradient: level 0
        // remains selected. The +Z face is index 4 in PICA face order.
        let unprojected = sample(0.31, 0.31, 0.31);
        assert!((unprojected[0] - 14.0 / 255.0).abs() < 1.0e-6);

        // W changes from 0.31 to 0.43 over one pixel while u/v stay fixed.
        // The fixed +Z projection produces >1 texel of gradient and selects
        // the 4x4 mip level on that face.
        let projected = sample(0.19, 1.15, 0.19);
        assert!((projected[0] - 204.0 / 255.0).abs() < 1.0e-6);
    }

    #[test]
    fn rejects_enabled_procedural_unit_with_invalid_zero_width() {
        let mut pica = Pica200::new();
        pica.write_register(REG_TEXUNIT_CONFIG, 1 << 10).unwrap();
        assert_eq!(
            pica.fragment_pipeline(),
            Err(PicaFragmentPipelineError::ProceduralTexture(
                PicaProceduralTextureError::InvalidTextureWidth(0)
            ))
        );
    }

    #[test]
    fn rejects_non_finite_fragment_colors() {
        let pica = Pica200::new();
        let pipeline = pica.fragment_pipeline().unwrap();
        let varyings = PicaFragmentVaryings {
            primary_color: [f32::NAN, 1.0, 1.0, 1.0],
            ..PicaFragmentVaryings::default()
        };
        assert_eq!(
            pipeline.shade_fragment(&GpuPhysicalMemory::new(), &varyings),
            Err(PicaFragmentPipelineError::NonFiniteColor {
                attribute: "primary color",
                channel: 0,
            })
        );
    }
    #[test]
    fn enabled_lighting_feeds_the_fragment_primary_color_into_tev() {
        let mut pica = Pica200::new();
        configure_tev(&mut pica, PicaTevSource::FragmentPrimaryColor);
        // Unlit: the default fragment primary color is white.
        let unlit = pica.fragment_pipeline().unwrap();
        let vertex = |position: [f32; 4]| PicaFragmentVertex {
            clip_position: position,
            primary_color: [0.0; 4],
            fragment_primary_color: [1.0; 4],
            fragment_secondary_color: [0.0; 4],
            texture_coordinates: [[0.0; 2]; 3],
            texcoord0_w: 1.0,
            quaternion: [0.0, 0.0, 0.0, 1.0],
            view: [0.0, 0.0, 1.0],
        };
        let triangle = [
            vertex([-1.0, -1.0, 0.0, 1.0]),
            vertex([1.0, -1.0, 0.0, 1.0]),
            vertex([0.0, 1.0, 0.0, 1.0]),
        ];
        let memory = GpuPhysicalMemory::new();
        let white = unlit
            .shade_triangle_sample(&memory, triangle, [0.3, 0.3, 0.4], [false; 3])
            .unwrap();
        assert_eq!(white, [1.0; 4]);

        // Lit with one light whose only contribution is the scene ambient.
        pica.write_register(0x08F, 1).unwrap();
        pica.write_register(0x1C0, 255 << 20).unwrap();
        pica.write_register(0x1C4, 0xFF00_FF00).unwrap();
        pica.write_register(0x1D9, 0).unwrap();
        let lit = pica.fragment_pipeline().unwrap();
        let red = lit
            .shade_triangle_sample(&memory, triangle, [0.3, 0.3, 0.4], [false; 3])
            .unwrap();
        assert_eq!(red, [1.0, 0.0, 0.0, 1.0]);

        // An invalid LUT configuration is surfaced instead of being ignored.
        pica.write_register(0x1C3, 7 << 4).unwrap();
        assert!(matches!(
            pica.fragment_pipeline(),
            Err(PicaFragmentPipelineError::Lighting(_))
        ));
    }
}
