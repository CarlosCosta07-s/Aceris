//! Compute-pipeline lowering for the PICA200 vertex shader subset.
//!
//! This is only the vertex execution stage. It does not perform geometry
//! shader processing, the PICA output map, clipping, rasterization or fragment
//! operations. The inputs and outputs use storage-buffer layouts so a later
//! dispatch layer can upload a captured sparse vertex batch without adding
//! wgpu objects to aceris-core.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc;

use aceris_core::gpu::{
    PicaDrawVertexInputBatch, PicaFragmentDraw, PicaFragmentDrawError, PicaFragmentVertexDefaults,
    PicaRenderDrawPacket, PicaShadedDraw, PicaShadedVertex, PicaShaderProgramKey,
    PicaShaderTranslationError, PicaVertexOutputMap, PicaVertexShaderProgram,
};
use wgpu::util::DeviceExt;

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
    shader_entrypoint: usize,
) -> Result<String, PicaShaderTranslationError> {
    let vertex_shader = program.to_wgsl_at_entrypoint(shader_entrypoint)?;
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
    shader_entrypoint: usize,
}

/// Maximum number of compiled PICA vertex pipelines retained by one cache.
pub const PICA_VERTEX_COMPUTE_PIPELINE_CACHE_CAPACITY: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PicaVertexComputePipelineCacheKey {
    program: PicaShaderProgramKey,
    shader_entrypoint: usize,
}

impl PicaVertexComputePipelineCacheKey {
    fn new(program: &PicaVertexShaderProgram, shader_entrypoint: usize) -> Self {
        Self {
            program: program.pipeline_key(),
            shader_entrypoint,
        }
    }
}

/// Bounded FIFO cache for compiled PICA vertex compute pipelines.
///
/// Keep one cache per wgpu device. Shader code, operand descriptors and the
/// entrypoint identify a compiled variant; runtime constants are uploaded for
/// each draw and intentionally do not create new cache entries.
#[derive(Default)]
pub struct PicaVertexComputePipelineCache {
    pipelines: HashMap<PicaVertexComputePipelineCacheKey, PicaVertexComputePipeline>,
    insertion_order: VecDeque<PicaVertexComputePipelineCacheKey>,
}

impl PicaVertexComputePipelineCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.pipelines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pipelines.is_empty()
    }

    /// Drops all compiled pipelines retained by this cache.
    pub fn clear(&mut self) {
        self.pipelines.clear();
        self.insertion_order.clear();
    }

    /// Returns an existing compatible pipeline or compiles and caches it.
    ///
    /// When the fixed capacity is reached, the oldest inserted entry is
    /// evicted. A cache is scoped to one host device and must not be shared
    /// between devices.
    pub fn get_or_create(
        &mut self,
        device: &wgpu::Device,
        program: &PicaVertexShaderProgram,
        shader_entrypoint: usize,
    ) -> Result<&PicaVertexComputePipeline, PicaVertexComputeError> {
        let key = PicaVertexComputePipelineCacheKey::new(program, shader_entrypoint);
        if !self.pipelines.contains_key(&key) {
            let pipeline = PicaVertexComputePipeline::new(device, program, shader_entrypoint)?;
            if self.pipelines.len() >= PICA_VERTEX_COMPUTE_PIPELINE_CACHE_CAPACITY {
                if let Some(oldest) = self.insertion_order.pop_front() {
                    self.pipelines.remove(&oldest);
                }
            }

            self.insertion_order.push_back(key.clone());
            self.pipelines.insert(key.clone(), pipeline);
        }

        Ok(self
            .pipelines
            .get(&key)
            .expect("newly inserted PICA compute pipeline must exist"))
    }

    /// Returns a cached pipeline for a captured non-geometry draw packet.
    pub fn get_or_create_for_packet(
        &mut self,
        device: &wgpu::Device,
        packet: &PicaRenderDrawPacket,
    ) -> Result<&PicaVertexComputePipeline, PicaVertexComputeError> {
        if packet.vertex_shader_inputs().is_none() {
            return Err(PicaVertexComputeError::GeometryShaderDrawUnsupported);
        }
        self.get_or_create(
            device,
            packet.vertex_shader(),
            packet.vertex_shader_entrypoint(),
        )
    }

    /// Executes a captured packet, compiling its shader only on a cache miss.
    pub fn execute_packet(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        packet: &PicaRenderDrawPacket,
    ) -> Result<PicaVertexComputeReadback, PicaVertexComputeError> {
        self.get_or_create_for_packet(device, packet)?
            .execute_packet(device, queue, packet)
    }
}

