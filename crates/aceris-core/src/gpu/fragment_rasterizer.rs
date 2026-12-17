//! Independent PICA200 software fragment rasterizer.
//!
//! This path consumes the guest vertex-shader draw and output-map results,
//! clips varyings in the PICA clip volume, rasterizes pixel centers with a
//! top-left rule, and shades perspective-correct color/texture varyings.
//! Covered samples pass through texture sampling, TEV, linear/LUT fog, alpha,
//! depth/stencil tests and operations, blending/logic ops, and channel masks;
//! color and depth/stencil results are written through the PICA surface codecs.
//!
//! It remains separate from the generic GeometryPipeline and SoftwareRasterizer.
//! Multisample coverage, exact hardware fixed-point/rounding behavior and
//! independent validation against a physical PICA200 remain outstanding.

use super::texture::PicaTextureCache;
use super::{
    DepthFunction, GpuPhysicalMemory, Matrix4, PicaColorBufferFormat, PicaCullMode,
    PicaDepthBufferConfig, PicaDepthBufferError, PicaDepthBufferFormat, PicaDepthMap,
    PicaDepthMode, PicaFragmentDraw, PicaFragmentDrawError, PicaFragmentPipeline,
    PicaFragmentSampleError, PicaFragmentVertex, PicaRenderTargetConfig, PicaRenderTargetError,
    PicaRenderTargetWriteReport, PicaScissorMode, PicaScissorState, PicaShadedDraw,
    PicaVertexOutputMap, SoftwareRasterizer, Viewport,
};

// Azahar biases the PICA W clipping equation by +1.0e-5, then applies
// its shared -1.0e-8 inside tolerance. This is not a strict w >= 1.0e-5 test.
const PICA_CLIP_W_BIAS: f32 = 1.0e-5;
const PICA_CLIP_PLANE_EPSILON: f32 = 1.0e-8;
// Aceris keeps a separate defensive guard before the perspective divide.
const PERSPECTIVE_DIVIDE_W_EPSILON: f32 = 1.0e-6;
const MAX_CLIPPED_VERTICES: usize = 11;
/// PICA window coordinates use unsigned 10-bit arithmetic after viewport conversion.
const PICA_WINDOW_WRAP: f32 = 1024.0;
const PICA_WINDOW_WRAP_INTEGER: i64 = 1024;

/// PICA200 homogeneous clip planes.
///
/// PICA200 uses X/Y in [-W, W] and Z in [-W, 0]. This differs from the
/// conventional OpenGL -W..W depth range used by the generic geometry helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PicaClipPlane {
    Left,
    Right,
    Bottom,
    Top,
    Near,
    Far,
    PositiveW,
}

impl PicaClipPlane {
    // Match Azahar's clipping_edges order. Reordering planes can change f32
    // rounding at intersections where a polygon crosses multiple clip planes.
    const ALL: [Self; 7] = [
        Self::Right,
        Self::Left,
        Self::Top,
        Self::Bottom,
        Self::Far,
        Self::Near,
        Self::PositiveW,
    ];

    fn distance(self, position: [f32; 4]) -> f32 {
        let [x, y, z, w] = position;
        match self {
            Self::Left => x + w,
            Self::Right => w - x,
            Self::Bottom => y + w,
            Self::Top => w - y,
            Self::Near => z + w,
            Self::Far => -z,
            Self::PositiveW => w + PICA_CLIP_W_BIAS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ClipVertex {
    varying: PicaFragmentVertex,
}

impl ClipVertex {
    fn interpolate(self, other: Self, amount: f32) -> Self {
        let interpolate4 = |a: [f32; 4], b: [f32; 4]| {
            std::array::from_fn(|lane| a[lane] + (b[lane] - a[lane]) * amount)
        };
        let interpolate2 = |a: [f32; 2], b: [f32; 2]| {
            std::array::from_fn(|lane| a[lane] + (b[lane] - a[lane]) * amount)
        };
        Self {
            varying: PicaFragmentVertex {
                clip_position: interpolate4(
                    self.varying.clip_position,
                    other.varying.clip_position,
                ),
                primary_color: interpolate4(
                    self.varying.primary_color,
                    other.varying.primary_color,
                ),
                fragment_primary_color: interpolate4(
                    self.varying.fragment_primary_color,
                    other.varying.fragment_primary_color,
                ),
                fragment_secondary_color: interpolate4(
                    self.varying.fragment_secondary_color,
                    other.varying.fragment_secondary_color,
                ),
                texture_coordinates: std::array::from_fn(|index| {
                    interpolate2(
                        self.varying.texture_coordinates[index],
                        other.varying.texture_coordinates[index],
                    )
                }),
                texcoord0_w: self.varying.texcoord0_w
                    + (other.varying.texcoord0_w - self.varying.texcoord0_w) * amount,
                quaternion: interpolate4(self.varying.quaternion, other.varying.quaternion),
                view: std::array::from_fn(|lane| {
                    self.varying.view[lane]
                        + (other.varying.view[lane] - self.varying.view[lane]) * amount
                }),
            },
        }
    }
}

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_clipper.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-16
// Aceris changes: re-express FlipQuaternionIfOpposite using f32 arrays before clipping starts.
// See docs/AZAHAR_PROVENANCE.md for details.
fn align_quaternion_to_hemisphere(reference: [f32; 4], mut quaternion: [f32; 4]) -> [f32; 4] {
    let dot = reference
        .iter()
        .zip(quaternion)
        .map(|(left, right)| left * right)
        .sum::<f32>();
    if dot < 0.0 {
        quaternion
            .iter_mut()
            .for_each(|component| *component = -*component);
    }
    quaternion
}

fn align_triangle_quaternion_hemispheres(vertices: &mut [ClipVertex; 3]) {
    let reference = vertices[0].varying.quaternion;
    for vertex in &mut vertices[1..] {
        vertex.varying.quaternion =
            align_quaternion_to_hemisphere(reference, vertex.varying.quaternion);
    }
}

/// Screen-space vertex retaining clip-space W for perspective interpolation.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScreenVertex {
    varying: PicaFragmentVertex,
    x: f32,
    y: f32,
    depth: f32,
    reciprocal_w: f32,
}

/// Default attributes used when the guest vertex output map omits an output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicaFragmentVertexDefaults {
    pub primary_color: [f32; 4],
    pub texture_coordinates: [[f32; 2]; 3],
}

impl Default for PicaFragmentVertexDefaults {
    fn default() -> Self {
        Self {
            primary_color: [1.0; 4],
            texture_coordinates: [[0.0; 2]; 3],
        }
    }
}

/// Configuration for one independent PICA fragment-rasterizer invocation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicaFragmentRasterState {
    /// Additional transform applied to vertex-shader clip positions.
    /// Use identity when the guest vertex shader already outputs final clip
    /// coordinates.
    pub transform: Matrix4,
    pub viewport: Viewport,
    pub depth_function: DepthFunction,
    /// Independent R, G, B and alpha write enables after fragment output.
    pub color_write_mask: [bool; 4],
    /// Depth writes require the guest's depth/color mask and depth-write access.
    pub depth_write_enabled: bool,
    /// Whether guest permission allows physical stencil updates.
    pub stencil_write_enabled: bool,
    /// Precision used by the physical depth target, if one is configured.
    pub depth_format: Option<PicaDepthBufferFormat>,
    /// Guest PICA depth-map scale/offset and Z/W-buffer selection.
    pub depth_map: Option<PicaDepthMap>,
    /// Optional guest-defined PICA clip plane, in homogeneous clip coordinates.
    pub pica_clip_plane: Option<[f32; 4]>,
    /// LOD classification supplied by the caller until screen derivatives are
    /// calculated by the rasterizer itself.
    pub minifying: [bool; 3],
    /// Face culling by triangle winding in PICA window space (Y up).
    pub cull_mode: PicaCullMode,
    /// GPUREG_FRAMEBUFFER_DIM bit 24 mirrors the guest viewport/scissor on Y.
    pub flip_viewport: bool,
    /// Scissor rectangle in PICA window coordinates (origin bottom-left).
    pub scissor: PicaScissorState,
}

impl PicaFragmentRasterState {
    pub fn new(transform: Matrix4, viewport: Viewport) -> Self {
        Self {
            transform,
            viewport,
            depth_function: DepthFunction::Less,
            color_write_mask: [true; 4],
            depth_write_enabled: true,
            stencil_write_enabled: false,
            depth_format: None,
            depth_map: None,
            pica_clip_plane: None,
            minifying: [false; 3],
            cull_mode: PicaCullMode::KeepAll,
            flip_viewport: false,
            scissor: PicaScissorState::default(),
        }
    }
}

/// Summary of the independent PICA fragment rasterization path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicaFragmentRasterReport {
    pub input_triangles: u64,
    pub clipped_triangles: u64,
    pub covered_pixels: u64,
    pub alpha_rejected_pixels: u64,
    pub depth_rejected_pixels: u64,
    pub stencil_rejected_pixels: u64,
    pub shaded_pixels: u64,
    pub executed_instructions: u64,
}

/// Independent RGBA8/depth software buffers for PICA fragment shading.
#[derive(Clone, Debug)]
pub struct PicaFragmentRasterizer {
    width: usize,
    height: usize,
    color: Vec<u8>,
    depth: Vec<f32>,
    stencil: Vec<u8>,
    stencil_dirty: bool,
    /// Storage format of the render target; written pixels are quantized to it.
    format: PicaColorBufferFormat,
}

impl PicaFragmentRasterizer {
    /// Starts from the guest render target's current color contents.
    ///
    /// This preserves destination pixels for blend and logic operations.
    pub fn from_render_target(
        target: PicaRenderTargetConfig,
        memory: &GpuPhysicalMemory,
        clear_depth: f32,
    ) -> Result<Self, PicaFragmentRasterError> {
        if !clear_depth.is_finite() || !(0.0..=1.0).contains(&clear_depth) {
            return Err(PicaFragmentRasterError::InvalidClearDepth { depth: clear_depth });
        }
        let width = usize::try_from(target.width)
            .map_err(|_| PicaFragmentRasterError::InvalidDimensions)?;
        let height = usize::try_from(target.height)
            .map_err(|_| PicaFragmentRasterError::InvalidDimensions)?;
        let pixel_count = width
            .checked_mul(height)
            .ok_or(PicaFragmentRasterError::InvalidDimensions)?;
        let color_len = pixel_count
            .checked_mul(4)
            .ok_or(PicaFragmentRasterError::InvalidDimensions)?;
        let color = target
            .read_rgba8(memory)
            .map_err(PicaFragmentRasterError::RenderTarget)?;
        if color.len() != color_len {
            return Err(PicaFragmentRasterError::InvalidDimensions);
        }
        let mut depth = Vec::new();
        depth
            .try_reserve_exact(pixel_count)
            .map_err(|_| PicaFragmentRasterError::AllocationFailed)?;
        depth.resize(pixel_count, clear_depth);
        let mut stencil = Vec::new();
        stencil
            .try_reserve_exact(pixel_count)
            .map_err(|_| PicaFragmentRasterError::AllocationFailed)?;
        stencil.resize(pixel_count, 0);

        Ok(Self {
            width,
            height,
            color,
            depth,
            stencil,
            stencil_dirty: false,
            format: target.format,
        })
    }

    /// Loads guest depth values from a separately addressed PICA depth surface.
    ///
    /// The viewport/rasterizer uses top-left screen coordinates; the depth
    /// plane follows the same logical row order as the PICA color target.
    pub fn load_depth_buffer(
        &mut self,
        config: PicaDepthBufferConfig,
        memory: &GpuPhysicalMemory,
        clear_depth: f32,
    ) -> Result<(), PicaFragmentRasterError> {
        if usize::try_from(config.width).ok() != Some(self.width)
            || usize::try_from(config.height).ok() != Some(self.height)
        {
            return Err(PicaFragmentRasterError::InvalidDimensions);
        }
        self.depth = config
            .read_depth_values(memory, clear_depth)
            .map_err(PicaFragmentRasterError::DepthBuffer)?;
        let stencil_count = self.width * self.height;
        self.stencil = config
            .read_stencil_values(memory)
            .map_err(PicaFragmentRasterError::DepthBuffer)?
            .unwrap_or_else(|| vec![0; stencil_count]);
        self.stencil_dirty = false;
        Ok(())
    }

