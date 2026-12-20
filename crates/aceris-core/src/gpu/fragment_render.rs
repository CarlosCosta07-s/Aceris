//! Persistent PICA200 fragment-stage render session.
//!
//! This backend is selected explicitly by the System fragment-rendering
//! switch. It consumes the same guest draw triggers and physical vertex-base
//! resolver as the reference renderer, but routes each draw through PICA
//! clipping, perspective-correct varyings, texture fetch, TEV, alpha/depth
//! tests, blending and the existing tiled render-target codec.

use super::texture::{PicaTextureCache, PicaTextureCacheStats};
use super::{
    GpuPhysicalMemory, Pica200, PicaCommandListReport, PicaCommandListRunError,
    PicaDepthBufferConfig, PicaDepthBufferError, PicaDrawExecError, PicaDrawRequest,
    PicaFragmentDraw, PicaFragmentPipelineError, PicaFragmentRasterError,
    PicaFragmentRasterReport, PicaFragmentRasterizer, PicaImmediateVertex, PicaListEvent,
    PicaOutputMapError,
    PicaRenderDrawPacket, PicaRenderDrawPacketError, PicaRenderReport, PicaRenderSettings,
    PicaRenderTargetConfig, PicaRenderTargetError, PicaVertexShaderExecutor,
};

/// Failure while drawing through the PICA fragment-stage backend.
#[derive(Clone, Debug, PartialEq)]
pub enum PicaFragmentRenderSessionError {
    Target(PicaRenderTargetError),
    Rasterizer(PicaFragmentRasterError),
    Draw(PicaDrawExecError),
    OutputMap(PicaOutputMapError),
    Pipeline(PicaFragmentPipelineError),
    DepthBuffer(PicaDepthBufferError),
    StencilBufferRequired,
    StencilReadDisabled,
    UnresolvedVertexBase,
}

impl std::fmt::Display for PicaFragmentRenderSessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Target(error) => write!(formatter, "fragment render target failed: {error}"),
            Self::Rasterizer(error) => write!(formatter, "fragment rasterizer failed: {error}"),
            Self::Draw(error) => write!(formatter, "vertex draw failed: {error}"),
            Self::OutputMap(error) => write!(formatter, "vertex output map failed: {error}"),
            Self::Pipeline(error) => write!(formatter, "fragment pipeline failed: {error}"),
            Self::DepthBuffer(error) => write!(formatter, "physical depth buffer failed: {error}"),
            Self::StencilBufferRequired => {
                formatter.write_str("PICA stencil testing requires a physical D24S8 depth buffer")
            }
            Self::StencilReadDisabled => {
                formatter.write_str("PICA stencil testing requires stencil-buffer read access")
            }
            Self::UnresolvedVertexBase => {
                formatter.write_str("vertex base address was not resolved")
            }
        }
    }
}

impl From<PicaRenderDrawPacketError> for PicaFragmentRenderSessionError {
    fn from(error: PicaRenderDrawPacketError) -> Self {
        match error {
            PicaRenderDrawPacketError::Target(error) => Self::Target(error),
            PicaRenderDrawPacketError::DepthBuffer(error) => Self::DepthBuffer(error),
            PicaRenderDrawPacketError::VertexInput(error) => {
                Self::Draw(PicaDrawExecError::Vertex(error))
            }
            PicaRenderDrawPacketError::ShaderInput(error) => {
                Self::Draw(PicaDrawExecError::ShaderInput(error))
            }
            PicaRenderDrawPacketError::Pipeline(error) => Self::Pipeline(error),
            PicaRenderDrawPacketError::OutputMap(error) => Self::OutputMap(error),
            PicaRenderDrawPacketError::Draw(error) => Self::Draw(error),
            PicaRenderDrawPacketError::FragmentDraw(error) => {
                Self::Rasterizer(PicaFragmentRasterError::Draw(error))
            }
            PicaRenderDrawPacketError::InvalidViewport => {
                Self::Rasterizer(PicaFragmentRasterError::InvalidViewport)
            }
            PicaRenderDrawPacketError::StencilBufferRequired => Self::StencilBufferRequired,
            PicaRenderDrawPacketError::StencilReadDisabled => Self::StencilReadDisabled,
        }
    }
}

impl std::error::Error for PicaFragmentRenderSessionError {}