impl PicaVertexComputePipeline {
    /// Compiles the supported PICA shader subset for the supplied host device.
    ///
    /// Unsupported guest control-flow instructions return the core translation
    /// error rather than producing a partially valid pipeline.
    pub fn new(
        device: &wgpu::Device,
        program: &PicaVertexShaderProgram,
        shader_entrypoint: usize,
    ) -> Result<Self, PicaVertexComputeError> {
        let source = build_pica_vertex_compute_wgsl(program, shader_entrypoint)
            .map_err(PicaVertexComputeError::ShaderTranslation)?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Aceris PICA vertex compute shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(source)),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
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
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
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
            shader_entrypoint,
        })
    }

    /// Creates a compute pipeline for a captured non-geometry draw packet.
    ///
    /// Geometry-shader draws use a different VSH-to-GSH input protocol and are
    /// explicitly rejected instead of being treated as ordinary triangle draws.
    pub fn new_for_packet(
        device: &wgpu::Device,
        packet: &PicaRenderDrawPacket,
    ) -> Result<Self, PicaVertexComputeError> {
        if packet.vertex_shader_inputs().is_none() {
            return Err(PicaVertexComputeError::GeometryShaderDrawUnsupported);
        }
        Self::new(
            device,
            packet.vertex_shader(),
            packet.vertex_shader_entrypoint(),
        )
    }

    pub fn pipeline(&self) -> &wgpu::ComputePipeline {
        &self.pipeline
    }

    pub fn bind_group_layout(&self) -> &wgpu::BindGroupLayout {
        &self.bind_group_layout
    }

    /// Returns true when the given program has the exact code and descriptor
    /// identity used to compile this pipeline.
    pub const fn shader_entrypoint(&self) -> usize {
        self.shader_entrypoint
    }

    pub fn is_compatible_with(
        &self,
        program: &PicaVertexShaderProgram,
        shader_entrypoint: usize,
    ) -> bool {
        self.shader_entrypoint == shader_entrypoint && self.program_key == program.pipeline_key()
    }

    /// Uploads one captured sparse batch, dispatches this PICA shader on the host GPU,
    /// and returns a readback handle for its sixteen output registers per vertex.
    ///
    /// This method is intentionally separate from the live emulation session.
    /// It provides a deterministic parity path for the translated vertex stage;
    /// output mapping, geometry processing, rasterization and fragment stages
    /// still need to be integrated before this can replace software rendering.
    pub fn execute(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        batch: &PicaDrawVertexInputBatch,
        program: &PicaVertexShaderProgram,
        shader_entrypoint: usize,
    ) -> Result<PicaVertexComputeReadback, PicaVertexComputeError> {
        if !self.is_compatible_with(program, shader_entrypoint) {
            return Err(PicaVertexComputeError::ProgramMismatch);
        }
        if batch.vertices().is_empty() {
            return Err(PicaVertexComputeError::EmptyBatch);
        }

        let vertex_count = u32::try_from(batch.vertices().len())
            .map_err(|_| PicaVertexComputeError::BufferSizeOverflow("vertex count"))?;
        let workgroup_count = required_compute_workgroups(
            vertex_count,
            device.limits().max_compute_workgroups_per_dimension,
        )?;
        let mut range_words = Vec::with_capacity(batch.vertices().len() * 2);
        let mut register_words = Vec::new();
        let mut source_indices = Vec::with_capacity(batch.vertices().len());

        for (vertex_index, vertex) in batch.vertices().iter().enumerate() {
            let register_offset = u32::try_from(register_words.len() / 5)
                .map_err(|_| PicaVertexComputeError::BufferSizeOverflow("input register offset"))?;
            let bindings = batch.input_registers(vertex_index).unwrap_or(&[]);
            let register_count = u32::try_from(bindings.len())
                .map_err(|_| PicaVertexComputeError::BufferSizeOverflow("input register count"))?;
            range_words.push(register_offset);
            range_words.push(register_count);
            source_indices.push(vertex.source_index());

            for binding in bindings {
                if binding.shader_register >= 16 {
                    return Err(PicaVertexComputeError::InvalidShaderRegister {
                        vertex_index,
                        shader_register: binding.shader_register,
                    });
                }
                register_words.push(u32::from(binding.shader_register));
                register_words.extend(binding.value.map(f32::to_bits));
            }
        }

        if register_words.is_empty() {
            // Storage buffers cannot be bound with a zero-sized range. The
            // per-vertex register_count values remain zero, so this dummy
            // record is never read by the shader.
            register_words.extend_from_slice(&[0; 5]);
        }

        let range_bytes = words_as_bytes(&range_words);
        let register_bytes = words_as_bytes(&register_words);
        let constants_bytes = pica_constants_bytes(program);
        let output_byte_len = u64::from(vertex_count)
            .checked_mul(16 * 16)
            .ok_or(PicaVertexComputeError::BufferSizeOverflow("vertex outputs"))?;
        check_buffer_binding_limit(
            device,
            "input ranges",
            range_bytes.len() as u64,
            device.limits().max_storage_buffer_binding_size,
        )?;
        check_buffer_binding_limit(
            device,
            "input registers",
            register_bytes.len() as u64,
            device.limits().max_storage_buffer_binding_size,
        )?;
        check_buffer_binding_limit(
            device,
            "vertex outputs",
            output_byte_len,
            device.limits().max_storage_buffer_binding_size,
        )?;
        check_buffer_binding_limit(
            device,
            "shader constants",
            constants_bytes.len() as u64,
            device.limits().max_uniform_buffer_binding_size,
        )?;

        let input_ranges = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Aceris PICA vertex input ranges"),
            contents: &range_bytes,
            usage: wgpu::BufferUsages::STORAGE,
        });
        let input_registers = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Aceris PICA sparse vertex registers"),
            contents: &register_bytes,
            usage: wgpu::BufferUsages::STORAGE,
        });
        let constants = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Aceris PICA vertex shader constants"),
            contents: &constants_bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Aceris PICA vertex shader outputs"),
            size: output_byte_len,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Aceris PICA vertex output readback"),
            size: output_byte_len,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Aceris PICA vertex compute bind group"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: input_ranges.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: input_registers.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: output.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: constants.as_entire_binding(),
                },
            ],
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Aceris PICA vertex compute commands"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Aceris PICA vertex shader dispatch"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.dispatch_workgroups(workgroup_count, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, output_byte_len);
        let submission_index = queue.submit(Some(encoder.finish()));

        Ok(PicaVertexComputeReadback {
            readback,
            source_indices,
            vertex_count: batch.vertices().len(),
            submission_index,
            _input_ranges: input_ranges,
            _input_registers: input_registers,
            _constants: constants,
            _output: output,
            _bind_group: bind_group,
        })
    }

    /// Dispatches the vertex stage stored in a backend-neutral draw packet.
    pub fn execute_packet(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        packet: &PicaRenderDrawPacket,
    ) -> Result<PicaVertexComputeReadback, PicaVertexComputeError> {
        let batch = packet
            .vertex_shader_inputs()
            .ok_or(PicaVertexComputeError::GeometryShaderDrawUnsupported)?;
        self.execute(
            device,
            queue,
            batch,
            packet.vertex_shader(),
            packet.vertex_shader_entrypoint(),
        )
    }
}