    /// Publishes the current depth plane into the guest's physical depth target.
    pub fn write_depth_buffer(
        &mut self,
        config: PicaDepthBufferConfig,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<u64, PicaFragmentRasterError> {
        if usize::try_from(config.width).ok() != Some(self.width)
            || usize::try_from(config.height).ok() != Some(self.height)
        {
            return Err(PicaFragmentRasterError::InvalidDimensions);
        }
        let depth_bytes = config
            .write_depth_values(&self.depth, memory)
            .map_err(PicaFragmentRasterError::DepthBuffer)?;
        let stencil_bytes = if config.format == PicaDepthBufferFormat::D24S8 && self.stencil_dirty {
            let bytes = config
                .write_stencil_values(&self.stencil, memory)
                .map_err(PicaFragmentRasterError::DepthBuffer)?;
            self.stencil_dirty = false;
            bytes
        } else {
            0
        };
        Ok(depth_bytes.saturating_add(stencil_bytes))
    }

    pub fn stencil_buffer(&self) -> &[u8] {
        &self.stencil
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    pub fn color_buffer(&self) -> &[u8] {
        &self.color
    }

    pub fn depth_buffer(&self) -> &[f32] {
        &self.depth
    }

    pub fn color_at(&self, x: usize, y: usize) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = (y * self.width + x) * 4;
        Some([
            self.color[offset],
            self.color[offset + 1],
            self.color[offset + 2],
            self.color[offset + 3],
        ])
    }

    pub fn clear(&mut self, color: [u8; 4], depth: f32) -> Result<(), PicaFragmentRasterError> {
        if !depth.is_finite() || !(0.0..=1.0).contains(&depth) {
            return Err(PicaFragmentRasterError::InvalidClearDepth { depth });
        }
        for pixel in self.color.chunks_exact_mut(4) {
            pixel.copy_from_slice(&color);
        }
        self.depth.fill(depth);
        self.stencil.fill(0);
        self.stencil_dirty = true;
        Ok(())
    }

    /// Rasterizes all triangles produced by the existing vertex-shader draw.
    ///
    /// The input draw is already output-map-resolved. Each triangle is clipped
    /// with all interpolants attached, then each covered pixel is passed through
    /// texture fetch, the six TEV combiners and the configured blend/logic op.
    pub fn draw(
        &mut self,
        draw: &PicaFragmentDraw,
        pipeline: &PicaFragmentPipeline,
        memory: &GpuPhysicalMemory,
        state: PicaFragmentRasterState,
    ) -> Result<PicaFragmentRasterReport, PicaFragmentRasterError> {
        let mut texture_cache = PicaTextureCache::default();
        self.draw_with_texture_cache(draw, pipeline, memory, state, &mut texture_cache)
    }

    pub(crate) fn draw_with_texture_cache(
        &mut self,
        draw: &PicaFragmentDraw,
        pipeline: &PicaFragmentPipeline,
        memory: &GpuPhysicalMemory,
        state: PicaFragmentRasterState,
        texture_cache: &mut PicaTextureCache,
    ) -> Result<PicaFragmentRasterReport, PicaFragmentRasterError> {
        validate_state(state)?;
        let mut report = PicaFragmentRasterReport::default();

        for (triangle_index, triangle) in draw.triangles().iter().enumerate() {
            report.input_triangles = report.input_triangles.saturating_add(1);
            let vertices = draw.vertices();
            let indices = *triangle;
            let mut clip_vertices = [
                ClipVertex {
                    varying: *vertices.get(indices[0]).ok_or(
                        PicaFragmentRasterError::InvalidTriangleVertex {
                            triangle: triangle_index,
                            vertex: indices[0],
                            vertex_count: vertices.len(),
                        },
                    )?,
                },
                ClipVertex {
                    varying: *vertices.get(indices[1]).ok_or(
                        PicaFragmentRasterError::InvalidTriangleVertex {
                            triangle: triangle_index,
                            vertex: indices[1],
                            vertex_count: vertices.len(),
                        },
                    )?,
                },
                ClipVertex {
                    varying: *vertices.get(indices[2]).ok_or(
                        PicaFragmentRasterError::InvalidTriangleVertex {
                            triangle: triangle_index,
                            vertex: indices[2],
                            vertex_count: vertices.len(),
                        },
                    )?,
                },
            ];

            // Keep sign-equivalent normal quaternions in one hemisphere before
            // any clip edge interpolates the per-vertex lighting attributes.
            align_triangle_quaternion_hemispheres(&mut clip_vertices);

            for (vertex_index, vertex) in clip_vertices.iter_mut().enumerate() {
                vertex.varying.clip_position =
                    transform_position(state.transform, vertex.varying.clip_position);
                validate_clip_vertex(vertex.varying, vertex_index)?;
            }

            let mut polygon = clip_vertices.to_vec();
            for plane in PicaClipPlane::ALL {
                polygon = clip_polygon(polygon, plane)?;
                if polygon.len() < 3 {
                    break;
                }
            }
            if polygon.len() < 3 {
                continue;
            }

            if let Some(coefficients) = state.pica_clip_plane {
                polygon = clip_pica_plane(polygon, coefficients)?;
                if polygon.len() < 3 {
                    continue;
                }
            }

            let first = polygon[0];
            for index in 1..polygon.len() - 1 {
                let triangle = [first, polygon[index], polygon[index + 1]];
                let screen = triangle
                    .map(|vertex| {
                        to_screen(vertex, state.viewport, state.depth_map, state.flip_viewport)
                    })
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?;
                report.clipped_triangles = report.clipped_triangles.saturating_add(1);
                self.rasterize_triangle(
                    [screen[0], screen[1], screen[2]],
                    pipeline,
                    memory,
                    texture_cache,
                    state,
                    &mut report,
                )?;
            }
        }

        Ok(report)
    }

    /// Resolves a completed guest vertex-shader draw and rasterizes it.
    ///
    /// This convenience path consumes the existing DRAWARRAYS/DRAWELEMENTS
    /// output without changing its vertex-fetch or shader-execution modules.
    pub fn draw_shaded(
        &mut self,
        shaded: &PicaShadedDraw,
        output_map: &PicaVertexOutputMap,
        defaults: PicaFragmentVertexDefaults,
        pipeline: &PicaFragmentPipeline,
        memory: &GpuPhysicalMemory,
        state: PicaFragmentRasterState,
    ) -> Result<PicaFragmentRasterReport, PicaFragmentRasterError> {
        let mut texture_cache = PicaTextureCache::default();
        self.draw_shaded_with_texture_cache(
            shaded,
            output_map,
            defaults,
            pipeline,
            memory,
            state,
            &mut texture_cache,
        )
    }

    pub(crate) fn draw_shaded_with_texture_cache(
        &mut self,
        shaded: &PicaShadedDraw,
        output_map: &PicaVertexOutputMap,
        defaults: PicaFragmentVertexDefaults,
        pipeline: &PicaFragmentPipeline,
        memory: &GpuPhysicalMemory,
        state: PicaFragmentRasterState,
        texture_cache: &mut PicaTextureCache,
    ) -> Result<PicaFragmentRasterReport, PicaFragmentRasterError> {
        let draw = PicaFragmentDraw::from_shaded_draw(
            shaded,
            output_map,
            defaults.primary_color,
            defaults.texture_coordinates,
        )
        .map_err(PicaFragmentRasterError::Draw)?;
        let mut report =
            self.draw_with_texture_cache(&draw, pipeline, memory, state, texture_cache)?;
        report.executed_instructions = shaded.executed_instructions;
        Ok(report)
    }

    /// Encodes and writes the final color buffer through the existing PICA
    /// render-target Morton codec. Depth remains in this software instance.
    pub fn write_render_target(
        &self,
        target: PicaRenderTargetConfig,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<PicaRenderTargetWriteReport, PicaFragmentRasterError> {
        if usize::try_from(target.width).ok() != Some(self.width)
            || usize::try_from(target.height).ok() != Some(self.height)
        {
            return Err(PicaFragmentRasterError::InvalidDimensions);
        }
        let mut rasterizer = SoftwareRasterizer::new(self.width, self.height)
            .map_err(PicaFragmentRasterError::Rasterizer)?;
        rasterizer
            .load_color_rgba8(&self.color)
            .map_err(PicaFragmentRasterError::Rasterizer)?;
        target
            .write_rasterizer(&rasterizer, memory)
            .map_err(PicaFragmentRasterError::RenderTarget)
    }

    fn rasterize_triangle(
        &mut self,
        mut vertices: [ScreenVertex; 3],
        pipeline: &PicaFragmentPipeline,
        memory: &GpuPhysicalMemory,
        texture_cache: &mut PicaTextureCache,
        state: PicaFragmentRasterState,
        report: &mut PicaFragmentRasterReport,
    ) -> Result<(), PicaFragmentRasterError> {
        if vertices
            .iter()
            .any(|vertex| !vertex.x.is_finite() || !vertex.y.is_finite())
        {
            return Err(PicaFragmentRasterError::InvalidScreenTriangle);
        }
        // PICA converts viewport coordinates to unsigned 12.4 before triangle
        // winding and culling. Use the same integer orientation as coverage.
        let winding_area = pica_triangle_signed_area(vertices);
        if winding_area == 0 {
            return Ok(());
        }
        if pica_face_is_culled(winding_area, state.cull_mode, state.flip_viewport) {
            return Ok(());
        }
        if winding_area < 0 {
            vertices.swap(1, 2);
        }

        // The PICA vertex-to-viewport stage first saturates to unsigned 12.4,
        // then wraps the local viewport coordinates at 1024. The 10-bit corner
        // is deliberately not added here: hardware applies it to each fragment.
        let Some(_wrapped_area) =
            wrap_pica_viewport_triangle(&mut vertices, state.viewport.height, state.flip_viewport)
        else {
            return Ok(());
        };

        // DERIVED FROM AZAHAR START
        // The upstream software rasterizer evaluates PICA triangle coverage
        // in unsigned 12.4 coordinates. Keep the integer area for exact edge
        // decisions; convert to f64 only for perspective interpolation below.
        let subpixel_vertices = vertices.map(pica_subpixel_position);
        let area = pica_subpixel_edge_area(
            subpixel_vertices[0],
            subpixel_vertices[1],
            subpixel_vertices[2],
        );
        // DERIVED FROM AZAHAR END
        if area <= 0 {
            return Ok(());
        }
        let area_f64 = area as f64;
        // Barycentric changes for a one-pixel screen step are constant across
        // the triangle. Precompute them once, in the same 12.4 domain as area.
        let barycentric_step_x = pica_subpixel_barycentric_step(subpixel_vertices, area, [1, 0]);
        let barycentric_step_y = pica_subpixel_barycentric_step(subpixel_vertices, area, [0, 1]);

        // Bounding boxes must use the same rounded 12.4 coordinates as
        // coverage. Using the pre-quantized f32 extents can skip a pixel whose
        // center became an edge after PICA's sixteenth-pixel rounding.
        let min_subpixel_x = subpixel_vertices
            .iter()
            .map(|position| position[0])
            .min()
            .unwrap();
        let max_subpixel_x = subpixel_vertices
            .iter()
            .map(|position| position[0])
            .max()
            .unwrap();
        let min_subpixel_y = subpixel_vertices
            .iter()
            .map(|position| position[1])
            .min()
            .unwrap();
        let max_subpixel_y = subpixel_vertices
            .iter()
            .map(|position| position[1])
            .max()
            .unwrap();

        let minimum_y = if state.flip_viewport {
            0
        } else {
            (f64::from(state.viewport.height) - PICA_WINDOW_WRAP as f64).ceil() as i64
        };
        let maximum_y = if state.flip_viewport {
            PICA_WINDOW_WRAP_INTEGER - 1
        } else {
            (f64::from(state.viewport.height) - 1.0).floor() as i64
        };
        let Some((x_start, x_end)) = pica_pixel_center_bounds(
            min_subpixel_x,
            max_subpixel_x,
            0,
            PICA_WINDOW_WRAP_INTEGER - 1,
        ) else {
            return Ok(());
        };
        let Some((y_start, y_end)) =
            pica_pixel_center_bounds(min_subpixel_y, max_subpixel_y, minimum_y, maximum_y)
        else {
            return Ok(());
        };

        // Aceris retains its existing top-left fill convention. The Azahar
        // software source documents a PSP-style edge bias but explicitly says
        // its equivalence to 3DS hardware is unconfirmed.
        let edge_top_left = [
            is_top_left_subpixel(subpixel_vertices[1], subpixel_vertices[2]),
            is_top_left_subpixel(subpixel_vertices[2], subpixel_vertices[0]),
            is_top_left_subpixel(subpixel_vertices[0], subpixel_vertices[1]),
        ];

        for y in y_start..=y_end {
            for x in x_start..=x_end {
                // DERIVED FROM AZAHAR
                // Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_rasterizer.cpp
                // Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
                // Upstream file license: GPL-3.0-or-later
                // Ported on: 2026-12-16
                // Aceris changes: preserve Aceris's top-left edge inclusion policy while using 12.4 pixel centers.
                // See docs/AZAHAR_PROVENANCE.md for details.
                // DERIVED FROM AZAHAR START
                // The rasterizer samples the pixel center (8 units into a
                // 16-unit 12.4 pixel) and evaluates signed integer edge areas.
                let sample = [x * 16 + 8, y * 16 + 8];
                let edges = [
                    pica_subpixel_edge_area(subpixel_vertices[1], subpixel_vertices[2], sample),
                    pica_subpixel_edge_area(subpixel_vertices[2], subpixel_vertices[0], sample),
                    pica_subpixel_edge_area(subpixel_vertices[0], subpixel_vertices[1], sample),
                ];
                // DERIVED FROM AZAHAR END
                if (0..3).any(|index| !inside_subpixel_edge(edges[index], edge_top_left[index])) {
                    continue;
                }

                // Add the unsigned 10-bit viewport corner after triangle coverage,
                // then apply the framebuffer bounds and scissor to the wrapped pixel.
                let Some((framebuffer_x, framebuffer_y)) = pica_framebuffer_pixel(
                    x,
                    y,
                    state.viewport,
                    self.width,
                    self.height,
                    state.flip_viewport,
                ) else {
                    continue;
                };
                if scissor_rejects(
                    state.scissor,
                    framebuffer_x,
                    framebuffer_y,
                    self.height,
                    state.flip_viewport,
                ) {
                    continue;
                }

                report.covered_pixels = report.covered_pixels.saturating_add(1);
                let weights = edges.map(|edge| edge as f64 / area_f64);
                let interpolated_depth = (0..3)
                    .map(|index| weights[index] * f64::from(vertices[index].depth))
                    .sum::<f64>() as f32;
                let fog_depth = match state.depth_map {
                    Some(map) => {
                        let scaled = interpolated_depth.mul_add(map.scale, map.offset);
                        match map.mode {
                            PicaDepthMode::ZBuffer => scaled,
                            PicaDepthMode::WBuffer => {
                                let reciprocal_w = (0..3)
                                    .map(|index| {
                                        weights[index] * f64::from(vertices[index].reciprocal_w)
                                    })
                                    .sum::<f64>()
                                    as f32;
                                scaled / reciprocal_w
                            }
                        }
                        .clamp(0.0, 1.0)
                    }
                    None => interpolated_depth.clamp(0.0, 1.0),
                };
                // Fog consumes the PICA depth-map result, before the physical
                // D16/D24 target applies its storage precision.
                let fragment_depth = state
                    .depth_format
                    .map(|format| format.quantize_depth(fog_depth))
                    .unwrap_or(fog_depth);

                let pixel_index = framebuffer_y * self.width + framebuffer_x;
                let varyings = [
                    vertices[0].varying,
                    vertices[1].varying,
                    vertices[2].varying,
                ];
                // Add the precomputed one-pixel barycentric steps to the
                // current weights. This matches neighbouring 12.4 pixel-center samples
                // without recalculating all three edge functions for each fragment.
                let weights_dx = std::array::from_fn(|index| {
                    (weights[index] + barycentric_step_x[index]) as f32
                });
                let weights_dy = std::array::from_fn(|index| {
                    (weights[index] + barycentric_step_y[index]) as f32
                });
                let mut shade_fragment = || {
                    pipeline
                        .shade_triangle_sample_with_derivatives_and_cache(
                            memory,
                            varyings,
                            weights.map(|weight| weight as f32),
                            weights_dx,
                            weights_dy,
                            state.minifying,
                            texture_cache,
                        )
                        .map(|color| pipeline.apply_fog(color, fog_depth))
                        .map_err(PicaFragmentRasterError::Fragment)
                };

                // Match Azahar's current GAS fallback: evaluate TEV and alpha test,
                // then emit a transparent pixel and return before shadow/depth/
                // blending operations. This keeps the draw alive without claiming
                // that the actual volumetric gas effect is emulated.
                if pipeline.gas_mode() {
                    let source = shade_fragment()?;
                    if pipeline.alpha_test_enabled()
                        && !pipeline
                            .alpha_test_passes(source)
                            .map_err(PicaFragmentRasterError::FragmentOutput)?
                    {
                        report.alpha_rejected_pixels =
                            report.alpha_rejected_pixels.saturating_add(1);
                        continue;
                    }

                    let color_offset = pixel_index * 4;
                    let mut transparent = [0u8; 4];
                    for (channel, enabled) in state.color_write_mask.iter().copied().enumerate() {
                        if !enabled {
                            transparent[channel] = self.color[color_offset + channel];
                        }
                    }
                    self.color[color_offset..color_offset + 4]
                        .copy_from_slice(&self.format.quantize(transparent));
                    report.shaded_pixels = report.shaded_pixels.saturating_add(1);
                    continue;
                }

                // Shadow fragment operation: TEV green is the shadow intensity
                // and the pixel is written in the shadow-map layout instead of
                // going through alpha/stencil/depth tests and blending.
                if let Some((constant_raw, linear_raw)) = pipeline.shadow_write() {
                    let source = shade_fragment()?;
                    let depth = (fog_depth * 16_777_215.0) as u32;
                    let stencil = (source[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let offset = pixel_index * 4;
                    let reference = (u32::from(self.color[offset + 3]) << 16)
                        | (u32::from(self.color[offset + 2]) << 8)
                        | u32::from(self.color[offset + 1]);
                    let reference_stencil = self.color[offset];
                    if depth < reference {
                        if stencil == 0 {
                            self.color[offset + 3] = (depth >> 16) as u8;
                            self.color[offset + 2] = (depth >> 8) as u8;
                            self.color[offset + 1] = depth as u8;
                        } else {
                            let constant = super::procedural_texture::decode_float16(constant_raw);
                            let linear = super::procedural_texture::decode_float16(linear_raw);
                            let ratio = depth as f32 / reference as f32;
                            let scaled = f32::from(stencil) / (constant + linear * ratio);
                            let attenuated = scaled.clamp(0.0, 255.0) as u8;
                            if attenuated < reference_stencil {
                                self.color[offset] = attenuated;
                            }
                        }
                    }
                    report.shaded_pixels = report.shaded_pixels.saturating_add(1);
                    continue;
                }

                // PICA alpha testing is evaluated after TEV and before depth.
                let source_before_depth = if pipeline.alpha_test_enabled() {
                    let source = shade_fragment()?;
                    if !pipeline
                        .alpha_test_passes(source)
                        .map_err(PicaFragmentRasterError::FragmentOutput)?
                    {
                        report.alpha_rejected_pixels =
                            report.alpha_rejected_pixels.saturating_add(1);
                        continue;
                    }
                    Some(source)
                } else {
                    None
                };

                let stencil_state = pipeline.stencil_state();
                let stored_stencil = self.stencil[pixel_index];
                if stencil_state.enabled && !stencil_state.test_passes(stored_stencil) {
                    if state.stencil_write_enabled {
                        let updated =
                            stencil_state.apply(stencil_state.stencil_fail, stored_stencil);
                        if updated != stored_stencil {
                            self.stencil[pixel_index] = updated;
                            self.stencil_dirty = true;
                        }
                    }
                    report.stencil_rejected_pixels =
                        report.stencil_rejected_pixels.saturating_add(1);
                    continue;
                }

                if !depth_passes(
                    state.depth_function,
                    fragment_depth,
                    self.depth[pixel_index],
                ) {
                    if stencil_state.enabled && state.stencil_write_enabled {
                        let updated = stencil_state.apply(stencil_state.depth_fail, stored_stencil);
                        if updated != stored_stencil {
                            self.stencil[pixel_index] = updated;
                            self.stencil_dirty = true;
                        }
                    }
                    report.depth_rejected_pixels = report.depth_rejected_pixels.saturating_add(1);
                    continue;
                }

                let source = match source_before_depth {
                    Some(source) => source,
                    None => shade_fragment()?,
                };
                let color_offset = pixel_index * 4;
                let destination = [
                    f32::from(self.color[color_offset]) / 255.0,
                    f32::from(self.color[color_offset + 1]) / 255.0,
                    f32::from(self.color[color_offset + 2]) / 255.0,
                    f32::from(self.color[color_offset + 3]) / 255.0,
                ];
                let output = pipeline
                    .apply_fragment_output(source, destination)
                    .map_err(PicaFragmentRasterError::FragmentOutput)?;
                if stencil_state.enabled && state.stencil_write_enabled {
                    let updated = stencil_state.apply(stencil_state.depth_pass, stored_stencil);
                    if updated != stored_stencil {
                        self.stencil[pixel_index] = updated;
                        self.stencil_dirty = true;
                    }
                }
                // Masked channels keep the stored pixel; the merged pixel is then
                // rounded to the target format, as a later blend reads it back.
                let mut merged = [0u8; 4];
                for (channel, enabled) in state.color_write_mask.iter().copied().enumerate() {
                    merged[channel] = if enabled {
                        output[channel]
                    } else {
                        self.color[color_offset + channel]
                    };
                }
                self.color[color_offset..color_offset + 4]
                    .copy_from_slice(&self.format.quantize(merged));
                if state.depth_write_enabled {
                    self.depth[pixel_index] = fragment_depth;
                }
                report.shaded_pixels = report.shaded_pixels.saturating_add(1);
            }
        }

        Ok(())
    }
}

fn validate_state(state: PicaFragmentRasterState) -> Result<(), PicaFragmentRasterError> {
    let elements = state.transform.elements();
    if elements.iter().any(|value| !value.is_finite()) {
        return Err(PicaFragmentRasterError::InvalidTransform);
    }
    let viewport = state.viewport;
    if !viewport.x.is_finite()
        || !viewport.y.is_finite()
        || !viewport.width.is_finite()
        || !viewport.height.is_finite()
        || viewport.width <= 0.0
        || viewport.height <= 0.0
        || !(viewport.x + viewport.width).is_finite()
        || !(viewport.y + viewport.height).is_finite()
    {
        return Err(PicaFragmentRasterError::InvalidViewport);
    }
    if let Some(map) = state.depth_map {
        if !map.scale.is_finite() || !map.offset.is_finite() {
            return Err(PicaFragmentRasterError::InvalidDepthMap);
        }
    }
    if state
        .pica_clip_plane
        .is_some_and(|coefficients| coefficients.iter().any(|value| !value.is_finite()))
    {
        return Err(PicaFragmentRasterError::InvalidClipPlane);
    }
    Ok(())
}

fn transform_position(transform: Matrix4, position: [f32; 4]) -> [f32; 4] {
    let matrix = transform.elements();
    std::array::from_fn(|row| {
        matrix[row] * position[0]
            + matrix[4 + row] * position[1]
            + matrix[8 + row] * position[2]
            + matrix[12 + row] * position[3]
    })
}

fn validate_clip_vertex(
    vertex: PicaFragmentVertex,
    index: usize,
) -> Result<(), PicaFragmentRasterError> {
    if vertex
        .clip_position
        .iter()
        .chain(vertex.primary_color.iter())
        .chain(vertex.fragment_primary_color.iter())
        .chain(vertex.fragment_secondary_color.iter())
        .chain(
            vertex
                .texture_coordinates
                .iter()
                .flat_map(|coordinate| coordinate.iter()),
        )
        .chain(std::iter::once(&vertex.texcoord0_w))
        .chain(vertex.quaternion.iter())
        .chain(vertex.view.iter())
        .any(|value| !value.is_finite())
    {
        return Err(PicaFragmentRasterError::NonFiniteVertex { index });
    }
    Ok(())
}

fn clip_polygon(
    polygon: Vec<ClipVertex>,
    plane: PicaClipPlane,
) -> Result<Vec<ClipVertex>, PicaFragmentRasterError> {
    if polygon.is_empty() {
        return Ok(polygon);
    }

    let mut output = Vec::with_capacity(MAX_CLIPPED_VERTICES);
    for index in 0..polygon.len() {
        // Match Azahar's v[i] -> v[i + 1] traversal. Starting at the first
        // input vertex also preserves the fan-triangulation anchor.
        let current = polygon[index];
        let next = polygon[(index + 1) % polygon.len()];
        let current_distance = plane.distance(current.varying.clip_position);
        let next_distance = plane.distance(next.varying.clip_position);
        let current_inside = current_distance >= -PICA_CLIP_PLANE_EPSILON;
        let next_inside = next_distance >= -PICA_CLIP_PLANE_EPSILON;

        if current_inside {
            output.push(current);
            if !next_inside {
                let denominator = current_distance - next_distance;
                if denominator == 0.0 || !denominator.is_finite() {
                    return Err(PicaFragmentRasterError::InvalidClipIntersection);
                }
                // Azahar classifies against a small epsilon but computes the
                // intersection on the mathematical plane. A vertex accepted
                // within the epsilon band can therefore yield a slight extrapolation.
                let amount = current_distance / denominator;
                if !amount.is_finite() {
                    return Err(PicaFragmentRasterError::InvalidClipIntersection);
                }
                output.push(current.interpolate(next, amount));
            }
        } else if next_inside {
            let denominator = current_distance - next_distance;
            if denominator == 0.0 || !denominator.is_finite() {
                return Err(PicaFragmentRasterError::InvalidClipIntersection);
            }
            let amount = current_distance / denominator;
            if !amount.is_finite() {
                return Err(PicaFragmentRasterError::InvalidClipIntersection);
            }
            output.push(current.interpolate(next, amount));
        }
        if output.len() > MAX_CLIPPED_VERTICES {
            return Err(PicaFragmentRasterError::ClippedPolygonOverflow);
        }
    }

    Ok(output)
}

fn clip_pica_plane(
    polygon: Vec<ClipVertex>,
    coefficients: [f32; 4],
) -> Result<Vec<ClipVertex>, PicaFragmentRasterError> {
    if coefficients.iter().any(|value| !value.is_finite()) {
        return Err(PicaFragmentRasterError::InvalidClipPlane);
    }
    if polygon.is_empty() {
        return Ok(polygon);
    }

    // Keep the raw plane distance for intersections. Azahar applies the
    // epsilon only to the inside/outside classification, not to the plane.
    let distance = |position: [f32; 4]| {
        position[0] * coefficients[0]
            + position[1] * coefficients[1]
            + position[2] * coefficients[2]
            + position[3] * coefficients[3]
    };

    let mut output = Vec::with_capacity(MAX_CLIPPED_VERTICES);
    for index in 0..polygon.len() {
        // Use the same vertex-zero-anchored traversal as the standard clip planes.
        let current = polygon[index];
        let next = polygon[(index + 1) % polygon.len()];
        let current_distance = distance(current.varying.clip_position);
        let next_distance = distance(next.varying.clip_position);
        if !current_distance.is_finite() || !next_distance.is_finite() {
            return Err(PicaFragmentRasterError::InvalidClipPlane);
        }
        let current_inside = current_distance >= -PICA_CLIP_PLANE_EPSILON;
        let next_inside = next_distance >= -PICA_CLIP_PLANE_EPSILON;

        if current_inside {
            output.push(current);
            if !next_inside {
                let denominator = current_distance - next_distance;
                if denominator == 0.0 || !denominator.is_finite() {
                    return Err(PicaFragmentRasterError::InvalidClipPlane);
                }
                let amount = current_distance / denominator;
                if !amount.is_finite() {
                    return Err(PicaFragmentRasterError::InvalidClipPlane);
                }
                output.push(current.interpolate(next, amount));
            }
        } else if next_inside {
            let denominator = current_distance - next_distance;
            if denominator == 0.0 || !denominator.is_finite() {
                return Err(PicaFragmentRasterError::InvalidClipPlane);
            }
            let amount = current_distance / denominator;
            if !amount.is_finite() {
                return Err(PicaFragmentRasterError::InvalidClipPlane);
            }
            output.push(current.interpolate(next, amount));
        }
        if output.len() > MAX_CLIPPED_VERTICES {
            return Err(PicaFragmentRasterError::ClippedPolygonOverflow);
        }
    }
    Ok(output)
}

fn to_screen(
    vertex: ClipVertex,
    viewport: Viewport,
    depth_map: Option<PicaDepthMap>,
    flip_viewport: bool,
) -> Result<ScreenVertex, PicaFragmentRasterError> {
    let [clip_x, clip_y, clip_z, clip_w] = vertex.varying.clip_position;
    if !clip_w.is_finite() || clip_w < PERSPECTIVE_DIVIDE_W_EPSILON {
        return Err(PicaFragmentRasterError::InvalidPerspectiveDivide);
    }
    let reciprocal_w = clip_w.recip();
    let ndc_x = clip_x * reciprocal_w;
    let ndc_y = clip_y * reciprocal_w;
    let ndc_z = clip_z * reciprocal_w;
    // The PICA viewport's local X/Y positions are converted to unsigned
    // 12.4 fixed point before the window corner is applied. This matches the
    // reference rasterizer's round(value * 16) and 16-bit saturation.
    let local_x = quantize_pica_viewport_position((ndc_x + 1.0) * (viewport.width * 0.5));
    let pica_local_y = quantize_pica_viewport_position((ndc_y + 1.0) * (viewport.height * 0.5));
    // Keep triangle coverage viewport-local. The framebuffer corner is a
    // separate 10-bit addition performed for each covered fragment.
    let x = local_x;
    let y = if flip_viewport {
        pica_local_y
    } else {
        viewport.height - pica_local_y
    };
    if !reciprocal_w.is_finite() || !ndc_x.is_finite() || !ndc_y.is_finite() || !ndc_z.is_finite() {
        return Err(PicaFragmentRasterError::InvalidPerspectiveDivide);
    }

    // The native PICA clip range is [-W, 0]. Without an explicit guest depth
    // map, map NDC Z [-1, 0] to normalized depth [0, 1].
    let depth = if depth_map.is_some() {
        ndc_z
    } else {
        (ndc_z + 1.0).clamp(0.0, 1.0)
    };
    if !x.is_finite() || !y.is_finite() || !depth.is_finite() {
        return Err(PicaFragmentRasterError::InvalidPerspectiveDivide);
    }
    Ok(ScreenVertex {
        varying: vertex.varying,
        x,
        y,
        depth,
        reciprocal_w,
    })
}

/// Converts a PICA-local viewport position to unsigned 12.4 fixed point.
///
/// The reference software rasterizer rounds pixel coordinates to the nearest
/// sixteenth and saturates them to the 16-bit unsigned fixed-point range.
fn quantize_pica_viewport_position(value: f32) -> f32 {
    (value * 16.0).round().clamp(0.0, 65_535.0) / 16.0
}

/// Applies the PICA software-rasterizer's viewport-local 10-bit wrap rules.
///
/// Horizontal wrapping is accepted only when the wrapped triangle keeps its
/// winding. Vertically, a triangle crossing the 1024 boundary is discarded if
/// the top/bottom ordering changes after the wrap.
// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_rasterizer.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-3.0-or-later
// Ported on: 2026-12-16
// Aceris changes: preserve integer 12.4 wrap/vertical-reordering semantics in the existing Rust ScreenVertex representation.
// See docs/AZAHAR_PROVENANCE.md for details.
// DERIVED FROM AZAHAR START
fn wrap_pica_viewport_triangle(
    vertices: &mut [ScreenVertex; 3],
    viewport_height: f32,
    flip_viewport: bool,
) -> Option<i64> {
    // Convert the pre-wrap coordinates to the same unsigned 12.4 domain
    // used by PICA's vertex-to-rasterizer stage. Keeping the 10-bit wrap in
    // integer subpixels avoids floor/modulo decisions on reconstructed f32s.
    let pica_positions = vertices.map(|vertex| {
        let local_y = if flip_viewport {
            vertex.y
        } else {
            viewport_height - vertex.y
        };
        [
            pica_unsigned_subpixel(vertex.x),
            pica_unsigned_subpixel(local_y),
        ]
    });

    let lowest_y = pica_positions
        .iter()
        .map(|position| position[1])
        .min()?
        .div_euclid(16);
    let highest_y = pica_positions
        .iter()
        .map(|position| position[1])
        .max()?
        .div_euclid(16);
    if pica_vertical_wrap_reorders(lowest_y, highest_y) {
        return None;
    }

    let wrap_subpixels = PICA_WINDOW_WRAP_INTEGER * 16;
    for (vertex, position) in vertices.iter_mut().zip(pica_positions) {
        let wrapped_x = position[0].rem_euclid(wrap_subpixels);
        let wrapped_y = position[1].rem_euclid(wrap_subpixels);
        vertex.x = wrapped_x as f32 / 16.0;
        let local_y = wrapped_y as f32 / 16.0;
        vertex.y = if flip_viewport {
            local_y
        } else {
            viewport_height - local_y
        };
    }

    let area = pica_triangle_signed_area(*vertices);
    (area > 0).then_some(area)
}
// DERIVED FROM AZAHAR END

/// Maps one viewport-local pixel to the physical framebuffer after the
/// unsigned 10-bit viewport-corner addition.
fn pica_framebuffer_pixel(
    local_x: i64,
    local_y: i64,
    viewport: Viewport,
    framebuffer_width: usize,
    framebuffer_height: usize,
    flip_viewport: bool,
) -> Option<(usize, usize)> {
    if framebuffer_width == 0 || framebuffer_height == 0 {
        return None;
    }

    let corner_x = viewport.x.round() as i64;
    let corner_y = if flip_viewport {
        viewport.y.round() as i64
    } else {
        (framebuffer_height as f32 - viewport.y - viewport.height).round() as i64
    };

    let window_x = (corner_x + local_x).rem_euclid(PICA_WINDOW_WRAP_INTEGER);
    let local_window_y = if flip_viewport {
        local_y
    } else {
        viewport.height.round() as i64 - 1 - local_y
    };
    let window_y = (corner_y + local_window_y).rem_euclid(PICA_WINDOW_WRAP_INTEGER);

    if window_x >= framebuffer_width as i64 || window_y >= framebuffer_height as i64 {
        return None;
    }

    let framebuffer_y = if flip_viewport {
        window_y
    } else {
        framebuffer_height as i64 - 1 - window_y
    };
    Some((window_x as usize, framebuffer_y as usize))
}

/// Whether the scissor discards the pixel at top-left coordinates (`x`, `y`).
// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_rasterizer.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-3.0-or-later
// Ported on: 2026-12-16
// Aceris changes: test the wrapped pixel center against half-open 12.4 scissor bounds in Rust.
// See docs/AZAHAR_PROVENANCE.md for details.
// DERIVED FROM AZAHAR START
fn scissor_rejects(
    scissor: PicaScissorState,
    x: usize,
    y: usize,
    height: usize,
    flip_viewport: bool,
) -> bool {
    if scissor.mode == PicaScissorMode::Disabled {
        return false;
    }

    // PICA scissor coordinates are integer pixels, represented as half-open
    // 12.4 extents. Test the center of the wrapped framebuffer pixel.
    let Some(window_y_pixel) = (if flip_viewport {
        Some(y as u64)
    } else {
        height
            .checked_sub(1)
            .and_then(|last_row| last_row.checked_sub(y))
            .map(|row| row as u64)
    }) else {
        return true;
    };
    let sample_x = (x as u64) * 16 + 8;
    let sample_y = window_y_pixel * 16 + 8;
    let minimum_x = u64::from(scissor.x1) * 16;
    let minimum_y = u64::from(scissor.y1) * 16;
    let maximum_x = (u64::from(scissor.x2) + 1) * 16;
    let maximum_y = (u64::from(scissor.y2) + 1) * 16;
    let inside =
        (minimum_x..maximum_x).contains(&sample_x) && (minimum_y..maximum_y).contains(&sample_y);

    match scissor.mode {
        PicaScissorMode::Include => !inside,
        PicaScissorMode::Exclude => inside,
        PicaScissorMode::Disabled => false,
    }
}
// DERIVED FROM AZAHAR END

// DERIVED FROM AZAHAR
// Upstream:
// https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_clipper.h
// https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_clipper.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file licenses: sw_clipper.h GPL-3.0-or-later; sw_clipper.cpp GPL-2.0-or-later
// Ported on: 2026-12-16
// Aceris changes: adapt fixed-point screen positions to i64 pairs and widen the signed cross product.
// See docs/AZAHAR_PROVENANCE.md for details.
// DERIVED FROM AZAHAR START
fn pica_subpixel_position(vertex: ScreenVertex) -> [i64; 2] {
    [
        (f64::from(vertex.x) * 16.0).round() as i64,
        (f64::from(vertex.y) * 16.0).round() as i64,
    ]
}
// DERIVED FROM AZAHAR END

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_rasterizer.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-3.0-or-later
// Ported on: 2026-12-16
// Aceris changes: saturate local viewport coordinates to unsigned 12.4 and express vertical wrap ordering as integer row math.
// See docs/AZAHAR_PROVENANCE.md for details.
// DERIVED FROM AZAHAR START
/// Converts a viewport coordinate to the unsigned 12.4 value used by PICA.
fn pica_unsigned_subpixel(value: f32) -> i64 {
    (f64::from(value) * 16.0).round().clamp(0.0, 65_535.0) as i64
}

/// Whether the PICA 10-bit vertical wrap reverses the ordering of the extrema.
fn pica_vertical_wrap_reorders(lowest_y: i64, highest_y: i64) -> bool {
    highest_y.rem_euclid(PICA_WINDOW_WRAP_INTEGER) < lowest_y.rem_euclid(PICA_WINDOW_WRAP_INTEGER)
}
// DERIVED FROM AZAHAR END

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_rasterizer.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-3.0-or-later
// Ported on: 2026-12-16
// Aceris changes: return pixel indices from 12.4 extents and clamp them to the viewport-local window.
// See docs/AZAHAR_PROVENANCE.md for details.
// DERIVED FROM AZAHAR START
fn pica_pixel_center_bounds(
    minimum_subpixel: i64,
    maximum_subpixel: i64,
    minimum_pixel: i64,
    maximum_pixel: i64,
) -> Option<(i64, i64)> {
    if minimum_subpixel > maximum_subpixel || minimum_pixel > maximum_pixel {
        return None;
    }

    // Pixel centers are at 8 + 16*n. The first center must not precede
    // the minimum edge, and the last center must not exceed the maximum edge.
    let first_center_offset = minimum_subpixel.saturating_sub(8);
    let first_center_index = first_center_offset.div_euclid(16)
        + if first_center_offset.rem_euclid(16) == 0 {
            0
        } else {
            1
        };
    let first = first_center_index.max(minimum_pixel);
    let last = maximum_subpixel
        .saturating_sub(8)
        .div_euclid(16)
        .min(maximum_pixel);
    (first <= last).then_some((first, last))
}
// DERIVED FROM AZAHAR END

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4a752e92ea2629f92fe3ce733ea5dbeb3d60331d/src/video_core/renderer_software/sw_clipper.cpp
// Upstream commit: 4a752e92ea2629f92fe3ce733ea5dbeb3d60331d
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-16
// Aceris changes: use a widened i64 cross product for 12.4 signed edge areas.
// See docs/AZAHAR_PROVENANCE.md for details.
// DERIVED FROM AZAHAR START
fn pica_subpixel_edge_area(a: [i64; 2], b: [i64; 2], point: [i64; 2]) -> i64 {
    (b[0] - a[0]) * (point[1] - a[1]) - (b[1] - a[1]) * (point[0] - a[0])
}
// DERIVED FROM AZAHAR END

/// Barycentric change for a one-pixel step in PICA's unsigned 12.4 domain.
fn pica_subpixel_barycentric_step(
    vertices: [[i64; 2]; 3],
    area: i64,
    pixel_step: [i64; 2],
) -> [f64; 3] {
    let dx = pixel_step[0] * 16;
    let dy = pixel_step[1] * 16;
    let area = area as f64;
    let edge_step = |a: [i64; 2], b: [i64; 2]| {
        ((b[0] - a[0]) * dy - (b[1] - a[1]) * dx) as f64 / area
    };
    [
        edge_step(vertices[1], vertices[2]),
        edge_step(vertices[2], vertices[0]),
        edge_step(vertices[0], vertices[1]),
    ]
}

fn pica_triangle_signed_area(vertices: [ScreenVertex; 3]) -> i64 {
    let positions = vertices.map(pica_subpixel_position);
    pica_subpixel_edge_area(positions[0], positions[1], positions[2])
}

/// Converts the screen-space orientation into the guest's PICA window orientation
/// and applies the selected culling mode using the 12.4 signed area.
fn pica_face_is_culled(
    screen_winding_area: i64,
    cull_mode: PicaCullMode,
    flip_viewport: bool,
) -> bool {
    let guest_winding_area = if flip_viewport {
        -screen_winding_area
    } else {
        screen_winding_area
    };
    match cull_mode {
        PicaCullMode::KeepAll => false,
        PicaCullMode::KeepClockwise => guest_winding_area < 0,
        PicaCullMode::KeepCounterClockwise => guest_winding_area > 0,
    }
}

/// Aceris's top-left inclusion rule expressed on integer 12.4 coordinates.
fn is_top_left_subpixel(a: [i64; 2], b: [i64; 2]) -> bool {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    dy < 0 || (dy == 0 && dx > 0)
}

fn inside_subpixel_edge(value: i64, top_left: bool) -> bool {
    value > 0 || (value == 0 && top_left)
}

fn depth_passes(function: DepthFunction, source: f32, destination: f32) -> bool {
    match function {
        DepthFunction::Never => false,
        DepthFunction::Less => source < destination,
        DepthFunction::LessEqual => source <= destination,
        DepthFunction::Always => true,
        DepthFunction::Equal => source == destination,
        DepthFunction::NotEqual => source != destination,
        DepthFunction::Greater => source > destination,
        DepthFunction::GreaterEqual => source >= destination,
    }
}

/// Errors from PICA-specific clipping, shading or render-target presentation.
#[derive(Clone, Debug, PartialEq)]
pub enum PicaFragmentRasterError {
    InvalidDimensions,
    AllocationFailed,
    InvalidClearDepth {
        depth: f32,
    },
    InvalidTransform,
    InvalidViewport,
    InvalidDepthMap,
    InvalidClipPlane,
    NonFiniteVertex {
        index: usize,
    },
    InvalidTriangleVertex {
        triangle: usize,
        vertex: usize,
        vertex_count: usize,
    },
    InvalidClipIntersection,
    ClippedPolygonOverflow,
    InvalidPerspectiveDivide,
    InvalidScreenTriangle,
    Draw(PicaFragmentDrawError),
    Fragment(PicaFragmentSampleError),
    FragmentOutput(super::PicaFragmentPipelineError),
    DepthBuffer(PicaDepthBufferError),
    Rasterizer(super::RasterizerError),
    RenderTarget(PicaRenderTargetError),
}

impl std::fmt::Display for PicaFragmentRasterError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDimensions => {
                formatter.write_str("PICA fragment target dimensions are invalid")
            }
            Self::AllocationFailed => {
                formatter.write_str("could not allocate PICA fragment buffers")
            }
            Self::InvalidClearDepth { depth } => {
                write!(formatter, "PICA fragment clear depth {depth} is invalid")
            }
            Self::InvalidTransform => formatter.write_str("PICA fragment transform is not finite"),
            Self::InvalidViewport => formatter.write_str("PICA fragment viewport is invalid"),
            Self::InvalidDepthMap => formatter.write_str("PICA fragment depth map is invalid"),
            Self::InvalidClipPlane => formatter.write_str("PICA custom clip plane is invalid"),
            Self::NonFiniteVertex { index } => write!(
                formatter,
                "PICA fragment vertex {index} contains a non-finite value"
            ),
            Self::InvalidTriangleVertex {
                triangle,
                vertex,
                vertex_count,
            } => write!(
                formatter,
                "PICA fragment triangle {triangle} references vertex {vertex}, but draw has {vertex_count} vertices"
            ),
            Self::InvalidClipIntersection => {
                formatter.write_str("PICA fragment clipping intersection is invalid")
            }
            Self::ClippedPolygonOverflow => {
                formatter.write_str("PICA fragment clipped polygon exceeded its vertex bound")
            }
            Self::InvalidPerspectiveDivide => {
                formatter.write_str("PICA fragment perspective divide is invalid")
            }
            Self::InvalidScreenTriangle => {
                formatter.write_str("PICA fragment screen-space triangle is invalid")
            }
            Self::Draw(error) => write!(formatter, "PICA shaded draw adaptation failed: {error}"),
            Self::Fragment(error) => write!(formatter, "PICA fragment shading failed: {error}"),
            Self::FragmentOutput(error) => {
                write!(formatter, "PICA fragment output failed: {error}")
            }
            Self::DepthBuffer(error) => {
                write!(formatter, "PICA physical depth buffer failed: {error}")
            }
            Self::Rasterizer(error) => {
                write!(formatter, "PICA fragment output rasterizer failed: {error}")
            }
            Self::RenderTarget(error) => {
                write!(formatter, "PICA fragment render target failed: {error}")
            }
        }
    }
}

impl std::error::Error for PicaFragmentRasterError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::physical_memory::VRAM_BASE;
    use crate::gpu::{
        PicaFragmentDraw, PicaFragmentVertex, PicaShadedDraw, PicaShadedVertex,
        PicaVertexOutputMap, REG_BLEND_FUNC, REG_COLOR_OPERATION, REG_FOG_COLOR,
        REG_FOG_LINEAR_OFFSET, REG_FOG_LINEAR_SLOPE, REG_FOG_LUT_DATA0, REG_FOG_LUT_INDEX,
        REG_FRAGOP_ALPHA_TEST, REG_LOGIC_OP, REG_STENCIL_OP, REG_STENCIL_TEST,
        REG_TEXENV_UPDATE_BUFFER, REG_TEXUNIT_CONFIG, TEXENV_STAGE_SOURCE_REGISTERS,
    };

