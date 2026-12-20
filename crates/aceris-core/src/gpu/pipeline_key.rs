//! Backend-neutral PICA static pipeline identity and per-draw dynamic state.
//!
//! The structure mirrors the architectural split studied in Azahar:
//! StaticPipelineInfo vs DynamicPipelineInfo. No OpenGL/Vulkan handles enter
//! aceris-core; host API adapters consume these descriptors later.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use super::fragment_pipeline::PicaFogMode;
use super::{
    DepthFunction, PicaAlphaTestFunction, PicaBlendEquation, PicaBlendFactor,
    PicaColorBufferFormat, PicaColorOperationMode, PicaCullMode, PicaDepthBufferFormat,
    PicaDrawResourceBindings, PicaFragmentOperation, PicaGeometryShaderConfig, PicaLogicOperation,
    PicaPrimitiveMode, PicaRenderDrawPacket, PicaShaderProgramKey, PicaStencilFunction,
    PicaStencilOperation, PicaTevAlphaOperand, PicaTevCombine, PicaTevRgbOperand, PicaTevSource,
    PicaTextureType, PicaVertexInputLayout, PicaVertexOutputMap, PicaVertexShaderInputLayout,
};

/// TEV instruction structure. Constant colors are runtime values, not pipeline identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PicaTevStagePipelineKey {
    pub rgb_sources: [PicaTevSource; 3],
    pub alpha_sources: [PicaTevSource; 3],
    pub rgb_operands: [PicaTevRgbOperand; 3],
    pub alpha_operands: [PicaTevAlphaOperand; 3],
    pub rgb_combine: PicaTevCombine,
    pub alpha_combine: PicaTevCombine,
    pub rgb_scale_bits: u32,
    pub alpha_scale_bits: u32,
}

impl PicaTevStagePipelineKey {
    fn from_stage(stage: &super::PicaTevStage) -> Self {
        Self {
            rgb_sources: stage.rgb_sources,
            alpha_sources: stage.alpha_sources,
            rgb_operands: stage.rgb_operands,
            alpha_operands: stage.alpha_operands,
            rgb_combine: stage.rgb_combine,
            alpha_combine: stage.alpha_combine,
            rgb_scale_bits: stage.rgb_scale.to_bits(),
            alpha_scale_bits: stage.alpha_scale.to_bits(),
        }
    }
}

/// PICA fixed-function blend, logic, alpha-test and stencil selectors.
///
/// Blend constants, alpha reference and stencil reference/masks are dynamic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PicaBlendPipelineKey {
    pub operation: PicaFragmentOperation,
    pub mode: PicaColorOperationMode,
    pub rgb_equation: PicaBlendEquation,
    pub alpha_equation: PicaBlendEquation,
    pub rgb_source_factor: PicaBlendFactor,
    pub rgb_destination_factor: PicaBlendFactor,
    pub alpha_source_factor: PicaBlendFactor,
    pub alpha_destination_factor: PicaBlendFactor,
    pub logic_operation: PicaLogicOperation,
    pub alpha_test_enabled: bool,
    pub alpha_test_function: PicaAlphaTestFunction,
    pub stencil_enabled: bool,
    pub stencil_function: PicaStencilFunction,
    pub stencil_fail: PicaStencilOperation,
    pub depth_fail: PicaStencilOperation,
    pub depth_pass: PicaStencilOperation,
}

impl PicaBlendPipelineKey {
    fn from_output(output: super::PicaFragmentOutputState) -> Self {
        Self {
            operation: output.operation,
            mode: output.mode,
            rgb_equation: output.rgb_equation,
            alpha_equation: output.alpha_equation,
            rgb_source_factor: output.rgb_source_factor,
            rgb_destination_factor: output.rgb_destination_factor,
            alpha_source_factor: output.alpha_source_factor,
            alpha_destination_factor: output.alpha_destination_factor,
            logic_operation: output.logic_operation,
            alpha_test_enabled: output.alpha_test_enabled,
            alpha_test_function: output.alpha_test_function,
            stencil_enabled: output.stencil.enabled,
            stencil_function: output.stencil.function,
            stencil_fail: output.stencil.stencil_fail,
            depth_fail: output.stencil.depth_fail,
            depth_pass: output.stencil.depth_pass,
        }
    }
}

