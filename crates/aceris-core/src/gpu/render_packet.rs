//! Backend-neutral snapshots for individual PICA200 draw submissions.
//!
//! A packet owns the guest state captured at one DRAW trigger. It contains both
//! the uploaded programmable stages and the software-resolved vertices used by
//! the reference renderer, so a future host renderer can translate the same
//! snapshot without rereading mutable PICA registers.

use super::{
    DepthFunction, GpuPhysicalMemory, Matrix4, Pica200, PicaDepthBufferConfig,
    PicaDepthBufferError, PicaDepthBufferFormat, PicaDepthBuffering, PicaDepthMap, PicaDepthMode,
    PicaDrawExecError, PicaDrawKind, PicaDrawRequest, PicaDrawVertexInputBatch, PicaFragmentDraw,
    PicaFragmentDrawError, PicaFragmentPipeline, PicaFragmentPipelineError,
    PicaFragmentRasterState, PicaFragmentVertexDefaults, PicaGeometryShaderProgram,
    PicaImmediateVertex, PicaOutputMapError, PicaPrimitiveMode, PicaRenderSettings,
    PicaRenderTargetConfig, PicaRenderTargetError, PicaShadedDraw, PicaShadedVertex,
    PicaVertexInputState, PicaVertexOutputMap, PicaVertexShaderInputState, PicaVertexShaderProgram,
    SHADER_OUTPUT_REGISTERS, VertexInputError, VertexShaderInputError, Viewport,
};

/// Guest-memory resource descriptors for a native texture uploader.
///
/// Addresses are emulated physical addresses, never host pointers. A backend
/// must fetch bytes through the Aceris GPU memory contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PicaDrawResourceBindings {
    pub texture_units: [super::PicaTextureUnit; 3],
    pub texture0_type: super::PicaTextureType,
    pub cube_face_addresses: Option<[u32; 6]>,
    pub shadow_texture: Option<super::PicaShadowTexture>,
    pub procedural_texture_enabled: bool,
}

impl PicaDrawResourceBindings {
    pub(crate) fn from_pipeline(pipeline: &PicaFragmentPipeline) -> Self {
        Self {
            texture_units: *pipeline.texture_units(),
            texture0_type: pipeline.texture0_type(),
            cube_face_addresses: pipeline.cube_face_addresses(),
            shadow_texture: pipeline.shadow_texture(),
            procedural_texture_enabled: pipeline.procedural_texture_enabled(),
        }
    }
}

/// Complete, API-independent state needed to execute one guest PICA draw.
///
/// All fields are private and exposed through shared references or copied
/// scalar/config values. The packet owns its buffers and shader snapshots; it
/// does not borrow the mutable PICA register file or guest memory.
#[derive(Clone, Debug)]
pub struct PicaRenderDrawPacket {
    request: PicaDrawRequest,
    render_target: PicaRenderTargetConfig,
    depth_target: Option<PicaDepthBufferConfig>,
    resolved_physical_byte_base: u32,
    vertex_input: PicaVertexInputState,
    vertex_shader_input: PicaVertexShaderInputState,
    vertex_shader_entrypoint: usize,
    vertex_shader: PicaVertexShaderProgram,
    geometry_shader: Option<PicaGeometryShaderProgram>,
    vertex_shader_inputs: Option<PicaDrawVertexInputBatch>,
    shaded_draw: PicaShadedDraw,
    vertex_shader_reference_executed: bool,
    output_map: PicaVertexOutputMap,
    fragment_draw: PicaFragmentDraw,
    fragment_pipeline: PicaFragmentPipeline,
    vertex_defaults: PicaFragmentVertexDefaults,
    raster_state: PicaFragmentRasterState,
}

/// Failure while capturing one complete backend-neutral PICA draw packet.
#[derive(Clone, Debug, PartialEq)]
pub enum PicaRenderDrawPacketError {
    Target(PicaRenderTargetError),
    DepthBuffer(PicaDepthBufferError),
    VertexInput(VertexInputError),
    ShaderInput(VertexShaderInputError),
    Pipeline(PicaFragmentPipelineError),
    OutputMap(PicaOutputMapError),
    Draw(PicaDrawExecError),
    FragmentDraw(PicaFragmentDrawError),
    InvalidViewport,
    StencilBufferRequired,
    StencilReadDisabled,
}