    #[test]
    fn clip_vertex_rejects_non_finite_lighting_and_projection_varyings() {
        let mut vertex = fragment_vertex([0.0, 0.0, 0.0, 1.0], [1.0; 4]);
        vertex.texcoord0_w = f32::NAN;
        assert!(matches!(
            validate_clip_vertex(vertex, 0),
            Err(PicaFragmentRasterError::NonFiniteVertex { index: 0 })
        ));

        let mut vertex = fragment_vertex([0.0, 0.0, 0.0, 1.0], [1.0; 4]);
        vertex.quaternion[2] = f32::INFINITY;
        assert!(matches!(
            validate_clip_vertex(vertex, 1),
            Err(PicaFragmentRasterError::NonFiniteVertex { index: 1 })
        ));

        let mut vertex = fragment_vertex([0.0, 0.0, 0.0, 1.0], [1.0; 4]);
        vertex.view[1] = f32::NAN;
        assert!(matches!(
            validate_clip_vertex(vertex, 2),
            Err(PicaFragmentRasterError::NonFiniteVertex { index: 2 })
        ));
    }

    #[test]
    fn pica_subpixel_barycentric_derivatives_advance_one_pixel() {
        let vertices = [[0, 0], [160, 0], [0, 160]];
        let area = pica_subpixel_edge_area(vertices[0], vertices[1], vertices[2]);

        let step_x = pica_subpixel_barycentric_step(vertices, area, [1, 0]);
        let step_y = pica_subpixel_barycentric_step(vertices, area, [0, 1]);
        let expected_x = [-0.1, 0.1, 0.0];
        let expected_y = [-0.1, 0.0, 0.1];

        for index in 0..3 {
            assert!((step_x[index] - expected_x[index]).abs() < 1.0e-10);
            assert!((step_y[index] - expected_y[index]).abs() < 1.0e-10);
        }
    }

