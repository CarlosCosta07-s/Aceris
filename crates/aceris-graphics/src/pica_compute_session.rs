//! Hybrid PICA rendering session with GPU vertex execution and CPU fragment fallback.
//!
//! This first integration executes supported PICA vertex shaders through wgpu,
//! reads the outputs back, applies the guest output map, and submits the result
//! to the existing CPU fragment renderer. Unsupported shaders and geometry
//! shader draws fall back to the CPU reference path. The readback is synchronous;
//! this is a correctness/integration path, not yet a low-latency renderer.

use std::collections::BTreeSet;

use aceris_core::gpu::{
    GpuPhysicalMemory, PicaCommandListReport, PicaCommandListRunError, PicaDrawExecError,
    PicaDrawRequest, PicaFragmentDraw, PicaFragmentRasterError, PicaFragmentRenderSession,
    PicaFragmentRenderSessionError, PicaFragmentRenderSettings, Pica200, PicaPrimitiveMode,
    PicaRenderDrawPacket, PicaRenderReport, PicaRenderSettings,
};

use crate::{
    PicaVertexComputePipelineCache, PicaVertexComputeReadback, PicaVertexComputeError,
};

/// Counters for the experimental hybrid PICA vertex path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicaVertexComputeRenderStats {
    /// Draws whose vertex shaders completed on the host compute backend.
    pub gpu_vertex_draws: u64,
    /// Draws whose vertex shaders were executed by the CPU fallback.
    pub cpu_fallback_draws: u64,
    /// CPU fallbacks caused specifically by geometry-shader topology.
    pub geometry_shader_fallbacks: u64,
}

/// Owns a persistent PICA fragment session and a per-device vertex pipeline cache.
///
/// The caller must keep the referenced wgpu device and queue alive for the
/// session's full lifetime. The core session owns guest render-target state;
/// this wrapper owns only host GPU cache/execution state.
pub struct PicaVertexComputeRenderSession<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    pipeline_cache: PicaVertexComputePipelineCache,
    fragment_session: PicaFragmentRenderSession,
    stats: PicaVertexComputeRenderStats,
    fallback_reasons: BTreeSet<String>,
    skip_failed_draws: bool,
    skipped_draws: u64,
}

const MAX_FALLBACK_REASONS: usize = 32;

impl<'a> PicaVertexComputeRenderSession<'a> {
    pub fn new(
        device: &'a wgpu::Device,
        queue: &'a wgpu::Queue,
        settings: PicaRenderSettings,
    ) -> Self {
        Self {
            device,
            queue,
            pipeline_cache: PicaVertexComputePipelineCache::new(),
            fragment_session: PicaFragmentRenderSession::new(settings),
            stats: PicaVertexComputeRenderStats::default(),
            fallback_reasons: BTreeSet::new(),
            skip_failed_draws: false,
            skipped_draws: 0,
        }
    }

    pub fn set_skip_failed_draws(&mut self, skip: bool) {
        self.skip_failed_draws = skip;
    }

    pub fn stats(&self) -> PicaVertexComputeRenderStats {
        self.stats
    }

    pub fn draws_rendered(&self) -> u64 {
        self.fragment_session.draws_rendered()
    }

    pub fn totals(&self) -> PicaRenderReport {
        self.fragment_session.totals()
    }

    pub fn skipped_draws(&self) -> u64 {
        self.skipped_draws
    }

    pub fn pipeline_cache_len(&self) -> usize {
        self.pipeline_cache.len()
    }

    pub fn take_fallback_reasons(&mut self) -> Vec<String> {
        std::mem::take(&mut self.fallback_reasons)
            .into_iter()
            .collect()
    }