fn required_compute_workgroups(
    vertex_count: u32,
    workgroup_limit: u32,
) -> Result<u32, PicaVertexComputeError> {
    let required_workgroups = vertex_count.div_ceil(PICA_VERTEX_COMPUTE_WORKGROUP_SIZE);
    if required_workgroups > workgroup_limit {
        return Err(PicaVertexComputeError::DispatchWorkgroupLimitExceeded {
            required_workgroups,
            limit: workgroup_limit,
        });
    }
    Ok(required_workgroups)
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

/// One PICA vertex shader result produced by the compute backend.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaVertexComputeVertex {
    pub source_index: u32,
    pub outputs: [[f32; 4]; 16],
}

/// A submitted GPU batch whose output buffer is ready to be mapped.
pub struct PicaVertexComputeReadback {
    readback: wgpu::Buffer,
    source_indices: Vec<u32>,
    vertex_count: usize,
    submission_index: wgpu::SubmissionIndex,
    _input_ranges: wgpu::Buffer,
    _input_registers: wgpu::Buffer,
    _constants: wgpu::Buffer,
    _output: wgpu::Buffer,
    _bind_group: wgpu::BindGroup,
}

impl PicaVertexComputeReadback {
    /// Waits for this submission and copies the sixteen output vec4s per vertex.
    ///
    /// Readback is intended for CPU/GPU parity checks and initial integration.
    /// A real-time renderer should keep the result on the GPU and avoid mapping
    /// every frame.
    pub fn read(
        self,
        device: &wgpu::Device,
    ) -> Result<Vec<PicaVertexComputeVertex>, PicaVertexComputeError> {
        let expected_bytes = self.vertex_count.checked_mul(16 * 16).ok_or(
            PicaVertexComputeError::BufferSizeOverflow("readback length"),
        )?;

        let decoded = (|| {
            let slice = self.readback.slice(..);
            let (sender, receiver) = mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(self.submission_index),
                    timeout: None,
                })
                .map_err(|error| PicaVertexComputeError::DevicePoll(error.to_string()))?;
            receiver
                .recv()
                .map_err(|_| PicaVertexComputeError::MapCallbackDropped)?
                .map_err(|error| PicaVertexComputeError::BufferMap(error.to_string()))?;

            let mapped = slice.get_mapped_range().map_err(|error| {
                PicaVertexComputeError::BufferMap(format!(
                    "could not access mapped output range: {error:?}"
                ))
            })?;
            if mapped.len() != expected_bytes {
                return Err(PicaVertexComputeError::ReadbackSizeMismatch {
                    expected: expected_bytes,
                    actual: mapped.len(),
                });
            }

            let mut vertices = Vec::with_capacity(self.vertex_count);
            for (vertex_index, &source_index) in self
                .source_indices
                .iter()
                .enumerate()
                .take(self.vertex_count)
            {
                let vertex_offset = vertex_index * 16 * 16;
                let mut outputs = [[0.0; 4]; 16];
                for (register_index, register) in outputs.iter_mut().enumerate() {
                    for (component_index, component) in register.iter_mut().enumerate() {
                        let offset = vertex_offset + (register_index * 4 + component_index) * 4;
                        let bytes: [u8; 4] = mapped[offset..offset + 4]
                            .try_into()
                            .expect("readback component has four bytes");
                        *component = f32::from_le_bytes(bytes);
                    }
                }
                vertices.push(PicaVertexComputeVertex {
                    source_index,
                    outputs,
                });
            }
            drop(mapped);
            Ok(vertices)
        })();

        self.readback.unmap();
        decoded
    }

    /// Reads GPU outputs while retaining the topology and instruction count of
    /// the CPU reference draw. Vertex order must match exactly.
    pub fn read_shaded_draw(
        self,
        device: &wgpu::Device,
        reference: &PicaShadedDraw,
    ) -> Result<PicaShadedDraw, PicaVertexComputeError> {
        let vertices = self.read(device)?;
        if vertices.len() != reference.vertices.len() {
            return Err(PicaVertexComputeError::ReadbackVertexCountMismatch {
                expected: reference.vertices.len(),
                actual: vertices.len(),
            });
        }

        let mut shaded_vertices = Vec::with_capacity(vertices.len());
        for (vertex_index, (actual, expected)) in
            vertices.into_iter().zip(&reference.vertices).enumerate()
        {
            if actual.source_index != expected.source_index {
                return Err(PicaVertexComputeError::ReadbackSourceIndexMismatch {
                    vertex_index,
                    expected: expected.source_index,
                    actual: actual.source_index,
                });
            }
            shaded_vertices.push(PicaShadedVertex {
                source_index: actual.source_index,
                outputs: actual.outputs,
            });
        }

        Ok(PicaShadedDraw {
            vertices: shaded_vertices,
            triangles: reference.triangles.clone(),
            executed_instructions: reference.executed_instructions,
        })
    }

    /// Resolves GPU vertex outputs through the captured PICA output map and
    /// produces the fragment-stage draw consumed by the software rasterizer.
    ///
    /// This is an intentional hybrid path: the vertex shader may run on the
    /// host GPU, while clipping, interpolation, texture/TEV, depth and blending
    /// remain on the existing CPU fragment backend.
    pub fn read_fragment_draw(
        self,
        device: &wgpu::Device,
        reference: &PicaShadedDraw,
        output_map: &PicaVertexOutputMap,
        defaults: PicaFragmentVertexDefaults,
    ) -> Result<PicaFragmentDraw, PicaVertexComputeError> {
        let shaded = self.read_shaded_draw(device, reference)?;
        PicaFragmentDraw::from_shaded_draw(
            &shaded,
            output_map,
            defaults.primary_color,
            defaults.texture_coordinates,
        )
        .map_err(PicaVertexComputeError::FragmentDraw)
    }
}