    #[test]
    fn pica_subpixel_barycentric_steps_match_neighbor_sample_differences() {
        let vertices = [[13, 7], [211, 41], [67, 239]];
        let area = pica_subpixel_edge_area(vertices[0], vertices[1], vertices[2]);
        let sample = [93, 87];
        let barycentric_at = |point| {
            [
                pica_subpixel_edge_area(vertices[1], vertices[2], point),
                pica_subpixel_edge_area(vertices[2], vertices[0], point),
                pica_subpixel_edge_area(vertices[0], vertices[1], point),
            ]
            .map(|edge| edge as f64 / area as f64)
        };

        let current = barycentric_at(sample);
        let right = barycentric_at([sample[0] + 16, sample[1]]);
        let down = barycentric_at([sample[0], sample[1] + 16]);
        let step_x = pica_subpixel_barycentric_step(vertices, area, [1, 0]);
        let step_y = pica_subpixel_barycentric_step(vertices, area, [0, 1]);

        for index in 0..3 {
            assert!((step_x[index] - (right[index] - current[index])).abs() < 1.0e-12);
            assert!((step_y[index] - (down[index] - current[index])).abs() < 1.0e-12);
        }
    }

    #[test]
    fn pica_clip_planes_follow_azahar_order() {
        assert_eq!(
            PicaClipPlane::ALL,
            [
                PicaClipPlane::Right,
                PicaClipPlane::Left,
                PicaClipPlane::Top,
                PicaClipPlane::Bottom,
                PicaClipPlane::Far,
                PicaClipPlane::Near,
                PicaClipPlane::PositiveW,
            ]
        );
    }

