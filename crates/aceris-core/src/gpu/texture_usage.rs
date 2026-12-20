//! Selects PICA texture units that a draw actually reads.
//!
//! Behavior reference: Azahar-RF commit
//! 1fcb439caad6d51df6940893b5ad76e83f435228
//! (video_core/pica/texture_usage_policy.h). This is an independent Rust
//! implementation of the policy; no upstream C++ source is copied.
//! The policy keeps enabled-but-unreferenced guest texture state out of the
//! fragment sampler path. This avoids decoding stale/invalid descriptors and
//! false framebuffer self-read dependencies when TEV and lighting do not use
//! those units.

use super::fragment::{PicaTevCombine, PicaTevSource, PicaTevStage};
use super::lighting::PicaLightingState;

const TEXTURE_UNIT_MASK: u8 = 0b0000_0111;

/// Texture-read set captured for one PICA200 draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicaTextureUsage {
    sampled_units: u8,
}

impl PicaTextureUsage {
    /// Computes the physical texture units read by the TEV and lighting stages.
    ///
    /// enabled_units is the guest's hardware-enable mask for units 0..2.
    /// Unit 0's special Disabled texture type must already be removed from that
    /// mask by the caller. Unit 3 is the procedural texture generator and is
    /// intentionally handled by its existing path.
    pub fn for_draw(
        stages: &[PicaTevStage],
        lighting: Option<&PicaLightingState>,
        enabled_units: u8,
    ) -> Self {
        let mut referenced = 0u8;

        for stage in stages {
            let rgb_count = required_sources(stage.rgb_combine);
            let alpha_count = required_sources(stage.alpha_combine);
            for source in stage.rgb_sources.iter().take(rgb_count) {
                mark_source(&mut referenced, *source);
            }
            for source in stage.alpha_sources.iter().take(alpha_count) {
                mark_source(&mut referenced, *source);
            }
        }

        if let Some(lighting) = lighting {
            mark_lighting_unit(&mut referenced, lighting.bump_texture_unit());
            mark_lighting_unit(&mut referenced, lighting.shadow_texture_unit());
        }

        Self {
            sampled_units: referenced & enabled_units & TEXTURE_UNIT_MASK,
        }
    }

    /// Returns the mask of the three ordinary PICA texture units (bits 0..2).
    pub const fn sampled_units(self) -> u8 {
        self.sampled_units
    }

    /// Returns whether an ordinary texture unit is read by this draw.
    pub const fn samples_unit(self, unit: usize) -> bool {
        unit < 3 && (self.sampled_units & (1 << unit)) != 0
    }
}

const fn required_sources(operation: PicaTevCombine) -> usize {
    match operation {
        PicaTevCombine::Replace => 1,
        PicaTevCombine::Modulate
        | PicaTevCombine::Add
        | PicaTevCombine::AddSigned
        | PicaTevCombine::Subtract
        | PicaTevCombine::Dot3Rgb
        | PicaTevCombine::Dot3Rgba => 2,
        PicaTevCombine::Interpolate
        | PicaTevCombine::MultiplyThenAdd
        | PicaTevCombine::AddThenMultiply => 3,
    }
}

fn mark_source(mask: &mut u8, source: PicaTevSource) {
    let unit = match source {
        PicaTevSource::Texture0 => 0,
        PicaTevSource::Texture1 => 1,
        PicaTevSource::Texture2 => 2,
        // Texture3 is the dedicated procedural generator, not one of the
        // three ordinary memory-backed texture units managed by this policy.
        _ => return,
    };
    *mask |= 1 << unit;
}

fn mark_lighting_unit(mask: &mut u8, unit: Option<usize>) {
    if let Some(unit @ 0..=2) = unit {
        *mask |= 1 << unit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{
        PICA_TEV_STAGE_COUNT, PicaTevAlphaOperand, PicaTevRgbOperand,
    };

    fn stage() -> PicaTevStage {
        PicaTevStage {
            rgb_sources: [PicaTevSource::PrimaryColor; 3],
            alpha_sources: [PicaTevSource::PrimaryColor; 3],
            rgb_operands: [PicaTevRgbOperand::SourceColor; 3],
            alpha_operands: [PicaTevAlphaOperand::SourceAlpha; 3],
            rgb_combine: PicaTevCombine::Replace,
            alpha_combine: PicaTevCombine::Replace,
            constant_color: [0.0; 4],
            rgb_scale: 1.0,
            alpha_scale: 1.0,
        }
    }

    #[test]
    fn only_operands_consumed_by_the_active_tev_operation_mark_a_texture() {
        let mut stages = [stage(); PICA_TEV_STAGE_COUNT];

        // Modulate consumes only source 1 and 2. The stale third operand must
        // not make unit 0 appear sampled.
        stages[0].rgb_combine = PicaTevCombine::Modulate;
        stages[0].rgb_sources[1] = PicaTevSource::Texture1;
        stages[0].rgb_sources[2] = PicaTevSource::Texture0;

        // Interpolate consumes all three alpha sources and therefore marks unit 2.
        stages[1].alpha_combine = PicaTevCombine::Interpolate;
        stages[1].alpha_sources[1] = PicaTevSource::Texture2;

        let usage = PicaTextureUsage::for_draw(&stages, None, 0b111);
        assert_eq!(usage.sampled_units(), 0b110);
        assert!(!usage.samples_unit(0));
        assert!(usage.samples_unit(1));
        assert!(usage.samples_unit(2));
        assert!(!usage.samples_unit(3));
    }

    #[test]
    fn replace_consumes_one_source_and_hardware_disabled_units_are_filtered() {
        let mut stages = [stage(); PICA_TEV_STAGE_COUNT];
        stages[0].rgb_sources[0] = PicaTevSource::Texture0;
        stages[0].rgb_sources[1] = PicaTevSource::Texture1;
        stages[0].rgb_sources[2] = PicaTevSource::Texture2;

        let enabled = PicaTextureUsage::for_draw(&stages, None, 0b001);
        assert_eq!(enabled.sampled_units(), 0b001);

        let disabled = PicaTextureUsage::for_draw(&stages, None, 0);
        assert_eq!(disabled.sampled_units(), 0);
    }

    #[test]
    fn procedural_texture_source_does_not_alias_an_ordinary_texture_unit() {
        let mut stages = [stage(); PICA_TEV_STAGE_COUNT];
        stages[0].rgb_combine = PicaTevCombine::Modulate;
        stages[0].rgb_sources[1] = PicaTevSource::Texture3;

        let usage = PicaTextureUsage::for_draw(&stages, None, 0b111);
        assert_eq!(usage.sampled_units(), 0);
    }
}