/// Keeps PICA fragment color/depth state across guest GSP command lists.
#[derive(Debug)]
pub struct PicaFragmentRenderSession {
    settings: PicaRenderSettings,
    /// Decoded texture tiles reused across draws until shared physical memory changes.
    texture_cache: PicaTextureCache,
    active: Option<(
        PicaRenderTargetConfig,
        Option<PicaDepthBufferConfig>,
        PicaFragmentRasterizer,
    )>,
    dirty: bool,
    reload_on_next_draw: bool,
    totals: PicaRenderReport,
    draws_rendered: u64,
    /// When set, a draw that fails (unsupported geometry-shader primitive,
    /// texture type, malformed state) is skipped and counted instead of
    /// aborting the rest of the command list.
    skip_failed_draws: bool,
    skipped_draws: u64,
    skipped_reasons: std::collections::BTreeSet<String>,
    vertex_backend_draws: u64,
    vertex_backend_fallbacks: u64,
    vertex_backend_failure_reasons: std::collections::BTreeSet<String>,
}

/// Distinct skip reasons kept for diagnostics.
const MAX_SKIPPED_REASONS: usize = 32;

impl PicaFragmentRenderSession {
    pub fn new(settings: PicaRenderSettings) -> Self {
        Self {
            settings,
            texture_cache: PicaTextureCache::default(),
            active: None,
            dirty: false,
            reload_on_next_draw: true,
            totals: PicaRenderReport::default(),
            draws_rendered: 0,
            skip_failed_draws: false,
            skipped_draws: 0,
            skipped_reasons: std::collections::BTreeSet::new(),
            vertex_backend_draws: 0,
            vertex_backend_fallbacks: 0,
            vertex_backend_failure_reasons: std::collections::BTreeSet::new(),
        }
    }

    /// Skips failing draws instead of stopping the command list (see field docs).
    pub fn set_skip_failed_draws(&mut self, skip: bool) {
        self.skip_failed_draws = skip;
    }

    /// Number of draws skipped because they could not be rendered.
    pub fn skipped_draws(&self) -> u64 {
        self.skipped_draws
    }

    /// Takes the distinct reasons recorded for skipped draws.
    pub fn take_skipped_reasons(&mut self) -> Vec<String> {
        std::mem::take(&mut self.skipped_reasons)
            .into_iter()
            .collect()
    }

    pub fn totals(&self) -> PicaRenderReport {
        self.totals
    }

    pub fn draws_rendered(&self) -> u64 {
        self.draws_rendered
    }

    /// Cumulative cache metrics for this persistent PICA render session.
    pub fn texture_cache_stats(&self) -> PicaTextureCacheStats {
        self.texture_cache.stats()
    }

    /// Number of draws successfully executed by an injected vertex backend.
    pub fn vertex_backend_draws(&self) -> u64 {
        self.vertex_backend_draws
    }

    /// Number of draws that used the CPU vertex interpreter after backend failure.
    pub fn vertex_backend_fallbacks(&self) -> u64 {
        self.vertex_backend_fallbacks
    }

    /// Takes distinct reasons why the injected vertex backend fell back to CPU.
    pub fn take_vertex_backend_failure_reasons(&mut self) -> Vec<String> {
        std::mem::take(&mut self.vertex_backend_failure_reasons)
            .into_iter()
            .collect()
    }

    /// Executes one guest draw using the live PICA register state.
    pub fn draw(
        &mut self,
        pica: &Pica200,
        request: &PicaDrawRequest,
        memory: &mut GpuPhysicalMemory,
        vertex_base: Option<u32>,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        let vertex_base =
            vertex_base.ok_or(PicaFragmentRenderSessionError::UnresolvedVertexBase)?;
        let packet =
            PicaRenderDrawPacket::capture(pica, request, memory, vertex_base, self.settings)?;
        let executed_instructions = packet.shaded_draw().executed_instructions;
        self.draw_packet_with_fragment_draw(
            &packet,
            packet.fragment_draw(),
            executed_instructions,
            memory,
        )
    }

    /// Draws one batch of immediate-mode vertices with the live PICA state.
    ///
    /// Always uses the CPU vertex interpreter. A batch with fewer than three
    /// vertices cannot form a triangle in any topology and is ignored.
    pub fn draw_immediate(
        &mut self,
        pica: &Pica200,
        vertices: &[PicaImmediateVertex],
        memory: &mut GpuPhysicalMemory,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        if vertices.len() < 3 {
            return Ok(PicaRenderReport::default());
        }
        let packet =
            PicaRenderDrawPacket::capture_immediate(pica, vertices, memory, self.settings)?;
        let executed_instructions = packet.shaded_draw().executed_instructions;
        self.draw_packet_with_fragment_draw(
            &packet,
            packet.fragment_draw(),
            executed_instructions,
            memory,
        )
    }