/// Immutable identity for native graphics pipeline lookup.
///
/// Equality compares full shader words/descriptors and decoded state. The
/// 64-bit hash is only a HashMap accelerator; it is not a lossy identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PicaStaticPipelineKey {
    vertex_shader: PicaShaderProgramKey,
    vertex_shader_entrypoint: usize,
    geometry_shader: Option<(PicaShaderProgramKey, PicaGeometryShaderConfig)>,
    vertex_layout: PicaVertexInputLayout,
    vertex_shader_input: PicaVertexShaderInputLayout,
    output_map: PicaVertexOutputMap,
    primitive_mode: PicaPrimitiveMode,
    color_format: PicaColorBufferFormat,
    depth_format: Option<PicaDepthBufferFormat>,
    cull_mode: PicaCullMode,
    flip_viewport: bool,
    depth_function: DepthFunction,
    depth_write_enabled: bool,
    color_write_mask: [bool; 4],
    blend: PicaBlendPipelineKey,
    tev_stages: [PicaTevStagePipelineKey; super::PICA_TEV_STAGE_COUNT],
    tev_update_mask_rgb: u8,
    tev_update_mask_alpha: u8,
    fog_mode: PicaFogMode,
    texture0_type: PicaTextureType,
    texture_enabled: [bool; 3],
    texture2_coordinate_index: u8,
    lighting: Option<super::lighting::PicaLightingPipelineKey>,
    procedural_texture_enabled: bool,
}

impl PicaStaticPipelineKey {
    /// Builds the static key from a completed draw packet.
    ///
    /// Addresses, sampler descriptors, shader/TEV constants, fog values,
    /// blend constant, alpha/stencil references and masks, viewport/scissor and
    /// depth mapping stay in the per-draw dynamic/resource descriptor.
    pub fn from_packet(packet: &PicaRenderDrawPacket) -> Self {
        let fragment = packet.fragment_pipeline();
        let output = fragment.output_state();
        let tev_stages = std::array::from_fn(|index| {
            PicaTevStagePipelineKey::from_stage(&fragment.texture_environment().stages[index])
        });
        let geometry_shader = packet
            .geometry_shader()
            .map(|shader| (shader.program().pipeline_key(), shader.config()));

        Self {
            vertex_shader: packet.vertex_shader().pipeline_key(),
            vertex_shader_entrypoint: packet.vertex_shader_entrypoint(),
            geometry_shader,
            vertex_layout: packet.vertex_input().layout.clone(),
            vertex_shader_input: packet.vertex_shader_input().layout.clone(),
            output_map: packet.output_map().clone(),
            primitive_mode: packet.request().primitive_mode,
            color_format: packet.render_target().format,
            depth_format: packet.depth_target().map(|depth| depth.format),
            cull_mode: packet.raster_state().cull_mode,
            flip_viewport: packet.raster_state().flip_viewport,
            depth_function: packet.raster_state().depth_function,
            depth_write_enabled: packet.raster_state().depth_write_enabled,
            color_write_mask: packet.raster_state().color_write_mask,
            blend: PicaBlendPipelineKey::from_output(output),
            tev_stages,
            tev_update_mask_rgb: fragment.tev_update_masks().0,
            tev_update_mask_alpha: fragment.tev_update_masks().1,
            fog_mode: fragment.fog_mode(),
            texture0_type: fragment.texture0_type(),
            texture_enabled: std::array::from_fn(|index| fragment.texture_units()[index].enabled),
            texture2_coordinate_index: fragment.texture2_coordinate_index() as u8,
            lighting: fragment.lighting_pipeline_key(),
            procedural_texture_enabled: fragment.procedural_texture_enabled(),
        }
    }

    /// Unit 3 is not cache-safe until its complete shader/LUT variant is normalized.
    pub const fn is_cache_eligible(&self) -> bool {
        !self.procedural_texture_enabled
    }

    /// Hash for lookup acceleration. Always use structural Eq to resolve collisions.
    pub fn hash_value(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }

    pub fn vertex_shader(&self) -> &PicaShaderProgramKey {
        &self.vertex_shader
    }

    pub const fn vertex_shader_entrypoint(&self) -> usize {
        self.vertex_shader_entrypoint
    }

    pub fn geometry_shader(&self) -> Option<&(PicaShaderProgramKey, PicaGeometryShaderConfig)> {
        self.geometry_shader.as_ref()
    }

