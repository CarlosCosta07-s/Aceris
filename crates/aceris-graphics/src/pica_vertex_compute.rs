//! Compute-pipeline lowering for the PICA200 vertex shader subset.
//!
//! This is only the vertex execution stage. It does not perform geometry
//! shader processing, the PICA output map, clipping, rasterization or fragment
//! operations. The inputs and outputs use storage-buffer layouts so a later
//! dispatch layer can upload a captured sparse vertex batch without adding
//! wgpu objects to aceris-core.

use std::borrow::Cow;

use aceris_core::gpu::{
    PicaShaderProgramKey, PicaShaderTranslationError, PicaVertexShaderProgram,
};

/// Number of vertex shader invocations issued by one compute workgroup.
pub const PICA_VERTEX_COMPUTE_WORKGROUP_SIZE: u32 = 64;

/// Builds a complete WGSL compute module around the backend-neutral PICA
/// vertex-shader helper.
///
/// The storage ABI is:
/// - binding 0: one `PicaVertexInputRange` (two u32 values) per vertex;
/// - binding 1: five u32 words per populated input register
///   (register index followed by four IEEE-754 float bit patterns);
/// - binding 2: one output record with sixteen vec4 values per vertex;
/// - binding 3: the PICA 96-entry float uniform bank and boolean bit mask.
///
/// Missing v0-v15 registers are reconstructed as zero. Register values are
/// already converted by aceris-core; this wrapper must not reinterpret guest
/// vertex formats or apply numeric normalization again.
pub fn build_pica_vertex_compute_wgsl(
    program: &PicaVertexShaderProgram,
) -> Result<String, PicaShaderTranslationError> {
    let vertex_shader = program.to_wgsl_shared()?;
    let wrapper = format!(
        r#"

struct PicaVertexInputRange {{
    register_offset: u32,
    register_count: u32,
}};

struct PicaVertexOutputRecord {{
    registers: array<vec4<f32>, 16>,
}};

@group(0) @binding(0)
var<storage, read> input_ranges: array<PicaVertexInputRange>;

@group(0) @binding(1)
var<storage, read> input_register_words: array<u32>;

@group(0) @binding(2)
var<storage, read_write> vertex_outputs: array<PicaVertexOutputRecord>;

@group(0) @binding(3)
var<uniform> pica_constants: PicaShaderConstants;

@compute @workgroup_size({PICA_VERTEX_COMPUTE_WORKGROUP_SIZE})
fn pica_vertex_main(@builtin(global_invocation_id) global_id: vec3<u32>) {{
    let vertex_index = global_id.x;
    if (vertex_index >= arrayLength(&input_ranges)
        || vertex_index >= arrayLength(&vertex_outputs)) {{
        return;
    }}

    var inputs: array<vec4<f32>, 16>;
    for (var register_index = 0u; register_index < 16u; register_index += 1u) {{
        inputs[register_index] = vec4<f32>(0.0);
    }}

    let range = input_ranges[vertex_index];
    for (var item = 0u; item < range.register_count; item += 1u) {{
        let packed_register_index = range.register_offset + item;
        let input_word_count = arrayLength(&input_register_words);
        if (input_word_count < 5u) {{
            break;
        }}
        if (packed_register_index > (input_word_count - 5u) / 5u) {{
            break;
        }}
        let word_offset = packed_register_index * 5u;
        let shader_register = input_register_words[word_offset];
        if (shader_register < 16u) {{
            inputs[shader_register] = vec4<f32>(
                bitcast<f32>(input_register_words[word_offset + 1u]),
                bitcast<f32>(input_register_words[word_offset + 2u]),
                bitcast<f32>(input_register_words[word_offset + 3u]),
                bitcast<f32>(input_register_words[word_offset + 4u]),
            );
        }}
    }}

    let outputs = pica_vertex(inputs, pica_constants);
    for (var output_register = 0u; output_register < 16u; output_register += 1u) {{
        vertex_outputs[vertex_index].registers[output_register] = outputs[output_register];
    }}
}}
"#
    );
    let mut source = String::with_capacity(vertex_shader.len() + wrapper.len());
    source.push_str(&vertex_shader);
    source.push_str(&wrapper);
    Ok(source)
}