    /// Executes a draw through an injected programmable vertex backend.
    ///
    /// Geometry-shader draws retain the CPU path. For other topologies, this
    /// captures inputs without running the CPU vertex interpreter, validates
    /// the backend's returned vertex order/topology, and falls back to the CPU
    /// interpreter if the backend rejects or fails the shader.
    pub fn draw_with_vertex_shader_executor(
        &mut self,
        pica: &Pica200,
        request: &PicaDrawRequest,
        memory: &mut GpuPhysicalMemory,
        vertex_base: Option<u32>,
        executor: &mut dyn PicaVertexShaderExecutor,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        let vertex_base =
            vertex_base.ok_or(PicaFragmentRenderSessionError::UnresolvedVertexBase)?;
        if request.primitive_mode == super::PicaPrimitiveMode::GeometryPrimitive {
            let report = self.draw(pica, request, memory, Some(vertex_base))?;
            self.vertex_backend_fallbacks = self.vertex_backend_fallbacks.saturating_add(1);
            return Ok(report);
        }

        let packet = PicaRenderDrawPacket::capture_for_vertex_compute(
            pica,
            request,
            memory,
            vertex_base,
            self.settings,
        )?;
        let inputs = packet
            .vertex_shader_inputs()
            .ok_or_else(|| PicaFragmentRenderSessionError::Draw(
                PicaDrawExecError::GeometryShaderInputBatchUnsupported,
            ))?;

        let expected_source_indices = inputs
            .vertices()
            .iter()
            .map(|vertex| vertex.source_index())
            .collect::<Vec<_>>();
        let backend_result = executor.execute(&packet).and_then(|shaded| {
            validate_vertex_backend_output(
                &expected_source_indices,
                inputs.triangles(),
                shaded,
            )
        });

        let (shaded, used_backend) = match backend_result {
            Ok(shaded) => (shaded, true),
            Err(reason) => {
                if self.vertex_backend_failure_reasons.len() < MAX_SKIPPED_REASONS {
                    self.vertex_backend_failure_reasons.insert(reason);
                }
                (
                    inputs
                        .shade_reference(packet.vertex_shader(), packet.vertex_shader_entrypoint())
                        .map_err(PicaFragmentRenderSessionError::Draw)?,
                    false,
                )
            }
        };
        let fragment_draw = PicaFragmentDraw::from_shaded_draw(
            &shaded,
            packet.output_map(),
            packet.vertex_defaults().primary_color,
            packet.vertex_defaults().texture_coordinates,
        )
        .map_err(|error| {
            PicaFragmentRenderSessionError::Rasterizer(PicaFragmentRasterError::Draw(error))
        })?;
        let report = self.draw_packet_with_fragment_draw(
            &packet,
            &fragment_draw,
            shaded.executed_instructions,
            memory,
        )?;
        if used_backend {
            self.vertex_backend_draws = self.vertex_backend_draws.saturating_add(1);
        } else {
            self.vertex_backend_fallbacks = self.vertex_backend_fallbacks.saturating_add(1);
        }
        Ok(report)
    }