    pub fn vertex_layout(&self) -> &PicaVertexInputLayout {
        &self.vertex_layout
    }

    pub fn vertex_shader_input(&self) -> &PicaVertexShaderInputLayout {
        &self.vertex_shader_input
    }

    pub fn output_map(&self) -> &PicaVertexOutputMap {
        &self.output_map
    }

    pub const fn primitive_mode(&self) -> PicaPrimitiveMode {
        self.primitive_mode
    }

    pub const fn color_format(&self) -> PicaColorBufferFormat {
        self.color_format
    }

    pub const fn depth_format(&self) -> Option<PicaDepthBufferFormat> {
        self.depth_format
    }

    pub const fn cull_mode(&self) -> PicaCullMode {
        self.cull_mode
    }

    pub const fn flip_viewport(&self) -> bool {
        self.flip_viewport
    }

    pub const fn depth_function(&self) -> DepthFunction {
        self.depth_function
    }

    pub const fn depth_write_enabled(&self) -> bool {
        self.depth_write_enabled
    }

    pub const fn color_write_mask(&self) -> [bool; 4] {
        self.color_write_mask
    }

    pub const fn blend(&self) -> &PicaBlendPipelineKey {
        &self.blend
    }

    pub const fn tev_stages(&self) -> &[PicaTevStagePipelineKey; super::PICA_TEV_STAGE_COUNT] {
        &self.tev_stages
    }

    pub const fn tev_update_masks(&self) -> (u8, u8) {
        (self.tev_update_mask_rgb, self.tev_update_mask_alpha)
    }

    pub const fn fog_mode(&self) -> PicaFogMode {
        self.fog_mode
    }

    pub fn lighting(&self) -> Option<&super::lighting::PicaLightingPipelineKey> {
        self.lighting.as_ref()
    }

    pub const fn is_procedural_texture_enabled(&self) -> bool {
        self.procedural_texture_enabled
    }

    pub const fn texture0_type(&self) -> PicaTextureType {
        self.texture0_type
    }

    pub const fn texture_enabled(&self) -> [bool; 3] {
        self.texture_enabled
    }
}

/// Fog uniforms/LUT values captured for one draw.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaFogRuntimeState {
    pub linear: Option<(f32, f32, [f32; 3], bool)>,
    pub lookup: Option<([u32; super::FOG_LUT_ENTRY_COUNT], [f32; 3], bool)>,
}

/// Runtime constants for one shader stage.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaShaderRuntimeConstants {
    pub vector_uniforms: Vec<[f32; 4]>,
    pub boolean_uniforms: u16,
    pub integer_uniforms: [[u8; 4]; 4],
}

/// Per-draw state that must not multiply static pipeline variants.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaDynamicPipelineState {
    pub viewport: super::Viewport,
    pub scissor: super::PicaScissorState,
    pub depth_map: Option<super::PicaDepthMap>,
    pub blend_constant_color: [u8; 4],
    pub alpha_test_reference: u8,
    pub tev_combiner_buffer_color: [f32; 4],
    pub tev_stage_constant_colors: [[f32; 4]; super::PICA_TEV_STAGE_COUNT],
    pub fog: PicaFogRuntimeState,
    pub lighting: Option<super::PicaLightingRuntimeState>,
    pub stencil: super::PicaStencilState,
    pub resources: PicaDrawResourceBindings,
    pub vertex_constants: PicaShaderRuntimeConstants,
    pub geometry_constants: Option<PicaShaderRuntimeConstants>,
}