/// Errors reported while packing, dispatching or reading a PICA vertex batch.
#[derive(Debug)]
pub enum PicaVertexComputeError {
    ShaderTranslation(PicaShaderTranslationError),
    FragmentDraw(PicaFragmentDrawError),
    ProgramMismatch,
    GeometryShaderDrawUnsupported,
    EmptyBatch,
    InvalidShaderRegister {
        vertex_index: usize,
        shader_register: u8,
    },
    BufferSizeOverflow(&'static str),
    BufferBindingLimitExceeded {
        label: &'static str,
        size: u64,
        limit: u64,
    },
    DispatchWorkgroupLimitExceeded {
        required_workgroups: u32,
        limit: u32,
    },
    DevicePoll(String),
    BufferMap(String),
    MapCallbackDropped,
    ReadbackSizeMismatch {
        expected: usize,
        actual: usize,
    },
    ReadbackVertexCountMismatch {
        expected: usize,
        actual: usize,
    },
    ReadbackSourceIndexMismatch {
        vertex_index: usize,
        expected: u32,
        actual: u32,
    },
}

impl std::fmt::Display for PicaVertexComputeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ShaderTranslation(error) => {
                write!(formatter, "PICA shader translation failed: {error}")
            }
            Self::FragmentDraw(error) => {
                write!(
                    formatter,
                    "PICA compute fragment-draw conversion failed: {error}"
                )
            }
            Self::ProgramMismatch => formatter
                .write_str("PICA compute pipeline does not match the supplied shader program"),
            Self::GeometryShaderDrawUnsupported => {
                formatter.write_str("PICA geometry-shader draws require a separate input protocol")
            }
            Self::EmptyBatch => {
                formatter.write_str("an empty PICA vertex batch cannot be dispatched")
            }
            Self::InvalidShaderRegister {
                vertex_index,
                shader_register,
            } => write!(
                formatter,
                "vertex {vertex_index} contains invalid PICA input register v{shader_register}"
            ),
            Self::BufferSizeOverflow(label) => write!(formatter, "{label} buffer size overflowed"),
            Self::BufferBindingLimitExceeded { label, size, limit } => write!(
                formatter,
                "{label} buffer requires {size} bytes but the device binding limit is {limit}"
            ),
            Self::DispatchWorkgroupLimitExceeded {
                required_workgroups,
                limit,
            } => write!(
                formatter,
                "PICA compute dispatch requires {required_workgroups} workgroups but the device limit is {limit}"
            ),
            Self::DevicePoll(error) => {
                write!(formatter, "PICA compute submission polling failed: {error}")
            }
            Self::BufferMap(error) => {
                write!(formatter, "PICA compute readback mapping failed: {error}")
            }
            Self::MapCallbackDropped => {
                formatter.write_str("PICA compute readback callback was dropped")
            }
            Self::ReadbackSizeMismatch { expected, actual } => write!(
                formatter,
                "PICA compute readback has {actual} bytes; expected {expected}"
            ),
            Self::ReadbackVertexCountMismatch { expected, actual } => write!(
                formatter,
                "PICA compute readback has {actual} vertices; expected {expected}"
            ),
            Self::ReadbackSourceIndexMismatch {
                vertex_index,
                expected,
                actual,
            } => write!(
                formatter,
                "PICA compute vertex {vertex_index} has source index {actual}; expected {expected}"
            ),
        }
    }
}