    /// Renders a captured draw packet using the supplied fragment-stage vertices.
    ///
    /// Host backends can provide vertices produced by another vertex executor,
    /// while this session continues to own clipping, rasterization, textures,
    /// TEV, depth, blending and render-target persistence. No host graphics API
    /// dependency is introduced into the emulation core.
    pub fn draw_packet_with_fragment_draw(
        &mut self,
        packet: &PicaRenderDrawPacket,
        fragment_draw: &PicaFragmentDraw,
        executed_instructions: u64,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        let config = packet.render_target();
        let depth_config = packet.depth_target();
        let target_changed = self.select_target(config, depth_config, memory)?;
        if self.reload_on_next_draw {
            if !target_changed {
                let rasterizer = Self::load_target(config, depth_config, memory)?;
                self.active = Some((config, depth_config, rasterizer));
            }
            self.reload_on_next_draw = false;
        }

        let rasterizer = &mut self
            .active
            .as_mut()
            .expect("render target was selected above")
            .2;
        // The CPU reference renderer and future host backends consume the same
        // immutable draw packet; the guest register file is not reread here.
        self.dirty = true;
        let mut fragment_report = rasterizer
            .draw_with_texture_cache(
                fragment_draw,
                packet.fragment_pipeline(),
                memory,
                packet.raster_state(),
                &mut self.texture_cache,
            )
            .map_err(PicaFragmentRenderSessionError::Rasterizer)?;
        fragment_report.executed_instructions = executed_instructions;

        let report = render_report(fragment_report);
        self.draws_rendered = self.draws_rendered.saturating_add(1);
        self.totals.triangles_submitted = self
            .totals
            .triangles_submitted
            .saturating_add(report.triangles_submitted);
        self.totals.output_triangles = self
            .totals
            .output_triangles
            .saturating_add(report.output_triangles);
        self.totals.pixels_written = self
            .totals
            .pixels_written
            .saturating_add(report.pixels_written);
        self.totals.alpha_rejected_pixels = self
            .totals
            .alpha_rejected_pixels
            .saturating_add(report.alpha_rejected_pixels);
        self.totals.depth_rejected_pixels = self
            .totals
            .depth_rejected_pixels
            .saturating_add(report.depth_rejected_pixels);
        self.totals.stencil_rejected_pixels = self
            .totals
            .stencil_rejected_pixels
            .saturating_add(report.stencil_rejected_pixels);
        self.totals.executed_instructions = self
            .totals
            .executed_instructions
            .saturating_add(report.executed_instructions);
        Ok(report)
    }