    /// Executes one captured guest draw. Supported non-GSH vertex programs run
    /// on the host GPU; translation or execution failures use the CPU reference.
    pub fn draw(
        &mut self,
        pica: &Pica200,
        request: &PicaDrawRequest,
        memory: &mut GpuPhysicalMemory,
        vertex_base: Option<u32>,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        let vertex_base =
            vertex_base.ok_or(PicaFragmentRenderSessionError::UnresolvedVertexBase)?;

        // Geometry shader input has a separate guest protocol and is never
        // flattened into the generic vertex-input batch.
        if request.primitive_mode == PicaPrimitiveMode::GeometryPrimitive {
            let report = self
                .fragment_session
                .draw(pica, request, memory, Some(vertex_base))?;
            self.stats.cpu_fallback_draws = self.stats.cpu_fallback_draws.saturating_add(1);
            self.stats.geometry_shader_fallbacks =
                self.stats.geometry_shader_fallbacks.saturating_add(1);
            return Ok(report);
        }

        let packet = PicaRenderDrawPacket::capture_for_vertex_compute(
            pica,
            request,
            memory,
            vertex_base,
            PicaRenderSettings {
                clip_depth_range: Default::default(),
                default_color: [255; 4],
            },
        )
        .map_err(PicaFragmentRenderSessionError::from)?;

        let inputs = packet.vertex_shader_inputs().ok_or_else(|| {
            PicaFragmentRenderSessionError::Draw(
                PicaDrawExecError::GeometryShaderInputBatchUnsupported,
            )
        })?;

        let gpu_result = self
            .pipeline_cache
            .execute_packet(self.device, self.queue, &packet)
            .and_then(|readback| {
                readback.read_fragment_draw(
                    self.device,
                    packet.shaded_draw(),
                    packet.output_map(),
                    packet.vertex_defaults(),
                )
            });

        match gpu_result {
            Ok(fragment_draw) => {
                let report = self.fragment_session.draw_packet_with_fragment_draw(
                    &packet,
                    &fragment_draw,
                    0,
                    memory,
                )?;
                self.stats.gpu_vertex_draws = self.stats.gpu_vertex_draws.saturating_add(1);
                Ok(report)
            }
            Err(error) => {
                self.record_fallback_reason(error.to_string());
                let shaded = inputs
                    .shade_reference(packet.vertex_shader(), packet.vertex_shader_entrypoint())
                    .map_err(PicaFragmentRenderSessionError::Draw)?;
                let fragment_draw = PicaFragmentDraw::from_shaded_draw(
                    &shaded,
                    packet.output_map(),
                    packet.vertex_defaults().primary_color,
                    packet.vertex_defaults().texture_coordinates,
                )
                .map_err(|error| {
                    PicaFragmentRenderSessionError::Rasterizer(
                        PicaFragmentRasterError::Draw(error),
                    )
                })?;
                let report = self.fragment_session.draw_packet_with_fragment_draw(
                    &packet,
                    &fragment_draw,
                    shaded.executed_instructions,
                    memory,
                )?;
                self.stats.cpu_fallback_draws =
                    self.stats.cpu_fallback_draws.saturating_add(1);
                Ok(report)
            }
        }
    }

    /// Executes all DRAW triggers in one command list through the hybrid path.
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
        self.fragment_session
            .begin_command_list(memory)
            .map_err(PicaCommandListRunError::Draw)?;
        let before = self.fragment_session.totals();

        let command_report = pica.execute_command_list_with_draws(words, |pica, request| {
            let vertex_base = resolve_vertex_base(pica, request);
            match self.draw(pica, request, memory, vertex_base) {
                Ok(_) => Ok(()),
                Err(error) if self.skip_failed_draws => {
                    self.skipped_draws = self.skipped_draws.saturating_add(1);
                    if self.fallback_reasons.len() < MAX_FALLBACK_REASONS {
                        self.fallback_reasons.insert(error.to_string());
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        })?;

        let after = self.fragment_session.totals();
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

    pub fn flush(
        &mut self,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<(), PicaFragmentRenderSessionError> {
        self.fragment_session.flush(memory)
    }

    pub fn finish(
        self,
        memory: &mut GpuPhysicalMemory,
    ) -> Result<PicaRenderReport, PicaFragmentRenderSessionError> {
        self.fragment_session.finish(memory)
    }

    fn record_fallback_reason(&mut self, reason: String) {
        if self.fallback_reasons.len() < MAX_FALLBACK_REASONS {
            self.fallback_reasons.insert(reason);
        }
    }
}