impl std::error::Error for PicaVertexComputeError {}

fn check_buffer_binding_limit(
    device: &wgpu::Device,
    label: &'static str,
    size: u64,
    binding_limit: u64,
) -> Result<(), PicaVertexComputeError> {
    let buffer_limit = device.limits().max_buffer_size;
    let limit = binding_limit.min(buffer_limit);
    if size > limit {
        return Err(PicaVertexComputeError::BufferBindingLimitExceeded { label, size, limit });
    }
    Ok(())
}

fn words_as_bytes(words: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes
}

fn pica_constants_bytes(program: &PicaVertexShaderProgram) -> Vec<u8> {
    const FLOAT_BANK_BYTES: usize = 96 * 16;
    const CONSTANTS_STRUCT_BYTES: usize = FLOAT_BANK_BYTES + 16;
    let mut bytes = vec![0; CONSTANTS_STRUCT_BYTES];
    for (index, value) in program.vector_uniforms().iter().take(96).enumerate() {
        for (component_index, component) in value.iter().enumerate() {
            let offset = (index * 4 + component_index) * 4;
            bytes[offset..offset + 4].copy_from_slice(&component.to_le_bytes());
        }
    }
    bytes[FLOAT_BANK_BYTES..FLOAT_BANK_BYTES + 4]
        .copy_from_slice(&u32::from(program.boolean_uniforms_raw()).to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    const END: u32 = 0x22 << 26;

    #[test]
    fn pipeline_cache_identity_includes_entrypoint_but_excludes_runtime_constants() {
        let program = PicaVertexShaderProgram::from_words(&[END], &[], &[[1.0, 2.0, 3.0, 4.0]; 96]);
        let runtime_variant = program.clone().with_runtime_state(
            vec![[9.0, 8.0, 7.0, 6.0]; 96],
            0x8001,
            [[1, 2, 3, 4]; 4],
        );

        let original_key = PicaVertexComputePipelineCacheKey::new(&program, 0);
        let runtime_key = PicaVertexComputePipelineCacheKey::new(&runtime_variant, 0);
        let alternate_entrypoint_key = PicaVertexComputePipelineCacheKey::new(&program, 1);

        assert_eq!(original_key, runtime_key);
        assert_ne!(original_key, alternate_entrypoint_key);

        let mut keys = HashMap::new();
        keys.insert(original_key, ());
        assert!(keys.contains_key(&runtime_key));
        assert!(!keys.contains_key(&alternate_entrypoint_key));
    }

    #[test]
    fn dispatch_workgroup_count_respects_device_dimension_limit() {
        assert_eq!(required_compute_workgroups(1, 1).unwrap(), 1);
        assert_eq!(required_compute_workgroups(64, 1).unwrap(), 1);
        assert_eq!(required_compute_workgroups(65, 2).unwrap(), 2);
        assert_eq!(
            required_compute_workgroups(65, 1).unwrap_err().to_string(),
            "PICA compute dispatch requires 2 workgroups but the device limit is 1"
        );
    }

    #[test]
    fn generated_compute_wrapper_validates_as_a_complete_wgsl_module() {
        let program = PicaVertexShaderProgram::from_words(&[END], &[], &[]);
        let source = build_pica_vertex_compute_wgsl(&program, 0).unwrap();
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
    fn pica_constant_buffer_preserves_float_bank_and_boolean_mask_layout() {
        let uniforms: [[f32; 4]; 96] = std::array::from_fn(|index| {
            let value = index as f32;
            [value, value + 0.25, value + 0.5, value + 0.75]
        });
        let program = PicaVertexShaderProgram::from_words(&[END], &[], &uniforms)
            .with_special_registers(0xA55A, [[1, 2, 3, 4]; 4]);

        let bytes = pica_constants_bytes(&program);
        assert_eq!(bytes.len(), 96 * 16 + 16);

        let final_vector_offset = 95 * 16;
        assert_eq!(
            f32::from_le_bytes(
                bytes[final_vector_offset..final_vector_offset + 4]
                    .try_into()
                    .unwrap()
            ),
            95.0
        );
        assert_eq!(
            f32::from_le_bytes(
                bytes[final_vector_offset + 12..final_vector_offset + 16]
                    .try_into()
                    .unwrap()
            ),
            95.75
        );
        assert_eq!(
            u32::from_le_bytes(bytes[96 * 16..96 * 16 + 4].try_into().unwrap()),
            0xA55A
        );
        assert!(bytes[96 * 16 + 4..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn headless_compute_matches_cpu_vertex_shader_when_adapter_is_available() {
        use aceris_core::gpu::{
            FCRAM_BASE, GpuPhysicalMemory, Pica200, REG_ATTRIBBUFFER0_OFFSET,
            REG_ATTRIBBUFFERS_FORMAT_HIGH, REG_ATTRIBBUFFERS_FORMAT_LOW, REG_ATTRIBBUFFERS_LOC,
            REG_DRAWARRAYS, REG_NUMVERTICES, REG_VSH_ATTRIBUTES_PERMUTATION_HIGH,
            REG_VSH_ATTRIBUTES_PERMUTATION_LOW, REG_VSH_CODETRANSFER_DATA0,
            REG_VSH_CODETRANSFER_INDEX, REG_VSH_INPUTBUFFER_CONFIG, REG_VSH_OPDESCS_DATA0,
            REG_VSH_OPDESCS_INDEX,
        };

        const BASE: u32 = FCRAM_BASE + 0x1000;
        const MOV_O0_V0: u32 = 0x13 << 26;
        const MOV_O1_V0: u32 = (0x13 << 26) | (1 << 21);
        const END: u32 = 0x22 << 26;
        const NOP: u32 = 0x21 << 26;
        const FULL_IDENTITY_DESCRIPTOR: u32 = 0b1111 | (0x1B << 5) | (0x1B << 14) | (0x1B << 23);

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: true,
                compatible_surface: None,
                ..Default::default()
            })) {
                Ok(adapter) => adapter,
                Err(error) => {
                    eprintln!(
                        "Skipping headless PICA GPU parity test: no fallback adapter ({error})"
                    );
                    return;
                }
            };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("Aceris PICA headless compute test device"),
            required_features: wgpu::Features::empty(),
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .expect("fallback adapter should create a compute device");

        let mut gpu = Pica200::new();
        gpu.write_register(REG_ATTRIBBUFFERS_LOC, 0x0BAD_F000)
            .unwrap();
        gpu.write_register(REG_ATTRIBBUFFERS_FORMAT_LOW, 1).unwrap();
        gpu.write_register(REG_ATTRIBBUFFERS_FORMAT_HIGH, 0)
            .unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET, 0).unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET + 1, 0).unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET + 2, (1 << 16) | (1 << 28))
            .unwrap();
        gpu.write_register(REG_VSH_INPUTBUFFER_CONFIG, 0).unwrap();
        gpu.write_register(REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0)
            .unwrap();
        gpu.write_register(REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, 0)
            .unwrap();
        gpu.write_register(REG_VSH_OPDESCS_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_OPDESCS_DATA0, FULL_IDENTITY_DESCRIPTOR)
            .unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, MOV_O0_V0)
            .unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, END).unwrap();
        gpu.write_register(REG_NUMVERTICES, 3).unwrap();
        gpu.write_register(REG_DRAWARRAYS, 1).unwrap();
        let request = gpu.take_draw_requests()[0];

        let mut memory = GpuPhysicalMemory::new();
        memory.write(BASE, &[10, 20, 30]).unwrap();
        let program = gpu.vertex_shader_program();

        // Exercise the cache against a real adapter-created pipeline. A cache
        // hit must return the same compiled object, including when only runtime
        // uniform values change.
        let mut cache = PicaVertexComputePipelineCache::new();
        let first_cached_pipeline =
            cache.get_or_create(&device, &program, 0).unwrap() as *const PicaVertexComputePipeline;
        let cache_hit =
            cache.get_or_create(&device, &program, 0).unwrap() as *const PicaVertexComputePipeline;
        assert_eq!(first_cached_pipeline, cache_hit);

        let runtime_variant = program.clone().with_runtime_state(
            program.vector_uniforms().to_vec(),
            0x8001,
            *program.integer_uniforms_raw(),
        );
        let runtime_cache_hit = cache.get_or_create(&device, &runtime_variant, 0).unwrap()
            as *const PicaVertexComputePipeline;
        assert_eq!(first_cached_pipeline, runtime_cache_hit);
        assert_eq!(cache.len(), 1);

        let batch = gpu
            .fetch_draw_vertex_shader_inputs(&request, &memory, BASE)
            .unwrap();
        let cpu = batch.shade_reference(&program, 0).unwrap();

        let pipeline = PicaVertexComputePipeline::new(&device, &program, 0).unwrap();
        assert!(pipeline.is_compatible_with(&program, 0));
        assert!(!pipeline.is_compatible_with(&program, 1));
        let actual = pipeline
            .execute(&device, &queue, &batch, &program, 0)
            .unwrap()
            .read_shaded_draw(&device, &cpu)
            .unwrap();

        assert_eq!(actual, cpu);

        // Verify that the GPU readback can cross the PICA semantic output map
        // and become the fragment-stage vertex stream used by the CPU renderer.
        let unused_row = 0x1F1F_1F1F;
        let output_map = PicaVertexOutputMap::from_registers([
            0x0302_0100,
            unused_row,
            unused_row,
            unused_row,
            unused_row,
            unused_row,
            unused_row,
        ])
        .unwrap();
        let defaults = PicaFragmentVertexDefaults::default();
        let expected_fragment = PicaFragmentDraw::from_shaded_draw(
            &cpu,
            &output_map,
            defaults.primary_color,
            defaults.texture_coordinates,
        )
        .unwrap();
        let actual_fragment = pipeline
            .execute(&device, &queue, &batch, &program, 0)
            .unwrap()
            .read_fragment_draw(&device, &cpu, &output_map, defaults)
            .unwrap();
        assert_eq!(actual_fragment, expected_fragment);
        assert_eq!(actual_fragment.triangles(), expected_fragment.triangles());
        assert_eq!(
            actual_fragment.source_indices(),
            expected_fragment.source_indices()
        );

        const MOV_O0_C0: u32 = (0x13 << 26) | (0x20 << 12);
        let c0 = [0.125, 0.25, 0.5, 0.75];
        let constant_program = PicaVertexShaderProgram::from_words(
            &[MOV_O0_C0, END],
            &[FULL_IDENTITY_DESCRIPTOR],
            &[c0; 96],
        )
        .with_special_registers(0x8001, [[0; 4]; 4]);
        let constant_cpu = batch.shade_reference(&constant_program, 0).unwrap();
        let constant_pipeline =
            PicaVertexComputePipeline::new(&device, &constant_program, 0).unwrap();
        let constant_actual = constant_pipeline
            .execute(&device, &queue, &batch, &constant_program, 0)
            .unwrap()
            .read_shaded_draw(&device, &constant_cpu)
            .unwrap();
        assert_eq!(constant_actual, constant_cpu);

        // IFU b3 selects between two structured branches. The same compiled
        // pipeline must honor the updated boolean uniform without recompilation.
        let conditional_program = PicaVertexShaderProgram::from_words(
            &[
                (0x27 << 26) | (3 << 22) | (4 << 10) | 1,
                MOV_O0_V0,
                NOP,
                NOP,
                MOV_O1_V0,
                END,
            ],
            &[FULL_IDENTITY_DESCRIPTOR],
            &[],
        )
        .with_special_registers(1 << 3, [[0; 4]; 4]);
        let conditional_pipeline =
            PicaVertexComputePipeline::new(&device, &conditional_program, 0).unwrap();
        let true_cpu = batch.shade_reference(&conditional_program, 0).unwrap();
        let true_gpu = conditional_pipeline
            .execute(&device, &queue, &batch, &conditional_program, 0)
            .unwrap()
            .read_shaded_draw(&device, &true_cpu)
            .unwrap();
        assert_eq!(true_gpu, true_cpu);

        let false_program = conditional_program.clone().with_runtime_state(
            conditional_program.vector_uniforms().to_vec(),
            0,
            *conditional_program.integer_uniforms_raw(),
        );
        assert!(conditional_pipeline.is_compatible_with(&false_program, 0));
        let false_cpu = batch.shade_reference(&false_program, 0).unwrap();
        let false_gpu = conditional_pipeline
            .execute(&device, &queue, &batch, &false_program, 0)
            .unwrap()
            .read_shaded_draw(&device, &false_cpu)
            .unwrap();
        assert_eq!(false_gpu, false_cpu);
    }

    #[test]
    fn compute_wrapper_uses_the_requested_entrypoint() {
        const MOV_O0_V0: u32 = 0x13 << 26;
        const END: u32 = 0x22 << 26;
        const FULL_IDENTITY_DESCRIPTOR: u32 = 0b1111 | (0x1B << 5) | (0x1B << 14) | (0x1B << 23);
        let program = PicaVertexShaderProgram::from_words(
            &[END, MOV_O0_V0, END],
            &[FULL_IDENTITY_DESCRIPTOR],
            &[],
        );
        let main = build_pica_vertex_compute_wgsl(&program, 0).unwrap();
        let alternate = build_pica_vertex_compute_wgsl(&program, 1).unwrap();
        assert_ne!(main, alternate);
        assert!(!main.contains("pica_1_a"));
        assert!(alternate.contains("pica_1_a"));
        assert!(matches!(
            build_pica_vertex_compute_wgsl(&program, 3),
            Err(PicaShaderTranslationError::InvalidEntrypoint { entrypoint: 3 })
        ));
    }

    #[test]
    fn compute_wrapper_keeps_runtime_constants_out_of_the_shader_source() {
        let program_a =
            PicaVertexShaderProgram::from_words(&[END], &[], &[[1.0, 2.0, 3.0, 4.0]; 96]);
        let program_b = program_a.clone().with_runtime_state(
            vec![[9.0, 8.0, 7.0, 6.0]; 96],
            0x8001,
            [[1, 2, 3, 4]; 4],
        );

        let first = build_pica_vertex_compute_wgsl(&program_a, 0).unwrap();
        let second = build_pica_vertex_compute_wgsl(&program_b, 0).unwrap();

        assert_eq!(first, second);
        assert_eq!(program_a.pipeline_key(), program_b.pipeline_key());
    }
}