impl std::fmt::Display for PicaRenderDrawPacketError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Target(error) => write!(formatter, "render target snapshot failed: {error}"),
            Self::DepthBuffer(error) => write!(formatter, "depth target snapshot failed: {error}"),
            Self::VertexInput(error) => write!(formatter, "vertex input snapshot failed: {error}"),
            Self::ShaderInput(error) => {
                write!(formatter, "vertex shader input snapshot failed: {error}")
            }
            Self::Pipeline(error) => {
                write!(formatter, "fragment pipeline snapshot failed: {error}")
            }
            Self::OutputMap(error) => {
                write!(formatter, "vertex output map snapshot failed: {error}")
            }
            Self::Draw(error) => write!(formatter, "PICA vertex draw failed: {error}"),
            Self::FragmentDraw(error) => {
                write!(formatter, "fragment draw preparation failed: {error}")
            }
            Self::InvalidViewport => formatter.write_str("PICA viewport is invalid"),
            Self::StencilBufferRequired => {
                formatter.write_str("PICA stencil testing requires a physical D24S8 depth buffer")
            }
            Self::StencilReadDisabled => {
                formatter.write_str("PICA stencil testing requires stencil-buffer read access")
            }
        }
    }
}

impl std::error::Error for PicaRenderDrawPacketError {}

/// Backend-neutral contract for executing the programmable PICA vertex stage.
///
/// Implementations receive an immutable draw snapshot and must return exactly
/// one output record for every captured source vertex, preserving source order
/// and triangle topology. The core validates that contract before accepting the
/// result and always retains its CPU interpreter as a fallback.
pub trait PicaVertexShaderExecutor: std::fmt::Debug {
    fn execute(&mut self, packet: &PicaRenderDrawPacket) -> Result<PicaShadedDraw, String>;
}

impl PicaRenderDrawPacket {
    /// Captures all state for one DRAW trigger without retaining mutable guest references.
    pub fn capture(
        pica: &Pica200,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        settings: PicaRenderSettings,
    ) -> Result<Self, PicaRenderDrawPacketError> {
        Self::capture_internal(
            pica,
            request,
            memory,
            resolved_physical_byte_base,
            settings,
            true,
            None,
        )
    }

    /// Captures a non-geometry draw without executing its vertex shader on the
    /// CPU. The packet retains the raw input batch and a topology-only
    /// placeholder; a host backend must replace the placeholder with actual
    /// vertex outputs before rasterization.
    ///
    /// This keeps the core independent from host GPU APIs. Unsupported shaders
    /// should be executed by the CPU using `vertex_shader_inputs()`.
    pub fn capture_for_vertex_compute(
        pica: &Pica200,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        settings: PicaRenderSettings,
    ) -> Result<Self, PicaRenderDrawPacketError> {
        if request.primitive_mode == super::PicaPrimitiveMode::GeometryPrimitive {
            return Err(PicaRenderDrawPacketError::Draw(
                PicaDrawExecError::GeometryShaderInputBatchUnsupported,
            ));
        }
        Self::capture_internal(
            pica,
            request,
            memory,
            resolved_physical_byte_base,
            settings,
            false,
            None,
        )
    }

    /// Captures one batch of immediate-mode vertices as a draw packet.
    ///
    /// The packet carries a synthetic array-draw request whose topology comes
    /// from GPUREG_PRIMITIVE_CONFIG and whose vertex count is the batch size.
    /// Vertices are shaded by the CPU reference interpreter; no guest vertex
    /// memory is read, so no vertex base address is needed.
    pub fn capture_immediate(
        pica: &Pica200,
        vertices: &[PicaImmediateVertex],
        memory: &GpuPhysicalMemory,
        settings: PicaRenderSettings,
    ) -> Result<Self, PicaRenderDrawPacketError> {
        let raw_primitive_config = pica.register(super::REG_PRIMITIVE_CONFIG).unwrap_or(0);
        let request = PicaDrawRequest {
            kind: PicaDrawKind::Arrays,
            primitive_mode: PicaPrimitiveMode::from_register(raw_primitive_config),
            raw_primitive_config,
            vertex_count: u32::try_from(vertices.len()).unwrap_or(u32::MAX),
            raw_vertex_offset: 0,
            index_buffer: super::IndexBufferLayout::from_register(0),
            trigger_value: 0,
            sequence: 0,
        };
        Self::capture_internal(pica, &request, memory, 0, settings, true, Some(vertices))
    }