impl PicaDynamicPipelineState {
    pub fn from_packet(packet: &PicaRenderDrawPacket) -> Self {
        let fragment = packet.fragment_pipeline();
        let output = fragment.output_state();
        let make_constants =
            |program: &super::PicaVertexShaderProgram| PicaShaderRuntimeConstants {
                vector_uniforms: program.vector_uniforms().to_vec(),
                boolean_uniforms: program.boolean_uniforms_raw(),
                integer_uniforms: *program.integer_uniforms_raw(),
            };
        Self {
            viewport: packet.raster_state().viewport,
            scissor: packet.raster_state().scissor,
            depth_map: packet.raster_state().depth_map,
            blend_constant_color: output.constant_color,
            alpha_test_reference: output.alpha_test_reference,
            tev_combiner_buffer_color: fragment.tev_combiner_buffer_color(),
            tev_stage_constant_colors: std::array::from_fn(|index| {
                fragment.texture_environment().stages[index].constant_color
            }),
            fog: PicaFogRuntimeState {
                linear: fragment.linear_fog_runtime(),
                lookup: fragment.fog_lut_runtime(),
            },
            lighting: fragment.lighting_runtime_state(),
            stencil: output.stencil,
            resources: PicaDrawResourceBindings::from_pipeline(fragment),
            vertex_constants: make_constants(packet.vertex_shader()),
            geometry_constants: packet
                .geometry_shader()
                .map(|shader| make_constants(shader.program())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_constants_and_stencil_references_are_dynamic_not_pipeline_identity() {
        let mut output = super::super::PicaFragmentOutputState {
            operation: PicaFragmentOperation::Default,
            mode: PicaColorOperationMode::Blend,
            rgb_equation: PicaBlendEquation::Add,
            alpha_equation: PicaBlendEquation::ReverseSubtract,
            rgb_source_factor: PicaBlendFactor::SourceAlpha,
            rgb_destination_factor: PicaBlendFactor::OneMinusSourceAlpha,
            alpha_source_factor: PicaBlendFactor::One,
            alpha_destination_factor: PicaBlendFactor::Zero,
            logic_operation: PicaLogicOperation::Copy,
            constant_color: [10, 20, 30, 40],
            alpha_test_enabled: true,
            alpha_test_function: PicaAlphaTestFunction::Greater,
            alpha_test_reference: 100,
            stencil: super::super::PicaStencilState {
                enabled: true,
                function: PicaStencilFunction::Less,
                write_mask: 0x0F,
                reference: 0x21,
                compare_mask: 0x7F,
                stencil_fail: PicaStencilOperation::Keep,
                depth_fail: PicaStencilOperation::Zero,
                depth_pass: PicaStencilOperation::Replace,
            },
        };
        let baseline = PicaBlendPipelineKey::from_output(output);
        output.constant_color = [200, 180, 160, 140];
        output.alpha_test_reference = 200;
        output.stencil.write_mask = 0xF0;
        output.stencil.reference = 0xAB;
        output.stencil.compare_mask = 0x0F;
        assert_eq!(baseline, PicaBlendPipelineKey::from_output(output));

        output.stencil.function = PicaStencilFunction::Greater;
        assert_ne!(baseline, PicaBlendPipelineKey::from_output(output));
    }

    #[test]
    fn tev_constants_do_not_change_static_stage_identity() {
        let base = super::super::PicaTevStage {
            rgb_sources: [PicaTevSource::Texture0; 3],
            alpha_sources: [PicaTevSource::Previous; 3],
            rgb_operands: [PicaTevRgbOperand::SourceColor; 3],
            alpha_operands: [PicaTevAlphaOperand::SourceAlpha; 3],
            rgb_combine: PicaTevCombine::Modulate,
            alpha_combine: PicaTevCombine::Replace,
            constant_color: [0.1, 0.2, 0.3, 0.4],
            rgb_scale: 2.0,
            alpha_scale: 1.0,
        };
        let mut changed_constants = base;
        changed_constants.constant_color = [0.8, 0.7, 0.6, 0.5];
        assert_eq!(
            PicaTevStagePipelineKey::from_stage(&base),
            PicaTevStagePipelineKey::from_stage(&changed_constants)
        );
    }

    #[test]
    fn tev_operation_changes_static_stage_identity() {
        let base = super::super::PicaTevStage {
            rgb_sources: [PicaTevSource::Texture0; 3],
            alpha_sources: [PicaTevSource::Previous; 3],
            rgb_operands: [PicaTevRgbOperand::SourceColor; 3],
            alpha_operands: [PicaTevAlphaOperand::SourceAlpha; 3],
            rgb_combine: PicaTevCombine::Modulate,
            alpha_combine: PicaTevCombine::Replace,
            constant_color: [0.0; 4],
            rgb_scale: 1.0,
            alpha_scale: 1.0,
        };
        let mut changed_operation = base;
        changed_operation.rgb_combine = PicaTevCombine::Add;
        assert_ne!(
            PicaTevStagePipelineKey::from_stage(&base),
            PicaTevStagePipelineKey::from_stage(&changed_operation)
        );
    }
}