/// A compiled host compute pipeline for one immutable PICA shader program.
///
/// Runtime vector and boolean constants are deliberately not part of the key;
/// they are supplied through binding 3 and can be updated without recompiling
/// the shader. This pipeline is not yet a complete draw backend: callers still
/// need to pack and bind the captured inputs and dispatch it.
pub struct PicaVertexComputePipeline {
    pipeline: wgpu::ComputePipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    program_key: PicaShaderProgramKey,
}

impl PicaVertexComputePipeline {
    /// Compiles the supported PICA shader subset for the supplied host device.
    ///
    /// Unsupported guest control-flow instructions return the core translation
    /// error rather than producing a partially valid pipeline.
    pub fn new(
        device: &wgpu::Device,
        program: &PicaVertexShaderProgram,
    ) -> Result<Self, PicaShaderTranslationError> {
        let source = build_pica_vertex_compute_wgsl(program)?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Aceris PICA vertex compute shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(source)),
        });
        let bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("Aceris PICA vertex compute bindings"),
                entries: &[
                    storage_buffer_layout_entry(0, true),
                    storage_buffer_layout_entry(1, true),
                    storage_buffer_layout_entry(2, false),
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Aceris PICA vertex compute pipeline layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("Aceris PICA vertex compute pipeline"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("pica_vertex_main"),
            compilation_options: Default::default(),
            cache: None,
        });

        Ok(Self {
            pipeline,
            bind_group_layout,
            program_key: program.pipeline_key(),
        })
    }

    pub fn pipeline(&self) -> &wgpu::ComputePipeline {
        &self.pipeline
    }

    pub fn bind_group_layout(&self) -> &wgpu::BindGroupLayout {
        &self.bind_group_layout
    }

    /// Returns true when the given program has the exact code and descriptor
    /// identity used to compile this pipeline.
    pub fn is_compatible_with(&self, program: &PicaVertexShaderProgram) -> bool {
        self.program_key == program.pipeline_key()
    }
}

fn storage_buffer_layout_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const END: u32 = 0x22 << 26;

    #[test]
    fn generated_compute_wrapper_validates_as_a_complete_wgsl_module() {
        let program = PicaVertexShaderProgram::from_words(&[END], &[], &[]);
        let source = build_pica_vertex_compute_wgsl(&program).unwrap();
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|error| panic!("PICA compute WGSL did not parse: {error}"));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("PICA compute WGSL should pass Naga validation");

        assert!(source.contains("@compute @workgroup_size(64)"));
        assert!(source.contains("fn pica_vertex_main("));
        assert!(source.contains("var<storage, read> input_ranges"));
        assert!(source.contains("var<storage, read> input_register_words"));
        assert!(source.contains("var<storage, read_write> vertex_outputs"));
        assert!(source.contains("var<uniform> pica_constants"));
        assert!(source.contains("inputs[shader_register] = vec4<f32>("));
        assert!(source.contains("vertex_outputs[vertex_index].registers[output_register]"));
    }

    #[test]
    fn compute_wrapper_keeps_runtime_constants_out_of_the_shader_source() {
        let program_a =
            PicaVertexShaderProgram::from_words(&[END], &[], &[[1.0, 2.0, 3.0, 4.0]; 96]);
        let program_b = program_a
            .clone()
            .with_runtime_state(vec![[9.0, 8.0, 7.0, 6.0]; 96], 0x8001, [[1, 2, 3, 4]; 4]);

        let first = build_pica_vertex_compute_wgsl(&program_a).unwrap();
        let second = build_pica_vertex_compute_wgsl(&program_b).unwrap();

        assert_eq!(first, second);
        assert_eq!(program_a.pipeline_key(), program_b.pipeline_key());
    }
}