    fn capture_internal(
        pica: &Pica200,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        settings: PicaRenderSettings,
        execute_reference_shader: bool,
        immediate: Option<&[PicaImmediateVertex]>,
    ) -> Result<Self, PicaRenderDrawPacketError> {
        let render_target = pica
            .render_target_config()
            .map_err(PicaRenderDrawPacketError::Target)?;
        let depth_target =
            PicaDepthBufferConfig::from_pica(pica, render_target.width, render_target.height)
                .map_err(PicaRenderDrawPacketError::DepthBuffer)?;

        let vertex_input = pica
            .vertex_input_state()
            .map_err(PicaRenderDrawPacketError::VertexInput)?;
        let vertex_shader_input = pica
            .vertex_shader_input_state()
            .map_err(PicaRenderDrawPacketError::ShaderInput)?;
        let vertex_shader_entrypoint = pica.vertex_shader_entrypoint();
        let vertex_shader = pica.vertex_shader_program();
        let geometry_shader = (request.primitive_mode
            == super::PicaPrimitiveMode::GeometryPrimitive)
            .then(|| pica.geometry_shader_program());

        let fragment_pipeline = pica
            .fragment_pipeline()
            .map_err(PicaRenderDrawPacketError::Pipeline)?;
        let output_map = pica
            .vertex_output_map()
            .map_err(PicaRenderDrawPacketError::OutputMap)?;

        let stencil_state = fragment_pipeline.stencil_state();
        if stencil_state.enabled {
            let depth = depth_target
                .filter(|depth| depth.format == PicaDepthBufferFormat::D24S8)
                .ok_or(PicaRenderDrawPacketError::StencilBufferRequired)?;
            if !depth.stencil_read_enabled {
                return Err(PicaRenderDrawPacketError::StencilReadDisabled);
            }
        }

        // Capture the raw shader inputs once, before any later guest command
        // can overwrite the live vertex registers or memory mappings.
        let vertex_shader_inputs = if geometry_shader.is_some() || immediate.is_some() {
            None
        } else {
            Some(
                pica.fetch_draw_vertex_shader_inputs(request, memory, resolved_physical_byte_base)
                    .map_err(PicaRenderDrawPacketError::Draw)?,
            )
        };
        let (shaded_draw, vertex_shader_reference_executed) = match &vertex_shader_inputs {
            Some(inputs) if execute_reference_shader => (
                inputs
                    .shade_reference(&vertex_shader, vertex_shader_entrypoint)
                    .map_err(PicaRenderDrawPacketError::Draw)?,
                true,
            ),
            Some(inputs) => (
                PicaShadedDraw {
                    vertices: inputs
                        .vertices()
                        .iter()
                        .map(|vertex| PicaShadedVertex {
                            source_index: vertex.source_index(),
                            outputs: [[0.0; 4]; SHADER_OUTPUT_REGISTERS],
                        })
                        .collect(),
                    triangles: inputs.triangles().to_vec(),
                    executed_instructions: 0,
                },
                false,
            ),
            None => (
                match immediate {
                    Some(vertices) => pica.shade_immediate_vertices(
                        vertices,
                        &vertex_shader,
                        vertex_shader_entrypoint,
                    ),
                    None => pica.shade_draw(
                        request,
                        memory,
                        resolved_physical_byte_base,
                        &vertex_shader,
                        vertex_shader_entrypoint,
                    ),
                }
                .map_err(PicaRenderDrawPacketError::Draw)?,
                true,
            ),
        };
        let vertex_defaults = PicaFragmentVertexDefaults {
            primary_color: settings
                .default_color
                .map(|channel| f32::from(channel) / 255.0),
            texture_coordinates: [[0.0; 2]; 3],
        };
        let fragment_draw = PicaFragmentDraw::from_shaded_draw(
            &shaded_draw,
            &output_map,
            vertex_defaults.primary_color,
            vertex_defaults.texture_coordinates,
        )
        .map_err(PicaRenderDrawPacketError::FragmentDraw)?;

        let guest_viewport = pica.viewport_state();
        let viewport_width = guest_viewport.half_width * 2.0;
        let viewport_height = guest_viewport.half_height * 2.0;
        let flip_viewport = render_target.vertical_flip_enabled;
        let viewport_top = if flip_viewport {
            f32::from(guest_viewport.origin_y)
        } else {
            render_target.height as f32 - (f32::from(guest_viewport.origin_y) + viewport_height)
        };
        let viewport = Viewport::new(
            f32::from(guest_viewport.origin_x),
            viewport_top,
            viewport_width,
            viewport_height,
        )
        .map_err(|_| PicaRenderDrawPacketError::InvalidViewport)?;

        let guest_depth = pica.depth_state();
        let depth_map = PicaDepthMap {
            scale: guest_depth.scale,
            offset: guest_depth.offset,
            mode: match guest_depth.buffering {
                PicaDepthBuffering::WBuffer => PicaDepthMode::WBuffer,
                PicaDepthBuffering::ZBuffer => PicaDepthMode::ZBuffer,
            },
        };
        let depth_test = pica.depth_test_state();
        let depth_function = if depth_test.enabled {
            depth_test.function
        } else {
            DepthFunction::Always
        };

        let depth_color_mask = pica.register(super::REG_DEPTH_COLOR_MASK).unwrap_or(0);
        let color_buffer_write = pica.register(super::REG_COLORBUFFER_WRITE).unwrap_or(0) & 0xF;
        let depth_buffer_write = pica.register(super::REG_DEPTHBUFFER_WRITE).unwrap_or(0);
        let color_write_mask = [
            depth_color_mask & (1 << 8) != 0 && color_buffer_write & (1 << 0) != 0,
            depth_color_mask & (1 << 9) != 0 && color_buffer_write & (1 << 1) != 0,
            depth_color_mask & (1 << 10) != 0 && color_buffer_write & (1 << 2) != 0,
            depth_color_mask & (1 << 11) != 0 && color_buffer_write & (1 << 3) != 0,
        ];
        let depth_write_enabled = depth_color_mask & (1 << 12) != 0
            && depth_buffer_write & (1 << 1) != 0
            && depth_target.is_some_and(|depth| depth.depth_write_enabled);
        let clip_plane = pica.clip_plane_state();
        let raster_state = PicaFragmentRasterState {
            transform: Matrix4::identity(),
            viewport,
            depth_function,
            color_write_mask,
            depth_write_enabled,
            stencil_write_enabled: depth_target.is_some_and(|depth| depth.stencil_write_enabled),
            depth_format: depth_target.map(|depth| depth.format),
            depth_map: Some(depth_map),
            pica_clip_plane: clip_plane.enabled.then(|| clip_plane.coefficients()),
            minifying: [false; 3],
            cull_mode: pica.cull_mode(),
            flip_viewport,
            scissor: pica.scissor_state(),
        };

        Ok(Self {
            request: *request,
            render_target,
            depth_target,
            resolved_physical_byte_base,
            vertex_input,
            vertex_shader_input,
            vertex_shader_entrypoint,
            vertex_shader,
            geometry_shader,
            vertex_shader_inputs,
            shaded_draw,
            vertex_shader_reference_executed,
            output_map,
            fragment_draw,
            fragment_pipeline,
            vertex_defaults,
            raster_state,
        })
    }