    #[test]
    fn triangle_quaternions_are_hemisphere_aligned_before_clipping() {
        let make_vertex = || ClipVertex {
            varying: fragment_vertex([0.0, 0.0, 0.0, 1.0], [1.0; 4]),
        };
        let mut vertices = [make_vertex(), make_vertex(), make_vertex()];
        vertices[0].varying.quaternion = [0.0, 0.0, 0.0, 1.0];
        // q and -q describe the same rotation, but direct linear interpolation
        // would collapse to zero at a clipping intersection halfway between them.
        vertices[1].varying.quaternion = [0.0, 0.0, 0.0, -1.0];
        // An orthogonal quaternion has a zero dot product and is not flipped.
        vertices[2].varying.quaternion = [0.0, 0.0, 1.0, 0.0];

        let unaligned_midpoint = vertices[0].interpolate(vertices[1], 0.5);
        assert_eq!(unaligned_midpoint.varying.quaternion, [0.0; 4]);

        align_triangle_quaternion_hemispheres(&mut vertices);
        assert_eq!(
            vertices[1].varying.quaternion,
            vertices[0].varying.quaternion
        );
        assert_eq!(vertices[2].varying.quaternion, [0.0, 0.0, 1.0, 0.0]);

        let aligned_midpoint = vertices[0].interpolate(vertices[1], 0.5);
        assert_eq!(aligned_midpoint.varying.quaternion, [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn pica_viewport_positions_use_unsigned_sixteenth_pixel_fixed_point() {
        assert_eq!(quantize_pica_viewport_position(1.03125), 1.0625);
        assert_eq!(quantize_pica_viewport_position(1.0), 1.0);
        assert_eq!(quantize_pica_viewport_position(5000.0), 4095.9375);
        assert_eq!(quantize_pica_viewport_position(-1.0), 0.0);
    }

    #[test]
    fn pica_integer_subpixel_edges_match_12_4_reference_areas() {
        let v0 = [0, 0];
        let v1 = [128, 0];
        let v2 = [0, 128];
        let sample = [8, 8];

        assert_eq!(pica_subpixel_edge_area(v0, v1, v2), 16_384);
        assert_eq!(
            [
                pica_subpixel_edge_area(v1, v2, sample),
                pica_subpixel_edge_area(v2, v0, sample),
                pica_subpixel_edge_area(v0, v1, sample),
            ],
            [14_336, 1_024, 1_024]
        );
        // A full 1024-pixel window is 16384 subpixels per axis.
        assert_eq!(
            pica_subpixel_edge_area([0, 0], [16_384, 0], [0, 16_384]),
            268_435_456
        );
    }

    #[test]
    fn pica_fixed_point_winding_drives_guest_face_culling() {
        let clockwise_on_screen = [
            screen_vertex_for_wrap(0.0, 0.0),
            screen_vertex_for_wrap(16.0, 0.0),
            screen_vertex_for_wrap(0.0, 16.0),
        ];
        let area = pica_triangle_signed_area(clockwise_on_screen);
        assert_eq!(area, 65_536);
        assert!(!pica_face_is_culled(area, PicaCullMode::KeepAll, false));
        assert!(pica_face_is_culled(
            area,
            PicaCullMode::KeepCounterClockwise,
            false
        ));
        assert!(!pica_face_is_culled(
            area,
            PicaCullMode::KeepClockwise,
            false
        ));

        // Mirroring the viewport reverses the guest-visible winding.
        assert!(pica_face_is_culled(area, PicaCullMode::KeepClockwise, true));
        assert!(!pica_face_is_culled(
            area,
            PicaCullMode::KeepCounterClockwise,
            true
        ));

        let counter_clockwise_on_screen = [
            clockwise_on_screen[0],
            clockwise_on_screen[2],
            clockwise_on_screen[1],
        ];
        assert_eq!(
            pica_triangle_signed_area(counter_clockwise_on_screen),
            -65_536
        );

        // Vertices that collapse to one 12.4 position form a degenerate face.
        let collapsed = [
            screen_vertex_for_wrap(0.0, 0.0),
            screen_vertex_for_wrap(0.01, 0.0),
            screen_vertex_for_wrap(0.0, 0.01),
        ];
        assert_eq!(pica_triangle_signed_area(collapsed), 0);
    }

    #[test]
    fn pica_pixel_center_bounds_follow_quantized_12_4_extents() {
        // A 2.51-pixel floating edge rounds to 2.5 in 12.4. Its center
        // sample belongs in the integer bounds even though the original f32
        // extent would have excluded pixel 2.
        assert_eq!(pica_pixel_center_bounds(40, 80, 0, 1023), Some((2, 4)));
        assert_eq!(pica_pixel_center_bounds(41, 80, 0, 1023), Some((3, 4)));
        assert_eq!(pica_pixel_center_bounds(39, 80, 0, 1023), Some((2, 4)));

        // Euclidean division keeps negative viewport-local rows correct.
        assert_eq!(pica_pixel_center_bounds(-8, 8, -5, 5), Some((-1, 0)));
        assert_eq!(pica_pixel_center_bounds(-8, 8, 0, 1023), Some((0, 0)));
        assert_eq!(pica_pixel_center_bounds(9, 23, 0, 1023), None);
    }

    #[test]
    fn pica_top_left_fill_assigns_a_shared_integer_edge_to_one_triangle() {
        let p00 = [0, 0];
        let p10 = [128, 0];
        let p11 = [128, 128];
        let p01 = [0, 128];
        let on_diagonal = [64, 64];

        let covered = |triangle: [[i64; 2]; 3]| {
            (0..3).all(|edge| {
                let a = triangle[(edge + 1) % 3];
                let b = triangle[(edge + 2) % 3];
                let top_left = is_top_left_subpixel(a, b);
                let value = pica_subpixel_edge_area(a, b, on_diagonal);
                inside_subpixel_edge(value, top_left)
            })
        };

        let first = covered([p00, p10, p11]);
        let second = covered([p00, p11, p01]);
        assert_ne!(first, second, "shared diagonal must belong to one triangle");
    }

    fn screen_vertex_for_wrap(x: f32, y: f32) -> ScreenVertex {
        ScreenVertex {
            varying: fragment_vertex([0.0, 0.0, -0.5, 1.0], [1.0; 4]),
            x,
            y,
            depth: 0.5,
            reciprocal_w: 1.0,
        }
    }

    #[test]
    fn pica_horizontal_viewport_wrap_discards_winding_flip() {
        let mut vertices = [
            screen_vertex_for_wrap(1000.0, 100.0),
            screen_vertex_for_wrap(1040.0, 100.0),
            screen_vertex_for_wrap(1000.0, 140.0),
        ];
        assert!(pica_triangle_signed_area(vertices) > 0);
        assert!(wrap_pica_viewport_triangle(&mut vertices, 400.0, true).is_none());
    }

    #[test]
    fn pica_vertical_wrap_uses_unsigned_12_4_rows() {
        // A highest point rounded to the first row after 1024 wraps to zero;
        // the lowest point remains near row 1024, so the primitive is rejected.
        assert!(pica_vertical_wrap_reorders(16_368, 16_384));
        // Quantizing fractional coordinates before shifting by four bits
        // must catch a value that rounds up across the 1024-row boundary.
        let below_wrap = pica_unsigned_subpixel(1023.9);
        let rounded_to_wrap = pica_unsigned_subpixel(1023.99);
        assert_eq!(below_wrap, 16_382);
        assert_eq!(rounded_to_wrap, 16_384);
        assert!(pica_vertical_wrap_reorders(
            below_wrap.div_euclid(16),
            rounded_to_wrap.div_euclid(16)
        ));
        assert_eq!(pica_unsigned_subpixel(-0.5), 0);
        assert_eq!(pica_unsigned_subpixel(4095.99), 65_535);
        // Values within the same window retain their vertical ordering.
        assert!(!pica_vertical_wrap_reorders(16_368, 16_383));
        // Both values are in the same 1024-row window, so ordering is kept.
        assert!(!pica_vertical_wrap_reorders(1_600, 1_700));
        // 12_800 wraps to row 512 while 1_600 wraps to row 576, so the
        // reference predicate detects reversed vertical ordering.
        assert!(pica_vertical_wrap_reorders(1_600, 12_800));
        // The test is defined on whole-pixel rows after the 12.4 shift.
        assert!(!pica_vertical_wrap_reorders(16_360, 16_375));
    }

    #[test]
    fn pica_scissor_tests_pixel_centers_in_12_4_space() {
        let scissor = PicaScissorState {
            mode: PicaScissorMode::Include,
            x1: 2,
            y1: 3,
            x2: 5,
            y2: 7,
        };
        assert!(!scissor_rejects(scissor, 2, 6, 10, false));
        assert!(!scissor_rejects(scissor, 5, 2, 10, false));
        assert!(scissor_rejects(scissor, 1, 6, 10, false));
        assert!(scissor_rejects(scissor, 6, 6, 10, false));
        assert!(scissor_rejects(scissor, 2, 1, 10, false));

        let exclude = PicaScissorState {
            mode: PicaScissorMode::Exclude,
            ..scissor
        };
        assert!(scissor_rejects(exclude, 2, 6, 10, false));
        assert!(!scissor_rejects(exclude, 1, 6, 10, false));

        let flipped = PicaScissorState {
            mode: PicaScissorMode::Include,
            ..scissor
        };
        assert!(!scissor_rejects(flipped, 2, 3, 10, true));
        assert!(scissor_rejects(flipped, 2, 8, 10, true));
        assert!(!scissor_rejects(
            PicaScissorState::default(),
            usize::MAX,
            usize::MAX,
            0,
            false
        ));
    }

    #[test]
    fn pica_vertical_viewport_wrap_discards_lowest_vertex_reordering() {
        let mut vertices = [
            screen_vertex_for_wrap(100.0, 1000.0),
            screen_vertex_for_wrap(140.0, 1040.0),
            screen_vertex_for_wrap(60.0, 1040.0),
        ];
        assert!(wrap_pica_viewport_triangle(&mut vertices, 1200.0, true).is_none());
    }

    #[test]
    fn pica_viewport_corner_wraps_the_final_framebuffer_pixel() {
        let viewport = Viewport::new(1020.0, 1018.0, 240.0, 200.0).unwrap();
        assert_eq!(
            pica_framebuffer_pixel(10, 10, viewport, 400, 240, true),
            Some((6, 4))
        );
    }

    fn fragment_vertex(position: [f32; 4], color: [f32; 4]) -> PicaFragmentVertex {
        PicaFragmentVertex {
            clip_position: position,
            primary_color: color,
            fragment_primary_color: [1.0; 4],
            fragment_secondary_color: [0.0; 4],
            texture_coordinates: [[0.0; 2]; 3],
            texcoord0_w: 1.0,
            quaternion: [0.0, 0.0, 0.0, 1.0],
            view: [0.0, 0.0, 1.0],
        }
    }

    fn draw(vertices: [PicaFragmentVertex; 3]) -> PicaFragmentDraw {
        let output_map = PicaVertexOutputMap::from_registers([
            0x0302_0100,
            0x1F1F_1F1F,
            0x0B0A_0908,
            0x1F1F_0D0C,
            0x1F1F_1F1F,
            0x1F1F_1F1F,
            0x1F1F_1F1F,
        ])
        .unwrap();
        let shaded = PicaShadedDraw {
            vertices: vertices
                .into_iter()
                .enumerate()
                .map(|(index, vertex)| {
                    let mut outputs = [[0.0; 4]; super::super::SHADER_OUTPUT_REGISTERS];
                    outputs[0] = vertex.clip_position;
                    outputs[2] = vertex.primary_color;
                    outputs[3][0] = vertex.texture_coordinates[0][0];
                    outputs[3][1] = vertex.texture_coordinates[0][1];
                    PicaShadedVertex {
                        source_index: index as u32,
                        outputs,
                    }
                })
                .collect(),
            triangles: vec![[0, 1, 2]],
            executed_instructions: 0,
        };
        PicaFragmentDraw::from_shaded_draw(&shaded, &output_map, [1.0; 4], [[0.0; 2]; 3]).unwrap()
    }

    fn configure_tev(pica: &mut super::super::Pica200) {
        for (stage, &base) in TEXENV_STAGE_SOURCE_REGISTERS.iter().enumerate() {
            let source = if stage == 0 { 0 } else { 15 };
            pica.write_register(base, source | (source << 16)).unwrap();
            pica.write_register(base + 1, 0).unwrap();
            pica.write_register(base + 2, 0).unwrap();
            pica.write_register(base + 3, 0).unwrap();
            pica.write_register(base + 4, 0).unwrap();
        }
        pica.write_register(REG_TEXUNIT_CONFIG, 0).unwrap();
        pica.write_register(REG_LOGIC_OP, 3).unwrap();
    }

    #[test]
    fn pica_w_clip_uses_the_reference_positive_bias_and_shared_inside_tolerance() {
        let at_negative_bias = PicaClipPlane::PositiveW.distance([0.0, 0.0, 0.0, -1.0e-5]);
        assert_eq!(at_negative_bias, 0.0);

        let inside_epsilon_band = PicaClipPlane::PositiveW.distance([0.0, 0.0, 0.0, -1.0005e-5]);
        let outside_epsilon_band = PicaClipPlane::PositiveW.distance([0.0, 0.0, 0.0, -1.002e-5]);
        assert!(inside_epsilon_band >= -PICA_CLIP_PLANE_EPSILON);
        assert!(outside_epsilon_band < -PICA_CLIP_PLANE_EPSILON);

        // The independent divide guard is a defensive Aceris check, not the
        // positive-W plane equation copied from Azahar.
        assert_eq!(PERSPECTIVE_DIVIDE_W_EPSILON, 1.0e-6);
    }

    #[test]
    fn pica_clip_volume_rejects_vertices_past_zero_z_and_keeps_negative_z() {
        let mut positive = fragment_vertex([0.0, 0.0, 0.1, 1.0], [1.0; 4]);
        let negative = fragment_vertex([0.0, 0.0, -0.5, 1.0], [0.5; 4]);
        assert!(PicaClipPlane::Far.distance(positive.clip_position) < 0.0);
        assert!(PicaClipPlane::Near.distance(negative.clip_position) >= 0.0);
        positive.clip_position[2] = -1.1;
        assert!(PicaClipPlane::Near.distance(positive.clip_position) < 0.0);
    }

    #[test]
    fn writes_shaded_triangle_through_pica_render_target_codec() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        let pipeline = pica.fragment_pipeline().unwrap();
        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let mut memory = GpuPhysicalMemory::new();
        let mut framebuffer = vec![0u8; 8 * 8 * 4];
        for alpha in framebuffer.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        // Initialize the tiled target via its own existing codec.
        let mut initial = SoftwareRasterizer::new(8, 8).unwrap();
        initial.load_color_rgba8(&framebuffer).unwrap();
        target.write_rasterizer(&initial, &mut memory).unwrap();

        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let draw = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [0.0, 1.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [0.0, 0.0, 1.0, 1.0]),
        ]);
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        let report = rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();
        assert_eq!(report.input_triangles, 1);
        assert_eq!(report.shaded_pixels, 28);
        assert_eq!(rasterizer.color_at(1, 6), Some([159, 48, 48, 255]));

        rasterizer.write_render_target(target, &mut memory).unwrap();
        let decoded = target.read_rgba8(&memory).unwrap();
        let offset = (6 * 8 + 1) * 4;
        assert_eq!(&decoded[offset..offset + 4], &[159, 48, 48, 255]);
    }

