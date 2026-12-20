//! wgpu-backed implementation of Aceris' backend-neutral PICA vertex executor.
//!
//! The compute stage returns guest vertex outputs to the core. The core validates
//! the source order/topology and retains its CPU interpreter as a fallback.

use aceris_core::gpu::{PicaRenderDrawPacket, PicaShadedDraw, PicaVertexShaderExecutor};

use crate::PicaVertexComputePipelineCache;

/// Diagnostics for the GPU vertex executor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicaVertexComputeExecutorStats {
    pub successful_dispatches: u64,
    pub failed_dispatches: u64,
}

/// Executes captured PICA vertex batches through a single wgpu device.
///
/// The device and queue are cheap reference-counted wgpu handles. The
/// executor owns its pipeline cache, which must not be shared across devices.
pub struct PicaVertexComputeExecutor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline_cache: PicaVertexComputePipelineCache,
    stats: PicaVertexComputeExecutorStats,
}

impl std::fmt::Debug for PicaVertexComputeExecutor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PicaVertexComputeExecutor")
            .field("pipeline_cache_entries", &self.pipeline_cache.len())
            .field("stats", &self.stats)
            .finish()
    }
}

impl PicaVertexComputeExecutor {
    pub fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self {
            device,
            queue,
            pipeline_cache: PicaVertexComputePipelineCache::new(),
            stats: PicaVertexComputeExecutorStats::default(),
        }
    }

    pub fn stats(&self) -> PicaVertexComputeExecutorStats {
        self.stats
    }

    pub fn pipeline_cache_len(&self) -> usize {
        self.pipeline_cache.len()
    }

    pub fn clear_pipeline_cache(&mut self) {
        self.pipeline_cache.clear();
    }
}

impl Clone for PicaVertexComputeExecutor {
    fn clone(&self) -> Self {
        // Clones intentionally start with an empty per-System pipeline cache.
        Self::new(self.device.clone(), self.queue.clone())
    }
}

impl PicaVertexShaderExecutor for PicaVertexComputeExecutor {
    fn execute(&mut self, packet: &PicaRenderDrawPacket) -> Result<PicaShadedDraw, String> {
        let result = self
            .pipeline_cache
            .execute_packet(&self.device, &self.queue, packet)
            .and_then(|readback| readback.read_shaded_draw(&self.device, packet.shaded_draw()))
            .map_err(|error| error.to_string());

        match result {
            Ok(shaded) => {
                self.stats.successful_dispatches =
                    self.stats.successful_dispatches.saturating_add(1);
                Ok(shaded)
            }
            Err(error) => {
                self.stats.failed_dispatches = self.stats.failed_dispatches.saturating_add(1);
                Err(error)
            }
        }
    }
}