    pub const fn request(&self) -> &PicaDrawRequest {
        &self.request
    }

    pub const fn render_target(&self) -> PicaRenderTargetConfig {
        self.render_target
    }

    pub const fn depth_target(&self) -> Option<PicaDepthBufferConfig> {
        self.depth_target
    }

    pub const fn resolved_physical_byte_base(&self) -> u32 {
        self.resolved_physical_byte_base
    }

    pub fn vertex_input(&self) -> &PicaVertexInputState {
        &self.vertex_input
    }

    pub fn vertex_shader_input(&self) -> &PicaVertexShaderInputState {
        &self.vertex_shader_input
    }

    pub const fn vertex_shader_entrypoint(&self) -> usize {
        self.vertex_shader_entrypoint
    }

    pub fn vertex_shader(&self) -> &PicaVertexShaderProgram {
        &self.vertex_shader
    }

    pub fn geometry_shader(&self) -> Option<&PicaGeometryShaderProgram> {
        self.geometry_shader.as_ref()
    }

    /// Sparse VSH input batch for non-geometry draws; geometry draws use the
    /// separate VSH-to-GSH protocol and therefore return None here.
    pub fn vertex_shader_inputs(&self) -> Option<&PicaDrawVertexInputBatch> {
        self.vertex_shader_inputs.as_ref()
    }

    pub fn shaded_draw(&self) -> &PicaShadedDraw {
        &self.shaded_draw
    }

    /// Whether the packet's vertex outputs came from the CPU reference shader.
    /// A packet captured for host compute exposes topology-only placeholder
    /// outputs until its backend supplies a replacement fragment draw.
    pub const fn vertex_shader_reference_executed(&self) -> bool {
        self.vertex_shader_reference_executed
    }

    pub fn output_map(&self) -> &PicaVertexOutputMap {
        &self.output_map
    }

    pub fn fragment_draw(&self) -> &PicaFragmentDraw {
        &self.fragment_draw
    }

    pub fn fragment_pipeline(&self) -> &PicaFragmentPipeline {
        &self.fragment_pipeline
    }

    pub const fn vertex_defaults(&self) -> PicaFragmentVertexDefaults {
        self.vertex_defaults
    }

    pub const fn raster_state(&self) -> PicaFragmentRasterState {
        self.raster_state
    }
}