    #[test]
    fn shadow_operation_writes_depth_and_attenuated_stencil_in_shadow_layout() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        pica.write_register(REG_COLOR_OPERATION, 3).unwrap();
        // Constant 1.0, linear 0.0 as float1.5.10.
        pica.write_register(0x130, 0x3C00).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();
        assert_eq!(pipeline.shadow_write(), Some((0x3C00, 0)));

        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let memory = GpuPhysicalMemory::new();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        rasterizer.clear([255; 4], 1.0).unwrap();
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        let triangle = |green: f32| {
            draw([
                fragment_vertex([-1.0, -1.0, -0.5, 1.0], [0.0, green, 0.0, 1.0]),
                fragment_vertex([1.0, -1.0, -0.5, 1.0], [0.0, green, 0.0, 1.0]),
                fragment_vertex([-1.0, 1.0, -0.5, 1.0], [0.0, green, 0.0, 1.0]),
            ])
        };

        // Zero intensity only records depth (A,B,G hold 24-bit depth; R is stencil).
        rasterizer
            .draw(&triangle(0.0), &pipeline, &memory, state)
            .unwrap();
        let [r, g, b, a] = rasterizer.color_at(1, 6).unwrap();
        let depth = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(g);
        assert_eq!(r, 255);
        assert!(depth < 0xFF_FFFF && depth > 0, "depth {depth:#x}");

        // The same depth is not nearer, so a stencil draw changes nothing.
        let before = rasterizer.color_at(1, 6).unwrap();
        rasterizer
            .draw(&triangle(128.0 / 255.0), &pipeline, &memory, state)
            .unwrap();
        assert_eq!(rasterizer.color_at(1, 6).unwrap(), before);