    /// Executes a command list using an injected vertex backend when possible.
    pub fn execute_command_list_with_vertex_shader_executor(
        &mut self,
        pica: &mut Pica200,
        words: &[u32],
        memory: &mut GpuPhysicalMemory,
        mut resolve_vertex_base: impl FnMut(&Pica200, &PicaDrawRequest) -> Option<u32>,
        executor: &mut dyn PicaVertexShaderExecutor,
    ) -> Result<
        (PicaCommandListReport, PicaRenderReport),
        PicaCommandListRunError<PicaFragmentRenderSessionError>,
    > {
        self.begin_command_list(memory)
            .map_err(PicaCommandListRunError::Draw)?;
        let before = self.totals;
        let command_report = pica.execute_command_list_with_events(words, |pica, event| {
            let result = match event {
                PicaListEvent::Draw(request) => {
                    let vertex_base = resolve_vertex_base(pica, request);
                    self.draw_with_vertex_shader_executor(
                        pica,
                        request,
                        memory,
                        vertex_base,
                        executor,
                    )
                }
                // Immediate vertices stay on the CPU interpreter for now.
                PicaListEvent::ImmediateBatch(vertices) => {
                    self.draw_immediate(pica, &vertices, memory)
                }
            };
            match result {
                Ok(_) => Ok(()),
                Err(error) if self.skip_failed_draws => {
                    self.skipped_draws = self.skipped_draws.saturating_add(1);
                    if self.skipped_reasons.len() < MAX_SKIPPED_REASONS {
                        self.skipped_reasons.insert(error.to_string());
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })?;
        let after = self.totals;
        let render_delta = PicaRenderReport {
            triangles_submitted: after
                .triangles_submitted
                .saturating_sub(before.triangles_submitted),
            output_triangles: after
                .output_triangles
                .saturating_sub(before.output_triangles),
            pixels_written: after.pixels_written.saturating_sub(before.pixels_written),
            alpha_rejected_pixels: after
                .alpha_rejected_pixels
                .saturating_sub(before.alpha_rejected_pixels),
            depth_rejected_pixels: after
                .depth_rejected_pixels
                .saturating_sub(before.depth_rejected_pixels),
            stencil_rejected_pixels: after
                .stencil_rejected_pixels
                .saturating_sub(before.stencil_rejected_pixels),
            executed_instructions: after
                .executed_instructions
                .saturating_sub(before.executed_instructions),
        };
        Ok((command_report, render_delta))
    }

    /// Flushes pending target data and marks the next draw as a new command-list
    /// boundary. Backend wrappers use this before dispatching draws themselves.
    pub fn begin_command_list(
        &mut self,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<(), PicaFragmentRenderSessionError> {
        self.flush(memory)?;
        self.reload_on_next_draw = true;
        Ok(())
    }

    /// Executes a complete guest command list, rendering each draw at its trigger.
    pub fn execute_command_list(
        &mut self,
        pica: &mut Pica200,
        words: &[u32],
        memory: &mut GpuPhysicalMemory,
        mut resolve_vertex_base: impl FnMut(&Pica200, &PicaDrawRequest) -> Option<u32>,
    ) -> Result<
        (PicaCommandListReport, PicaRenderReport),
        PicaCommandListRunError<PicaFragmentRenderSessionError>,
    > {
        self.begin_command_list(memory)
            .map_err(PicaCommandListRunError::Draw)?;
        let before = self.totals;
        let command_report = pica.execute_command_list_with_events(words, |pica, event| {
            let result = match event {
                PicaListEvent::Draw(request) => {
                    let vertex_base = resolve_vertex_base(pica, request);
                    self.draw(pica, request, memory, vertex_base)
                }
                PicaListEvent::ImmediateBatch(vertices) => {
                    self.draw_immediate(pica, &vertices, memory)
                }
            };
            match result {
                Ok(_) => Ok(()),
                Err(error) if self.skip_failed_draws => {
                    self.skipped_draws = self.skipped_draws.saturating_add(1);
                    if self.skipped_reasons.len() < MAX_SKIPPED_REASONS {
                        self.skipped_reasons.insert(error.to_string());
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })?;
        let after = self.totals;
        let render_delta = PicaRenderReport {
            triangles_submitted: after
                .triangles_submitted
                .saturating_sub(before.triangles_submitted),
            output_triangles: after
                .output_triangles
                .saturating_sub(before.output_triangles),
            pixels_written: after.pixels_written.saturating_sub(before.pixels_written),
            alpha_rejected_pixels: after
                .alpha_rejected_pixels
                .saturating_sub(before.alpha_rejected_pixels),
            depth_rejected_pixels: after
                .depth_rejected_pixels
                .saturating_sub(before.depth_rejected_pixels),
            stencil_rejected_pixels: after
                .stencil_rejected_pixels
                .saturating_sub(before.stencil_rejected_pixels),
            executed_instructions: after
                .executed_instructions
                .saturating_sub(before.executed_instructions),
        };
        Ok((command_report, render_delta))
    }

    /// Publishes the current tiled color target to physical GPU memory.
    pub fn flush(
        &mut self,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<(), PicaFragmentRenderSessionError> {
        if self.dirty {
            if let Some((config, depth_config, rasterizer)) = self.active.as_mut() {
                rasterizer
                    .write_render_target(*config, memory)
                    .map_err(PicaFragmentRenderSessionError::Rasterizer)?;
                if let Some(depth_config) = depth_config.as_ref() {
                    rasterizer
                        .write_depth_buffer(*depth_config, memory)
                        .map_err(PicaFragmentRenderSessionError::Rasterizer)?;
                }
            }
            self.dirty = false;
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        self.flush(memory)?;
        Ok(self.totals)
    }

    fn select_target(
        &mut self,
        config: PicaRenderTargetConfig,
        depth_config: Option<PicaDepthBufferConfig>,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<bool, PicaFragmentRenderSessionError> {
        if matches!(
            &self.active,
            Some((current, current_depth, _))
                if *current == config && *current_depth == depth_config
        ) {
            return Ok(false);
        }
        // Publish the previous target before switching to a new one.
        self.flush(memory)?;
        let rasterizer = Self::load_target(config, depth_config, memory)?;
        self.active = Some((config, depth_config, rasterizer));
        Ok(true)
    }

    fn load_target(
        config: PicaRenderTargetConfig,
        depth_config: Option<PicaDepthBufferConfig>,
        memory: &GpuPhysicalMemory,
    ) -> Result<PicaFragmentRasterizer, PicaFragmentRenderSessionError> {
        let mut rasterizer = PicaFragmentRasterizer::from_render_target(config, memory, 1.0)
            .map_err(PicaFragmentRenderSessionError::Rasterizer)?;
        if let Some(depth_config) = depth_config {
            rasterizer
                .load_depth_buffer(depth_config, memory, 1.0)
                .map_err(PicaFragmentRenderSessionError::Rasterizer)?;
        }
        Ok(rasterizer)
    }
}

fn validate_vertex_backend_output(
    expected_source_indices: &[u32],
    expected_triangles: &[[usize; 3]],
    shaded: super::PicaShadedDraw,
) -> Result<super::PicaShadedDraw, String> {
    if shaded.vertices.len() != expected_source_indices.len() {
        return Err(format!(
            "vertex backend returned {} vertices; expected {}",
            shaded.vertices.len(),
            expected_source_indices.len()
        ));
    }
    if shaded.triangles.as_slice() != expected_triangles {
        return Err("vertex backend changed the captured triangle topology".to_string());
    }
    for (vertex_index, (actual, &expected_source_index)) in
        shaded.vertices.iter().zip(expected_source_indices).enumerate()
    {
        if actual.source_index != expected_source_index {
            return Err(format!(
                "vertex backend changed source index at vertex {vertex_index}: {} != {}",
                actual.source_index, expected_source_index
            ));
        }
    }
    Ok(shaded)
}

fn render_report(report: PicaFragmentRasterReport) -> PicaRenderReport {
    PicaRenderReport {
        triangles_submitted: report.input_triangles,
        output_triangles: report.clipped_triangles,
        pixels_written: report.shaded_pixels,
        alpha_rejected_pixels: report.alpha_rejected_pixels,
        depth_rejected_pixels: report.depth_rejected_pixels,
        stencil_rejected_pixels: report.stencil_rejected_pixels,
        executed_instructions: report.executed_instructions,
    }
}

#[cfg(test)]
mod skip_tests {
    use super::*;
    use crate::gpu::PicaPrimitiveMode;
    use crate::gpu::draw::{PicaDrawKind, REG_DRAWARRAYS, REG_PRIMITIVE_CONFIG};
    use crate::gpu::index::{
        IndexElementWidth, REG_INDEXBUFFER_CONFIG, REG_NUMVERTICES, REG_VERTEX_OFFSET,
    };

    /// Command list: geometry-shader primitive mode, then one draw-arrays.
    fn geometry_draw_list() -> Vec<u32> {
        let write = |register: u16, value: u32| [value, 0x000F_0000 | u32::from(register)];
        let mut words = Vec::new();
        words.extend(write(REG_PRIMITIVE_CONFIG, 0x300));
        words.extend(write(REG_INDEXBUFFER_CONFIG, 0x8000_0040));
        words.extend(write(REG_VERTEX_OFFSET, 7));
        words.extend(write(REG_NUMVERTICES, 3));
        words.extend(write(REG_DRAWARRAYS, 1));
        words
    }

    fn settings() -> PicaRenderSettings {
        PicaRenderSettings {
            clip_depth_range: Default::default(),
            default_color: [255; 4],
        }
    }

    #[test]
    fn failing_draws_abort_by_default_and_are_skipped_when_enabled() {
        let words = geometry_draw_list();
        let mut memory = GpuPhysicalMemory::new();

        let mut strict = PicaFragmentRenderSession::new(settings());
        let mut pica = Pica200::new();
        assert!(matches!(
            strict.execute_command_list(&mut pica, &words, &mut memory, |_, _| Some(0)),
            Err(PicaCommandListRunError::Draw(_))
        ));

        let mut lenient = PicaFragmentRenderSession::new(settings());
        lenient.set_skip_failed_draws(true);
        let mut pica = Pica200::new();
        assert!(
            lenient
                .execute_command_list(&mut pica, &words, &mut memory, |_, _| Some(0))
                .is_ok()
        );
        assert_eq!(lenient.skipped_draws(), 1);
        assert_eq!(lenient.take_skipped_reasons().len(), 1);
        assert!(lenient.take_skipped_reasons().is_empty());
    }

    #[test]
    fn command_list_delivers_each_draw_with_register_state_at_its_trigger() {
        let write = |register: u16, value: u32| [value, 0x000F_0000 | u32::from(register)];
        let mut words = geometry_draw_list();
        // Reconfigure every draw-input register after the first trigger.
        // The observer must receive an immutable snapshot for each draw.
        words.extend(write(REG_PRIMITIVE_CONFIG, 0x0000));
        words.extend(write(REG_INDEXBUFFER_CONFIG, 0x0000_0030));
        words.extend(write(REG_VERTEX_OFFSET, 9));
        words.extend(write(REG_NUMVERTICES, 0));
        words.extend(write(REG_DRAWARRAYS, 1));

        let mut pica = Pica200::new();
        let mut observed_draws = Vec::new();
        let report = pica
            .execute_command_list_with_draws(&words, |_, request| {
                observed_draws.push(*request);
                Ok::<(), std::convert::Infallible>(())
            })
            .expect("both draw triggers should be delivered");

        assert_eq!(report.commands, 10);
        assert_eq!(report.register_writes, 10);
        assert_eq!(observed_draws.len(), 2);

        let first = observed_draws[0];
        assert_eq!(first.kind, PicaDrawKind::Arrays);
        assert_eq!(first.primitive_mode, PicaPrimitiveMode::GeometryPrimitive);
        assert_eq!(first.raw_primitive_config, 0x300);
        assert_eq!(first.vertex_count, 3);
        assert_eq!(first.raw_vertex_offset, 7);
        assert_eq!(first.index_buffer.byte_offset(), 0x40);
        assert_eq!(
            first.index_buffer.element_width(),
            IndexElementWidth::UnsignedShort
        );
        assert_eq!(first.trigger_value, 1);
        assert_eq!(first.sequence, 0);

        let second = observed_draws[1];
        assert_eq!(second.kind, PicaDrawKind::Arrays);
        assert_eq!(second.primitive_mode, PicaPrimitiveMode::Triangles);
        assert_eq!(second.raw_primitive_config, 0);
        assert_eq!(second.vertex_count, 0);
        assert_eq!(second.raw_vertex_offset, 9);
        assert_eq!(second.index_buffer.byte_offset(), 0x30);
        assert_eq!(
            second.index_buffer.element_width(),
            IndexElementWidth::UnsignedByte
        );
        assert_eq!(second.trigger_value, 1);
        assert_eq!(second.sequence, 1);
    }
}


#[cfg(test)]
mod vertex_backend_contract_tests {
    use super::*;
    use crate::gpu::{PicaShadedDraw, PicaShadedVertex};

    fn draw(source_indices: &[u32], triangles: &[[usize; 3]]) -> PicaShadedDraw {
        PicaShadedDraw {
            vertices: source_indices
                .iter()
                .map(|&source_index| PicaShadedVertex {
                    source_index,
                    outputs: [[source_index as f32; 4]; 16],
                })
                .collect(),
            triangles: triangles.to_vec(),
            executed_instructions: 17,
        }
    }

    #[test]
    fn vertex_backend_accepts_matching_vertex_order_and_topology() {
        let expected_sources = [4, 9, 12];
        let expected_triangles = [[0, 1, 2]];
        let shaded = draw(&expected_sources, &expected_triangles);

        let accepted =
            validate_vertex_backend_output(&expected_sources, &expected_triangles, shaded)
                .expect("matching backend output should be accepted");

        assert_eq!(
            accepted
                .vertices
                .iter()
                .map(|vertex| vertex.source_index)
                .collect::<Vec<_>>(),
            expected_sources
        );
        assert_eq!(accepted.triangles, expected_triangles);
        assert_eq!(accepted.executed_instructions, 17);
    }

    #[test]
    fn vertex_backend_rejects_a_different_vertex_count() {
        let expected_sources = [4, 9, 12];
        let expected_triangles = [[0, 1, 2]];
        let error = validate_vertex_backend_output(
            &expected_sources,
            &expected_triangles,
            draw(&[4, 9], &[]),
        )
        .expect_err("a shorter output batch must be rejected");

        assert!(error.contains("returned 2 vertices; expected 3"));
    }

    #[test]
    fn vertex_backend_rejects_changed_triangle_topology() {
        let expected_sources = [4, 9, 12];
        let expected_triangles = [[0, 1, 2]];
        let error = validate_vertex_backend_output(
            &expected_sources,
            &expected_triangles,
            draw(&expected_sources, &[[2, 1, 0]]),
        )
        .expect_err("changed winding/topology must be rejected");

        assert!(error.contains("changed the captured triangle topology"));
    }

    #[test]
    fn vertex_backend_rejects_reordered_source_vertices() {
        let expected_sources = [4, 9, 12];
        let expected_triangles = [[0, 1, 2]];
        let error = validate_vertex_backend_output(
            &expected_sources,
            &expected_triangles,
            draw(&[4, 12, 9], &expected_triangles),
        )
        .expect_err("reordered source vertices must be rejected");

        assert!(error.contains("changed source index at vertex 1"));
    }
}