        // A nearer fragment with intensity attenuates the stored stencil.
        let nearer = draw([
            fragment_vertex([-1.0, -1.0, -0.75, 1.0], [0.0, 128.0 / 255.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.75, 1.0], [0.0, 128.0 / 255.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.75, 1.0], [0.0, 128.0 / 255.0, 0.0, 1.0]),
        ]);
        rasterizer.draw(&nearer, &pipeline, &memory, state).unwrap();
        assert_eq!(rasterizer.color_at(1, 6).unwrap()[0], 128);
    }

    #[test]
    fn gas_mode_uses_transparent_fragment_fallback_without_depth_or_blend_writes() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 7).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();

        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let memory = GpuPhysicalMemory::new();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        rasterizer.clear([255, 80, 40, 255], 1.0).unwrap();

        let shaded = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
        ]);
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );

        let report = rasterizer.draw(&shaded, &pipeline, &memory, state).unwrap();
        assert!(report.shaded_pixels > 0);
        assert_eq!(rasterizer.color_at(1, 6), Some([0, 0, 0, 0]));
        assert_eq!(rasterizer.depth_buffer()[6 * 8 + 1], 1.0);
    }

    #[test]
    fn linear_fog_is_applied_to_fragments_written_by_the_rasterizer() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 1).unwrap();
        pica.write_register(REG_FOG_COLOR, 0x00FF_0000).unwrap();
        pica.write_register(REG_FOG_LINEAR_SLOPE, 0).unwrap();
        pica.write_register(REG_FOG_LINEAR_OFFSET, 0).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();

        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let memory = GpuPhysicalMemory::new();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let shaded = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
        ]);
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );

        let report = rasterizer.draw(&shaded, &pipeline, &memory, state).unwrap();
        assert!(report.shaded_pixels > 0);
        assert_eq!(rasterizer.color_at(1, 6), Some([0, 0, 255, 255]));
    }

    #[test]
    fn fog_lut_color_reaches_the_tiled_framebuffer_through_rasterization() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        pica.write_register(REG_FOG_COLOR, 0x0000_FF00).unwrap();
        pica.write_register(REG_FOG_LUT_INDEX, 64).unwrap();
        // The test triangle has normalized depth 0.5, so its fog index is 64.
        pica.write_register(REG_FOG_LUT_DATA0, 0).unwrap();
        pica.write_register(REG_TEXENV_UPDATE_BUFFER, 5).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();

        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let memory = GpuPhysicalMemory::new();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let shaded = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
        ]);
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );

        let report = rasterizer.draw(&shaded, &pipeline, &memory, state).unwrap();
        assert!(report.shaded_pixels > 0);
        assert_eq!(rasterizer.color_at(1, 6), Some([0, 255, 0, 255]));
    }

    /// Runs the reference lower-left triangle (counter-clockwise in PICA window
    /// space) through an 8x8 target with the given culling/scissor state.
    fn raster_with(
        order: [usize; 3],
        cull_mode: PicaCullMode,
        scissor: PicaScissorState,
    ) -> (PicaFragmentRasterReport, PicaFragmentRasterizer) {
        raster_with_flip(order, cull_mode, scissor, false)
    }

    fn raster_with_flip(
        order: [usize; 3],
        cull_mode: PicaCullMode,
        scissor: PicaScissorState,
        flip_viewport: bool,
    ) -> (PicaFragmentRasterReport, PicaFragmentRasterizer) {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        let pipeline = pica.fragment_pipeline().unwrap();
        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let memory = GpuPhysicalMemory::new();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let corners = [
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [0.0, 1.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [0.0, 0.0, 1.0, 1.0]),
        ];
        let draw = draw(order.map(|index| corners[index]));
        let mut state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        state.cull_mode = cull_mode;
        state.flip_viewport = flip_viewport;
        state.scissor = scissor;
        let report = rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();
        (report, rasterizer)
    }

    #[test]
    fn face_culling_follows_the_winding_in_pica_window_space() {
        let none = PicaScissorState::default();
        // Counter-clockwise (Y up) triangle.
        let ccw = [0, 1, 2];
        let cw = [0, 2, 1];
        for (order, mode, expected) in [
            (ccw, PicaCullMode::KeepAll, 28),
            (ccw, PicaCullMode::KeepCounterClockwise, 28),
            (ccw, PicaCullMode::KeepClockwise, 0),
            (cw, PicaCullMode::KeepAll, 28),
            (cw, PicaCullMode::KeepClockwise, 28),
            (cw, PicaCullMode::KeepCounterClockwise, 0),
        ] {
            let (report, rasterizer) = raster_with(order, mode, none);
            assert_eq!(report.covered_pixels, expected, "{order:?} {mode:?}");
            if expected == 0 {
                assert_eq!(rasterizer.color_at(1, 6), Some([0, 0, 0, 0]));
            }
        }
    }

    #[test]
    fn scissor_include_and_exclude_partition_the_covered_pixels() {
        let rect = |mode| PicaScissorState {
            mode,
            x1: 0,
            y1: 0,
            x2: 3,
            y2: 3,
        };
        let (include, _) = raster_with(
            [0, 1, 2],
            PicaCullMode::KeepAll,
            rect(PicaScissorMode::Include),
        );
        let (exclude, _) = raster_with(
            [0, 1, 2],
            PicaCullMode::KeepAll,
            rect(PicaScissorMode::Exclude),
        );
        assert!(include.covered_pixels > 0 && exclude.covered_pixels > 0);
        assert_eq!(include.covered_pixels + exclude.covered_pixels, 28);

        let (disabled, _) = raster_with(
            [0, 1, 2],
            PicaCullMode::KeepAll,
            rect(PicaScissorMode::Disabled),
        );
        assert_eq!(disabled.covered_pixels, 28);
    }

    #[test]
    fn framebuffer_flip_mirrors_scissor_and_preserves_guest_face_winding() {
        let bottom_row = PicaScissorState {
            mode: PicaScissorMode::Include,
            x1: 0,
            y1: 0,
            x2: 7,
            y2: 0,
        };
        let (normal, normal_pixels) = raster_with([0, 1, 2], PicaCullMode::KeepAll, bottom_row);
        assert_eq!(normal.covered_pixels, 7);
        assert_ne!(normal_pixels.color_at(0, 7), Some([0, 0, 0, 0]));
        assert_eq!(normal_pixels.color_at(0, 0), Some([0, 0, 0, 0]));

        let (flipped, flipped_pixels) =
            raster_with_flip([0, 1, 2], PicaCullMode::KeepAll, bottom_row, true);
        assert_eq!(flipped.covered_pixels, 7);
        assert_ne!(flipped_pixels.color_at(0, 0), Some([0, 0, 0, 0]));
        assert_eq!(flipped_pixels.color_at(0, 7), Some([0, 0, 0, 0]));

        let none = PicaScissorState::default();
        let (ccw, _) = raster_with_flip([0, 1, 2], PicaCullMode::KeepCounterClockwise, none, true);
        let (cw, _) = raster_with_flip([0, 2, 1], PicaCullMode::KeepClockwise, none, true);
        let (reject_ccw, _) = raster_with_flip([0, 1, 2], PicaCullMode::KeepClockwise, none, true);
        let (reject_cw, _) =
            raster_with_flip([0, 2, 1], PicaCullMode::KeepCounterClockwise, none, true);
        assert_eq!(ccw.covered_pixels, 28);
        assert_eq!(cw.covered_pixels, 28);
        assert_eq!(reject_ccw.covered_pixels, 0);
        assert_eq!(reject_cw.covered_pixels, 0);
    }

    #[test]
    fn scissor_rows_use_the_pica_bottom_left_origin() {
        // Window row 0 is the bottom row, i.e. screen row 7 of the 8x8 target.
        let bottom_row = PicaScissorState {
            mode: PicaScissorMode::Include,
            x1: 0,
            y1: 0,
            x2: 7,
            y2: 0,
        };
        let (report, rasterizer) = raster_with([0, 1, 2], PicaCullMode::KeepAll, bottom_row);
        assert_eq!(report.covered_pixels, 7);
        assert_ne!(rasterizer.color_at(0, 7), Some([0, 0, 0, 0]));
        assert_eq!(rasterizer.color_at(0, 6), Some([0, 0, 0, 0]));
    }

    /// Draws the reference triangle with texture unit 0 (Intensity8) mapped
    /// over the whole target and returns the shaded red channel at pixel (1, 6).
    fn textured_red(texture_size: u16, max_level: u32) -> u8 {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        pica.write_register(TEXENV_STAGE_SOURCE_REGISTERS[0], 3 | (3 << 16))
            .unwrap();
        let texture_address = VRAM_BASE + 0x1_0000;
        pica.write_register(REG_TEXUNIT_CONFIG, 1).unwrap();
        pica.write_register(
            0x082,
            (u32::from(texture_size) << 16) | u32::from(texture_size),
        )
        .unwrap();
        pica.write_register(0x083, 0).unwrap();
        pica.write_register(0x084, max_level << 16).unwrap();
        pica.write_register(0x085, texture_address >> 3).unwrap();
        pica.write_register(0x08E, 7).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();

        // Mip chain: each level is filled with a distinct intensity.
        let mut memory = GpuPhysicalMemory::new();
        let mut address = texture_address;
        let mut size = u32::from(texture_size);
        for level in 0..=max_level {
            let bytes = (size.div_ceil(8) * size.div_ceil(8) * 64) as usize;
            memory
                .write(address, &vec![10 + 80 * level as u8; bytes])
                .unwrap();
            address += bytes as u32;
            size = (size / 2).max(1);
        }

        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let mut corners = [
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0; 4]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [1.0; 4]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [1.0; 4]),
        ];
        corners[0].texture_coordinates[0] = [0.0, 0.0];
        corners[1].texture_coordinates[0] = [1.0, 0.0];
        corners[2].texture_coordinates[0] = [0.0, 1.0];
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        rasterizer
            .draw(&draw(corners), &pipeline, &memory, state)
            .unwrap();
        rasterizer.color_at(1, 6).unwrap()[0]
    }

    #[test]
    fn minified_texture_samples_the_mip_level_chosen_by_screen_derivatives() {
        // 8x8 texture on 8 pixels: 1 texel per pixel, level 0 (value 10).
        assert_eq!(textured_red(8, 0), 10);
        // 64x64 on 8 pixels: 8 texels per pixel -> LOD 3 -> level 3 (value 250).
        assert_eq!(textured_red(64, 3), 250);
        // Same minification without stored mip levels stays on level 0.
        assert_eq!(textured_red(64, 0), 10);
        // Fewer stored levels clamp the selection to the last one (level 2).
        assert_eq!(textured_red(64, 2), 170);
    }

    /// Draws the reference triangle `draws` times onto an 8x8 target of the
    /// given color format and returns the pixel at (1, 6).
    fn draw_on_format(
        color_format: u32,
        configure: impl Fn(&mut super::super::Pica200),
        color: [f32; 4],
        mask: [bool; 4],
        draws: usize,
    ) -> [u8; 4] {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        configure(&mut pica);
        let pipeline = pica.fragment_pipeline().unwrap();
        let target = PicaRenderTargetConfig::from_registers(
            VRAM_BASE >> 3,
            color_format,
            0,
            8 | (7 << 12) | (1 << 24),
        )
        .unwrap();
        let memory = GpuPhysicalMemory::new();
        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let corners = [
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], color),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], color),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], color),
        ];
        let draw = draw(corners);
        let mut state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        state.depth_function = DepthFunction::Always;
        state.color_write_mask = mask;
        for _ in 0..draws {
            rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();
        }
        rasterizer.color_at(1, 6).unwrap()
    }

    const FORMAT_RGBA8: u32 = 2;
    const FORMAT_RGB565: u32 = 3 << 16;

    #[test]
    fn written_pixels_are_quantized_to_the_target_format() {
        let color = [100.0 / 255.0, 150.0 / 255.0, 200.0 / 255.0, 0.3];
        let exact = draw_on_format(FORMAT_RGBA8, |_| {}, color, [true; 4], 1);
        assert_eq!(exact, [100, 150, 200, 77]);
        let packed = draw_on_format(FORMAT_RGB565, |_| {}, color, [true; 4], 1);
        assert_eq!(
            packed,
            PicaColorBufferFormat::Rgb565.quantize([100, 150, 200, 77])
        );
        assert_eq!(packed[3], 255);
        assert_ne!(packed[..3], exact[..3]);
    }

    #[test]
    fn repeated_blends_read_back_the_quantized_destination() {
        // Blend: source alpha / one minus source alpha for color and alpha.
        let configure = |pica: &mut super::super::Pica200| {
            pica.write_register(REG_COLOR_OPERATION, 1 << 8).unwrap();
            let factors = 6 | (7 << 4);
            pica.write_register(REG_BLEND_FUNC, (factors << 16) | (factors << 24))
                .unwrap();
        };
        let color = [1.0, 1.0, 1.0, 0.5];
        let format = PicaColorBufferFormat::Rgb565;
        // Reference chain: each draw reads the previous quantized pixel.
        let mut stored = format.quantize([0, 0, 0, 255]);
        for _ in 0..3 {
            let blended = 0.5 + (f32::from(stored[0]) / 255.0) * 0.5;
            stored = format.quantize([(blended * 255.0).round() as u8, 0, 0, 255]);
        }
        let result = draw_on_format(FORMAT_RGB565, configure, color, [true; 4], 3);
        assert_eq!(result[0], stored[0]);
    }

    #[test]
    fn color_write_mask_keeps_masked_channels_of_the_stored_pixel() {
        let color = [100.0 / 255.0, 150.0 / 255.0, 200.0 / 255.0, 1.0];
        let only_red_and_blue =
            draw_on_format(FORMAT_RGBA8, |_| {}, color, [true, false, true, false], 1);
        // Green and alpha keep the initial destination (all zero in fresh memory).
        assert_eq!(only_red_and_blue, [100, 0, 200, 0]);
        let none = draw_on_format(FORMAT_RGBA8, |_| {}, color, [false; 4], 1);
        assert_eq!(none, [0, 0, 0, 0]);
    }

    #[test]
    fn alpha_test_discards_fragments_before_depth_and_color_writes() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        // Enable alpha test with NEVER: every covered fragment is discarded.
        pica.write_register(REG_FRAGOP_ALPHA_TEST, 1).unwrap();
        let pipeline = pica.fragment_pipeline().unwrap();
        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();

        let mut memory = GpuPhysicalMemory::new();
        let mut framebuffer = vec![0u8; 8 * 8 * 4];
        for alpha in framebuffer.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        let mut initial = SoftwareRasterizer::new(8, 8).unwrap();
        initial.load_color_rgba8(&framebuffer).unwrap();
        target.write_rasterizer(&initial, &mut memory).unwrap();

        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let draw = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [0.0, 1.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [0.0, 0.0, 1.0, 1.0]),
        ]);
        let state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        let report = rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();

        assert_eq!(report.covered_pixels, 28);
        assert_eq!(report.alpha_rejected_pixels, 28);
        assert_eq!(report.depth_rejected_pixels, 0);
        assert_eq!(report.shaded_pixels, 0);
        assert_eq!(rasterizer.color_at(1, 6), Some([0, 0, 0, 255]));
        assert_eq!(rasterizer.depth_buffer()[6 * 8 + 1], 1.0);
    }

    #[test]
    fn framebuffer_color_and_depth_write_masks_are_independent() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        let pipeline = pica.fragment_pipeline().unwrap();
        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();

        let mut memory = GpuPhysicalMemory::new();
        let initial_color = [20, 30, 40, 50];
        let mut initial_pixels = vec![0u8; 8 * 8 * 4];
        for pixel in initial_pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&initial_color);
        }
        let mut initial = SoftwareRasterizer::new(8, 8).unwrap();
        initial.load_color_rgba8(&initial_pixels).unwrap();
        target.write_rasterizer(&initial, &mut memory).unwrap();

        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        let source = [200.0 / 255.0, 100.0 / 255.0, 50.0 / 255.0, 1.0];
        let guest_draw = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], source),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], source),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], source),
        ]);
        let mut state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        state.depth_function = DepthFunction::Always;
        state.color_write_mask = [false, true, false, false];
        state.depth_write_enabled = false;

        let report = rasterizer
            .draw(&guest_draw, &pipeline, &memory, state)
            .unwrap();
        assert!(report.shaded_pixels > 0);
        assert_eq!(rasterizer.color_at(1, 6), Some([20, 100, 40, 50]));
        assert_eq!(rasterizer.depth_buffer()[6 * 8 + 1], 1.0);

        state.color_write_mask = [true; 4];
        state.depth_write_enabled = true;
        rasterizer
            .draw(&guest_draw, &pipeline, &memory, state)
            .unwrap();
        assert_eq!(rasterizer.color_at(1, 6), Some([200, 100, 50, 255]));
        assert!((rasterizer.depth_buffer()[6 * 8 + 1] - 0.5).abs() < 1.0e-6);
    }

    #[test]
    fn stencil_fail_replace_then_equal_increment_updates_d24s8_surface() {
        let mut pica = super::super::Pica200::new();
        configure_tev(&mut pica);
        pica.write_register(REG_LOGIC_OP, 3).unwrap();
        pica.write_register(REG_STENCIL_TEST, 1 | (0xFF << 8) | (9 << 16) | (0xFF << 24))
            .unwrap();
        pica.write_register(REG_STENCIL_OP, 2).unwrap(); // stencil fail: replace
        let mut pipeline = pica.fragment_pipeline().unwrap();

        let target =
            PicaRenderTargetConfig::from_registers(VRAM_BASE >> 3, 2, 0, 8 | (7 << 12) | (1 << 24))
                .unwrap();
        let depth_config = PicaDepthBufferConfig {
            address: VRAM_BASE + 0x1000,
            width: 8,
            height: 8,
            format: PicaDepthBufferFormat::D24S8,
            depth_read_enabled: true,
            stencil_read_enabled: true,
            depth_write_enabled: true,
            stencil_write_enabled: true,
        };

        let mut memory = GpuPhysicalMemory::new();
        let initial_pixels = vec![0u8; 8 * 8 * 4];
        let mut initial = SoftwareRasterizer::new(8, 8).unwrap();
        initial.load_color_rgba8(&initial_pixels).unwrap();
        target.write_rasterizer(&initial, &mut memory).unwrap();
        depth_config
            .write_depth_values(&vec![1.0; 64], &mut memory)
            .unwrap();
        depth_config
            .write_stencil_values(&[0; 64], &mut memory)
            .unwrap();

        let mut rasterizer =
            PicaFragmentRasterizer::from_render_target(target, &memory, 1.0).unwrap();
        rasterizer
            .load_depth_buffer(depth_config, &memory, 1.0)
            .unwrap();
        let draw = draw([
            fragment_vertex([-1.0, -1.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            fragment_vertex([1.0, -1.0, -0.5, 1.0], [0.0, 1.0, 0.0, 1.0]),
            fragment_vertex([-1.0, 1.0, -0.5, 1.0], [0.0, 0.0, 1.0, 1.0]),
        ]);
        let mut state = PicaFragmentRasterState::new(
            Matrix4::identity(),
            Viewport::new(0.0, 0.0, 8.0, 8.0).unwrap(),
        );
        state.depth_function = DepthFunction::Always;
        state.depth_write_enabled = false;
        state.depth_format = Some(PicaDepthBufferFormat::D24S8);
        state.stencil_write_enabled = true;

        // First draw fails stencil, but REPLACE writes the reference value 9.
        let rejected = rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();
        assert_eq!(rejected.stencil_rejected_pixels, 28);
        assert_eq!(rejected.shaded_pixels, 0);
        let pixel_index = 6 * 8 + 1;
        assert_eq!(rasterizer.stencil_buffer()[pixel_index], 9);
        assert_eq!(rasterizer.color_at(1, 6), Some([0, 0, 0, 0]));

        rasterizer
            .write_depth_buffer(depth_config, &mut memory)
            .unwrap();
        let stored = depth_config.read_stencil_values(&memory).unwrap().unwrap();
        assert_eq!(stored[pixel_index], 9);

        // Stencil now matches, but depth fails. The depth-fail action increments.
        depth_config
            .write_depth_values(&vec![0.25; 64], &mut memory)
            .unwrap();
        rasterizer
            .load_depth_buffer(depth_config, &memory, 1.0)
            .unwrap();
        pica.write_register(
            REG_STENCIL_TEST,
            1 | (2 << 4) | (0xFF << 8) | (9 << 16) | (0xFF << 24),
        )
        .unwrap();
        pica.write_register(REG_STENCIL_OP, 3 << 4).unwrap();
        pipeline = pica.fragment_pipeline().unwrap();
        state.depth_function = DepthFunction::Less;

        let depth_rejected = rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();
        assert_eq!(depth_rejected.stencil_rejected_pixels, 0);
        assert!(depth_rejected.depth_rejected_pixels > 0);
        assert_eq!(depth_rejected.shaded_pixels, 0);
        assert_eq!(rasterizer.stencil_buffer()[pixel_index], 10);
        assert_eq!(rasterizer.color_at(1, 6), Some([0, 0, 0, 0]));

        rasterizer
            .write_depth_buffer(depth_config, &mut memory)
            .unwrap();
        let stored = depth_config.read_stencil_values(&memory).unwrap().unwrap();
        assert_eq!(stored[pixel_index], 10);

        // An always-passing depth test now runs the depth-pass wrap operation.
        pica.write_register(
            REG_STENCIL_TEST,
            1 | (2 << 4) | (0xFF << 8) | (10 << 16) | (0xFF << 24),
        )
        .unwrap();
        pica.write_register(REG_STENCIL_OP, 6 << 8).unwrap();
        pipeline = pica.fragment_pipeline().unwrap();
        state.depth_function = DepthFunction::Always;

        let accepted = rasterizer.draw(&draw, &pipeline, &memory, state).unwrap();
        assert_eq!(accepted.stencil_rejected_pixels, 0);
        assert_eq!(accepted.shaded_pixels, 28);
        assert_eq!(rasterizer.stencil_buffer()[pixel_index], 11);
        assert_ne!(rasterizer.color_at(1, 6), Some([0, 0, 0, 0]));

        rasterizer
            .write_depth_buffer(depth_config, &mut memory)
            .unwrap();
        let stored = depth_config.read_stencil_values(&memory).unwrap().unwrap();
        assert_eq!(stored[pixel_index], 11);
    }

    #[test]
    fn pica_clip_polygon_preserves_azahar_edge_traversal_order() {
        let polygon = vec![
            ClipVertex {
                varying: fragment_vertex([0.0, 0.0, 0.0, 1.0], [1.0; 4]),
            },
            ClipVertex {
                varying: fragment_vertex([0.5, 0.4, 0.0, 1.0], [1.0; 4]),
            },
            ClipVertex {
                varying: fragment_vertex([-2.0, 0.8, 0.0, 1.0], [1.0; 4]),
            },
        ];

        let clipped = clip_polygon(polygon, PicaClipPlane::Left).unwrap();
        let positions = clipped
            .iter()
            .map(|vertex| vertex.varying.clip_position)
            .collect::<Vec<_>>();
        assert_eq!(
            positions,
            [
                [0.0, 0.0, 0.0, 1.0],
                [0.5, 0.4, 0.0, 1.0],
                [-1.0, 0.64, 0.0, 1.0],
                [-1.0, 0.4, 0.0, 1.0],
            ]
        );
    }

    #[test]
    fn custom_pica_clip_polygon_preserves_azahar_edge_traversal_order() {
        let polygon = vec![
            ClipVertex {
                varying: fragment_vertex([2.0, 0.0, 0.0, 1.0], [1.0; 4]),
            },
            ClipVertex {
                varying: fragment_vertex([1.0, 1.0, 0.0, 1.0], [1.0; 4]),
            },
            ClipVertex {
                varying: fragment_vertex([-1.0, 6.0, 0.0, 1.0], [1.0; 4]),
            },
        ];

        let clipped = clip_pica_plane(polygon, [1.0, 0.0, 0.0, 0.0]).unwrap();
        let positions = clipped
            .iter()
            .map(|vertex| vertex.varying.clip_position)
            .collect::<Vec<_>>();
        assert_eq!(
            positions,
            [
                [2.0, 0.0, 0.0, 1.0],
                [1.0, 1.0, 0.0, 1.0],
                [0.0, 3.5, 0.0, 1.0],
                [0.0, 4.0, 0.0, 1.0],
            ]
        );
    }

    #[test]
    fn custom_pica_clip_plane_intersection_uses_the_unshifted_plane() {
        let first = ClipVertex {
            varying: fragment_vertex([-1.0e-8, 0.0, 0.0, 1.0], [0.0; 4]),
        };
        let second = ClipVertex {
            varying: fragment_vertex([-2.0e-8, 0.0, 0.0, 1.0], [1.0; 4]),
        };

        let clipped = clip_pica_plane(vec![first, second], [1.0, 0.0, 0.0, 0.0]);
        assert!(clipped.is_ok());
    }

    #[test]
    fn custom_pica_clip_plane_interpolates_fragment_varyings() {
        let polygon = vec![
            ClipVertex {
                varying: fragment_vertex([-1.0, 0.0, -0.5, 1.0], [1.0, 0.0, 0.0, 1.0]),
            },
            ClipVertex {
                varying: fragment_vertex([1.0, -0.5, -0.5, 1.0], [0.0, 1.0, 0.0, 1.0]),
            },
            ClipVertex {
                varying: fragment_vertex([1.0, 0.5, -0.5, 1.0], [0.0, 0.0, 1.0, 1.0]),
            },
        ];

        let clipped = clip_pica_plane(polygon, [1.0, 0.0, 0.0, 0.0]).unwrap();
        assert_eq!(clipped.len(), 4);
        assert!(clipped.iter().all(|vertex| {
            vertex.varying.clip_position[0] >= -PICA_CLIP_PLANE_EPSILON - 1.0e-6
        }));
        assert!(clipped.iter().any(|vertex| {
            vertex.varying.clip_position[0].abs() <= 1.0e-6
                && vertex.varying.primary_color[0] > 0.0
                && vertex.varying.primary_color[1] > 0.0
        }));
    }

    #[test]
    fn clipping_interpolates_texture_coordinates_with_vertex_outputs() {
        let first = ClipVertex {
            varying: PicaFragmentVertex {
                clip_position: [-2.0, 0.0, -0.5, 1.0],
                primary_color: [0.0; 4],
                fragment_primary_color: [1.0; 4],
                fragment_secondary_color: [0.0; 4],
                texture_coordinates: [[0.0, 0.0]; 3],
                texcoord0_w: 1.0,
                quaternion: [0.0, 0.0, 0.0, 1.0],
                view: [0.0, 0.0, 1.0],
            },
        };
        let second = ClipVertex {
            varying: PicaFragmentVertex {
                clip_position: [0.0, 0.0, -0.5, 1.0],
                primary_color: [1.0; 4],
                fragment_primary_color: [1.0; 4],
                fragment_secondary_color: [0.0; 4],
                texture_coordinates: [[1.0, 0.0]; 3],
                texcoord0_w: 1.0,
                quaternion: [0.0, 0.0, 0.0, 1.0],
                view: [0.0, 0.0, 1.0],
            },
        };
        let clipped = first.interpolate(second, 0.5);
        assert_eq!(clipped.varying.clip_position[0], -1.0);
        assert_eq!(clipped.varying.primary_color, [0.5; 4]);
        assert_eq!(clipped.varying.texture_coordinates[0], [0.5, 0.0]);
    }
}
