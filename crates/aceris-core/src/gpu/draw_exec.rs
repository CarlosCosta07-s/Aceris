//! Runs the vertex and geometry shader stages of a captured PICA200 draw request.
//!
//! `Pica200::shade_draw` resolves vertex indices, fetches and converts
//! attributes, binds them to shader registers v0-v15, and executes the vertex
//! shader. GeometryPrimitive requests are then routed through the configured
//! point, fixed-primitive or variable-primitive geometry-shader input path.
//!
//! What this stage does not do: it applies no output map (o0-o15 are returned
//! raw, so the caller still decides which register is the position), no
//! clipping, culling or rasterization, and it does not translate the raw
//! GPUREG_ATTRIBBUFFERS_LOC; the caller passes the resolved physical base.
//! Vertex layout and shader-input registers are read from the live register
//! bank, so run this before the command list changes them. Draw-time state
//! (index buffer layout, vertex count, vertex offset, primitive mode) comes
//! from the request, which captured it at the trigger write.
//!
//! Two behaviors rest on public documentation and are not independently
//! verified: GPUREG_VERTEX_OFFSET is a signed offset added to every vertex
//! index (for both array and indexed draws), and attribute components the
//! vertex format does not supply read as (0, 0, 0, 1).

use std::collections::HashMap;
use std::ops::Range;

use super::{
    GSH_FLOAT_UNIFORM_COUNT, GpuPhysicalMemory, IndexBufferError, NumericVertexAttribute, Pica200,
    PicaDrawError, PicaDrawKind, PicaDrawRequest, PicaGeometryInputMode, PicaGeometryShaderProgram,
    PicaGeometryStageState, PicaImmediateVertex, PicaPrimitiveMode, PicaShaderExecError,
    PicaVertexShaderProgram, REG_PRIMITIVE_CONFIG, REG_VSH_OUTMAP_MASK, SHADER_INPUT_REGISTERS,
    SHADER_OUTPUT_REGISTERS, VertexInputError, VertexShaderInputError,
};

/// Value of an attribute component that the vertex format does not supply.
const MISSING_COMPONENT_DEFAULTS: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
const MAX_GEOMETRY_DRAW_PRIMITIVES: usize = 16_384;
/// Aggregate VSH + GSH instructions permitted for one captured draw.
/// This is a host-side safety budget, not a PICA200 hardware limit.
pub const MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS: u64 = 16_000_000;

/// Adds one shader invocation to the aggregate draw budget without wrapping.
fn account_draw_shader_instructions(
    total: &mut u64,
    executed: usize,
) -> Result<(), PicaDrawExecError> {
    let executed = u64::try_from(executed).unwrap_or(u64::MAX);
    let next_total = (*total).checked_add(executed).unwrap_or(u64::MAX);
    if next_total > MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS {
        return Err(PicaDrawExecError::DrawShaderInstructionBudgetExceeded {
            budget: MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS,
        });
    }
    *total = next_total;
    Ok(())
}

/// One vertex after the vertex shader, with its raw o0-o15 outputs.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaShadedVertex {
    /// Vertex index after the vertex offset was applied.
    pub source_index: u32,
    pub outputs: [[f32; 4]; SHADER_OUTPUT_REGISTERS],
}

/// Result of shading one draw. Triangle entries index into `vertices`.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaShadedDraw {
    pub vertices: Vec<PicaShadedVertex>,
    pub triangles: Vec<[usize; 3]>,
    pub executed_instructions: u64,
}

/// One populated shader input register captured before PICA vertex execution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PicaDrawVertexInputRegister {
    pub shader_register: u8,
    pub value: [f32; 4],
}

/// One distinct source vertex in a backend-neutral shader-input batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PicaDrawVertexShaderInput {
    source_index: u32,
    register_range: Range<usize>,
}

impl PicaDrawVertexShaderInput {
    pub const fn source_index(&self) -> u32 {
        self.source_index
    }
}

/// Input-register snapshot for a non-geometry PICA draw.
///
/// Register values are stored sparsely and in ascending shader-register order.
/// Registers not present in a vertex's slice have the PICA input default [0; 4].
/// Triangle entries index into `vertices`; repeated source indices share one
/// captured input record.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaDrawVertexInputBatch {
    vertices: Vec<PicaDrawVertexShaderInput>,
    registers: Vec<PicaDrawVertexInputRegister>,
    triangles: Vec<[usize; 3]>,
}

impl PicaDrawVertexInputBatch {
    pub fn vertices(&self) -> &[PicaDrawVertexShaderInput] {
        &self.vertices
    }

    pub fn triangles(&self) -> &[[usize; 3]] {
        &self.triangles
    }

    /// Returns the populated shader registers for one deduplicated vertex.
    pub fn input_registers(&self, vertex_index: usize) -> Option<&[PicaDrawVertexInputRegister]> {
        let vertex = self.vertices.get(vertex_index)?;
        self.registers.get(vertex.register_range.clone())
    }

    /// Executes the captured inputs with the reference CPU vertex-shader interpreter.
    ///
    /// This can be used after the live PICA registers or guest memory have
    /// changed: the returned result depends only on this batch and the supplied
    /// immutable shader snapshot.
    pub fn shade_reference(
        &self,
        program: &PicaVertexShaderProgram,
        shader_entry: usize,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        let mut vertices = Vec::with_capacity(self.vertices.len());
        let mut executed_instructions = 0u64;

        for (vertex_index, input_vertex) in self.vertices.iter().enumerate() {
            let mut inputs = [[0.0f32; 4]; SHADER_INPUT_REGISTERS];
            for binding in self.input_registers(vertex_index).unwrap_or(&[]) {
                inputs[usize::from(binding.shader_register)] = binding.value;
            }

            let output =
                program
                    .run(shader_entry, &inputs)
                    .map_err(|error| PicaDrawExecError::Shader {
                        source_index: input_vertex.source_index(),
                        error,
                    })?;
            account_draw_shader_instructions(
                &mut executed_instructions,
                output.executed_instructions,
            )?;
            vertices.push(PicaShadedVertex {
                source_index: input_vertex.source_index(),
                outputs: output.outputs,
            });
        }

        Ok(PicaShadedDraw {
            vertices,
            triangles: self.triangles.clone(),
            executed_instructions,
        })
    }
}

/// Failure while shading a draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PicaDrawExecError {
    Draw(PicaDrawError),
    Index(IndexBufferError),
    Vertex(VertexInputError),
    ShaderInput(VertexShaderInputError),
    Shader {
        source_index: u32,
        error: PicaShaderExecError,
    },
    /// Index plus the signed vertex offset left the u32 range.
    VertexIndexOutOfRange {
        index: u32,
        offset: i32,
    },
    /// Fixed attributes that the fixed-attribute registers did not resolve.
    UnresolvedFixedAttributes {
        mask: u16,
    },
    /// Two attributes map to the same shader register; precedence is undocumented.
    DuplicateShaderRegister {
        register: u8,
    },
    /// The draw uses geometry topology but the PICA geometry stage is disabled.
    GeometryShaderDisabled,
    /// The geometry shader input count is not a whole number of VSH output groups.
    GeometryInputCountNotDivisible {
        input_attributes: usize,
        attributes_per_vertex: usize,
    },
    /// The VSH output count register disagrees with the enabled output-register mask.
    VertexOutputAttributeCountMismatch {
        declared: usize,
        enabled: usize,
    },
    /// The draw ended with an incomplete geometry-shader input group.
    GeometryInputBatchIncomplete {
        expected: usize,
        actual: usize,
    },
    /// A geometry shader emitted an output group inconsistent with its output mask.
    GeometryOutputAttributeCountMismatch {
        expected: usize,
        actual: usize,
    },
    /// The draw exceeded the aggregate geometry-emission safety limit.
    GeometryDrawPrimitiveBudgetExceeded {
        budget: usize,
    },
    /// The accumulated VSH + GSH work for this draw exceeded the host safety budget.
    DrawShaderInstructionBudgetExceeded {
        budget: u64,
    },
    /// The GS input mode uses an unsupported/reserved encoding.
    GeometryInputModeUnsupported {
        mode: u8,
    },
    /// Fixed-primitive GS stride must match the number of VSH outputs per vertex.
    GeometryFixedPrimitiveStrideMismatch {
        vertex_output_count: usize,
        configured_stride: usize,
    },
    /// The fixed-primitive input buffer would exceed the 96 GSH float constants.
    GeometryFixedUniformRangeOutOfBounds {
        start: usize,
        count: usize,
        available: usize,
    },
    /// The variable GS input mode and USE_GS bit 31 must be enabled together.
    GeometryVariableFlagMismatch {
        input_mode: u8,
        variable_primitive: bool,
    },
    /// The variable-primitive protocol requires an indexed draw; its first index is a count.
    GeometryVariableModeRequiresIndexedDraw,
    /// A variable-primitive batch marker must request at least one VSH vertex.
    GeometryVariablePrimitiveCountInvalid {
        count: u32,
    },
    /// The draw does not contain all vertex indices announced by a batch marker.
    GeometryVariableBatchIncomplete {
        expected_vertices: usize,
        actual_vertices: usize,
    },
    /// Variable input attributes would overflow c1-c95 (c0 stores the vertex count).
    GeometryVariableUniformRangeOutOfBounds {
        required: usize,
        available: usize,
    },
    /// The generic vertex-input batch path cannot flatten geometry-stage protocols.
    GeometryShaderInputBatchUnsupported,
    /// The caller attempted to execute the geometry path for another topology.
    GeometryModeRequired,
    /// The attribute-to-register permutation names a register above v15.
    ShaderRegisterOutOfRange {
        register: u8,
    },
}

impl std::fmt::Display for PicaDrawExecError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Draw(error) => write!(formatter, "draw preparation failed: {error}"),
            Self::Index(error) => write!(formatter, "index fetch failed: {error}"),
            Self::Vertex(error) => write!(formatter, "vertex fetch failed: {error:?}"),
            Self::ShaderInput(error) => write!(formatter, "shader input setup failed: {error}"),
            Self::Shader {
                source_index,
                error,
            } => write!(
                formatter,
                "shader failed for vertex {source_index}: {error}"
            ),
            Self::VertexIndexOutOfRange { index, offset } => write!(
                formatter,
                "vertex index {index} with offset {offset} is outside the 32-bit range"
            ),
            Self::UnresolvedFixedAttributes { mask } => {
                write!(formatter, "fixed attributes {mask:#06x} have no value")
            }
            Self::DuplicateShaderRegister { register } => write!(
                formatter,
                "more than one attribute targets shader register v{register}"
            ),
            Self::GeometryShaderDisabled => {
                formatter.write_str("PICA geometry shader is disabled for this draw")
            }
            Self::GeometryInputCountNotDivisible {
                input_attributes,
                attributes_per_vertex,
            } => write!(
                formatter,
                "geometry shader needs {input_attributes} input attributes, which is not divisible by the {attributes_per_vertex} VSH outputs per vertex"
            ),
            Self::VertexOutputAttributeCountMismatch { declared, enabled } => write!(
                formatter,
                "PICA declares {declared} vertex outputs but the VSH mask enables {enabled}"
            ),
            Self::GeometryInputBatchIncomplete { expected, actual } => write!(
                formatter,
                "geometry shader input batch ended at {actual} of {expected} attributes"
            ),
            Self::GeometryOutputAttributeCountMismatch { expected, actual } => write!(
                formatter,
                "geometry shader emitted {actual} output attributes but its mask selects {expected}"
            ),
            Self::GeometryDrawPrimitiveBudgetExceeded { budget } => write!(
                formatter,
                "geometry draw exceeded the {budget}-primitive safety limit"
            ),
            Self::DrawShaderInstructionBudgetExceeded { budget } => write!(
                formatter,
                "draw shader execution exceeded the {budget}-instruction aggregate safety budget"
            ),
            Self::GeometryInputModeUnsupported { mode } => write!(
                formatter,
                "PICA geometry input mode {mode} is not supported by the current executor"
            ),
            Self::GeometryFixedPrimitiveStrideMismatch {
                vertex_output_count,
                configured_stride,
            } => write!(
                formatter,
                "fixed geometry primitive stride {configured_stride} differs from {vertex_output_count} VSH outputs per vertex"
            ),
            Self::GeometryFixedUniformRangeOutOfBounds {
                start,
                count,
                available,
            } => write!(
                formatter,
                "fixed geometry input range {start}..{} exceeds {available} GSH c-registers",
                start.saturating_add(*count)
            ),
            Self::GeometryVariableFlagMismatch {
                input_mode,
                variable_primitive,
            } => write!(
                formatter,
                "GS input mode {input_mode} conflicts with variable-primitive flag {variable_primitive}"
            ),
            Self::GeometryVariableModeRequiresIndexedDraw => {
                formatter.write_str("variable geometry primitives require an indexed draw")
            }
            Self::GeometryVariablePrimitiveCountInvalid { count } => {
                write!(
                    formatter,
                    "variable geometry primitive count {count} is invalid"
                )
            }
            Self::GeometryVariableBatchIncomplete {
                expected_vertices,
                actual_vertices,
            } => write!(
                formatter,
                "variable geometry batch announced {expected_vertices} vertices but only {actual_vertices} remain"
            ),
            Self::GeometryVariableUniformRangeOutOfBounds {
                required,
                available,
            } => write!(
                formatter,
                "variable geometry batch needs {required} GSH uniform registers but only {available} are available"
            ),
            Self::GeometryShaderInputBatchUnsupported => formatter.write_str(
                "generic PICA vertex-input capture does not yet model geometry-shader input protocols",
            ),
            Self::GeometryModeRequired => {
                formatter.write_str("PICA geometry draw requires geometry primitive mode")
            }
            Self::ShaderRegisterOutOfRange { register } => {
                write!(formatter, "shader register v{register} does not exist")
            }
        }
    }
}

impl std::error::Error for PicaDrawExecError {}

impl From<PicaDrawError> for PicaDrawExecError {
    fn from(error: PicaDrawError) -> Self {
        Self::Draw(error)
    }
}

impl From<IndexBufferError> for PicaDrawExecError {
    fn from(error: IndexBufferError) -> Self {
        Self::Index(error)
    }
}

impl From<VertexInputError> for PicaDrawExecError {
    fn from(error: VertexInputError) -> Self {
        Self::Vertex(error)
    }
}

impl From<VertexShaderInputError> for PicaDrawExecError {
    fn from(error: VertexShaderInputError) -> Self {
        Self::ShaderInput(error)
    }
}

/// Expands an attribute to four lanes, filling missing ones with (0, 0, 0, 1).
fn shader_input_vector(attribute: &NumericVertexAttribute) -> [f32; 4] {
    let mut vector = MISSING_COMPONENT_DEFAULTS;
    let supplied = usize::from(attribute.component_count).min(4);
    vector[..supplied].copy_from_slice(&attribute.components[..supplied]);
    vector
}

impl Pica200 {
    /// Like `shade_draw`, but starts at the entrypoint held in GPUREG_VSH_ENTRYPOINT.
    pub fn shade_draw_at_registered_entrypoint(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        program: &PicaVertexShaderProgram,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        self.shade_draw(
            request,
            memory,
            resolved_physical_byte_base,
            program,
            self.vertex_shader_entrypoint(),
        )
    }

    /// Shades every distinct vertex referenced by the draw's triangles.
    ///
    /// `resolved_physical_byte_base` is the caller-translated physical address
    /// of GPUREG_ATTRIBBUFFERS_LOC. `program` is a snapshot of the uploaded
    /// shader (see `Pica200::vertex_shader_program`) and `shader_entry` is the
    /// instruction index to start from; the entry-point register is not
    /// decoded, so the caller supplies it.
    pub fn shade_draw(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        program: &PicaVertexShaderProgram,
        shader_entry: usize,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        if request.primitive_mode == super::draw::PicaPrimitiveMode::GeometryPrimitive {
            let geometry_program = self.geometry_shader_program();
            return self.shade_geometry_draw(
                request,
                memory,
                resolved_physical_byte_base,
                program,
                &geometry_program,
                shader_entry,
            );
        }

        let batch =
            self.fetch_draw_vertex_shader_inputs(request, memory, resolved_physical_byte_base)?;
        batch.shade_reference(program, shader_entry)
    }

    /// Captures shader-ready v0-v15 inputs for a non-geometry draw.
    ///
    /// Attribute fetch, fixed-attribute resolution, permutation, missing-lane
    /// defaults, index-offset handling, and vertex deduplication use the same
    /// path as `shade_draw`. The returned batch is compact: only populated
    /// input registers are stored. A backend reconstructs the 16-register array
    /// by zero-initializing it and applying `input_registers(vertex_index)`.
    ///
    /// Geometry primitives are rejected because their VSH-to-GSH protocol is
    /// not equivalent to an ordinary triangle-list/strip/fan batch.
    pub fn fetch_draw_vertex_shader_inputs(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
    ) -> Result<PicaDrawVertexInputBatch, PicaDrawExecError> {
        if request.primitive_mode == super::draw::PicaPrimitiveMode::GeometryPrimitive {
            return Err(PicaDrawExecError::GeometryShaderInputBatchUnsupported);
        }

        let triangles = request.assemble_triangles()?;
        let vertex_count = request.vertex_count as usize;
        let offset = request.raw_vertex_offset as i32;
        let raw_indices: Vec<u32> = match request.kind {
            PicaDrawKind::Arrays => (0..request.vertex_count).collect(),
            PicaDrawKind::Elements => request.index_buffer.read_indices(
                memory,
                resolved_physical_byte_base,
                0,
                vertex_count,
            )?,
        };
        let shaded_indices = raw_indices
            .iter()
            .map(|&index| {
                u32::try_from(i64::from(index) + i64::from(offset))
                    .map_err(|_| PicaDrawExecError::VertexIndexOutOfRange { index, offset })
            })
            .collect::<Result<Vec<u32>, _>>()?;

        let input_layout = self.vertex_shader_input_state()?.layout;
        let mut slots: HashMap<u32, usize> = HashMap::new();
        let mut batch = PicaDrawVertexInputBatch {
            vertices: Vec::new(),
            registers: Vec::new(),
            triangles: Vec::with_capacity(triangles.len()),
        };

        for triangle in triangles {
            let mut slot_triple = [0usize; 3];
            for (corner, &position) in triangle.iter().enumerate() {
                let source_index = shaded_indices[position as usize];
                if let Some(&slot) = slots.get(&source_index) {
                    slot_triple[corner] = slot;
                    continue;
                }

                let fetched = self.read_numeric_vertex_at_physical_base(
                    memory,
                    resolved_physical_byte_base,
                    source_index,
                )?;
                let bindings = input_layout.bind_vertex(&fetched);
                if bindings.unresolved_fixed_attribute_mask != 0 {
                    return Err(PicaDrawExecError::UnresolvedFixedAttributes {
                        mask: bindings.unresolved_fixed_attribute_mask,
                    });
                }

                let register_start = batch.registers.len();
                let mut bound = [false; SHADER_INPUT_REGISTERS];
                for binding in &bindings.attributes {
                    let register = usize::from(binding.shader_register);
                    if register >= SHADER_INPUT_REGISTERS {
                        return Err(PicaDrawExecError::ShaderRegisterOutOfRange {
                            register: binding.shader_register,
                        });
                    }
                    if bound[register] {
                        return Err(PicaDrawExecError::DuplicateShaderRegister {
                            register: binding.shader_register,
                        });
                    }
                    bound[register] = true;
                    batch.registers.push(PicaDrawVertexInputRegister {
                        shader_register: binding.shader_register,
                        value: shader_input_vector(&binding.value),
                    });
                }
                batch.registers[register_start..]
                    .sort_unstable_by_key(|register| register.shader_register);

                let slot = batch.vertices.len();
                batch.vertices.push(PicaDrawVertexShaderInput {
                    source_index,
                    register_range: register_start..batch.registers.len(),
                });
                slots.insert(source_index, slot);
                slot_triple[corner] = slot;
            }
            batch.triangles.push(slot_triple);
        }

        Ok(batch)
    }

    /// Shades a batch of immediate-mode vertices and assembles their triangles.
    ///
    /// `vertices` are the completed vertices drained with
    /// `Pica200::take_immediate_vertices`. Each packed attribute `i` is bound
    /// to the shader register chosen by the VSH attribute permutation, then the
    /// vertex shader runs once per vertex. Triangles are assembled from the
    /// batch under the current GPUREG_PRIMITIVE_CONFIG topology, so entry `i`
    /// of the returned `vertices` is immediate vertex `i` and
    /// `PicaShadedVertex::source_index` is that position.
    ///
    /// The flow follows the Azahar immediate-mode path (`PicaCore::DrawImmediate`
    /// and `ShaderUnit::LoadInput`), see `docs/AZAHAR_PROVENANCE.md`. Known
    /// differences from that reference:
    /// - Strip and fan assembly restart with every batch; Azahar keeps its
    ///   primitive assembler between immediate vertices until a restart.
    /// - The GeometryPrimitive topology is rejected; the geometry-shader path
    ///   consumes draw requests, not immediate vertices.
    /// - An attribute the guest did not supply leaves its register at zero,
    ///   whereas Azahar would reuse the previous vertex's stale value.
    pub fn shade_immediate_vertices(
        &self,
        vertices: &[PicaImmediateVertex],
        program: &PicaVertexShaderProgram,
        shader_entry: usize,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        let primitive_mode =
            PicaPrimitiveMode::from_register(self.register(REG_PRIMITIVE_CONFIG).unwrap_or(0));
        let vertex_count = u32::try_from(vertices.len()).unwrap_or(u32::MAX);
        let assembled = primitive_mode.assemble_triangles(vertex_count)?;

        let input_layout = self.vertex_shader_input_state()?.layout;
        let attribute_count = usize::from(input_layout.attribute_count());

        let mut shaded_vertices = Vec::with_capacity(vertices.len());
        let mut executed_instructions = 0u64;

        for (position, immediate) in vertices.iter().enumerate() {
            let source_index = position as u32;
            let mut inputs = [[0.0f32; 4]; SHADER_INPUT_REGISTERS];
            let mut bound = [false; SHADER_INPUT_REGISTERS];

            for attribute_index in 0..attribute_count {
                let Some(attribute) = immediate.attribute(attribute_index) else {
                    continue;
                };
                let Some(shader_register) =
                    input_layout.shader_register_for_attribute(attribute_index)
                else {
                    continue;
                };
                let register = usize::from(shader_register);
                if register >= SHADER_INPUT_REGISTERS {
                    return Err(PicaDrawExecError::ShaderRegisterOutOfRange {
                        register: shader_register,
                    });
                }
                if bound[register] {
                    return Err(PicaDrawExecError::DuplicateShaderRegister {
                        register: shader_register,
                    });
                }
                bound[register] = true;
                inputs[register] = shader_input_vector(&attribute.to_numeric());
            }

            let output =
                program
                    .run(shader_entry, &inputs)
                    .map_err(|error| PicaDrawExecError::Shader {
                        source_index,
                        error,
                    })?;
            account_draw_shader_instructions(
                &mut executed_instructions,
                output.executed_instructions,
            )?;
            shaded_vertices.push(PicaShadedVertex {
                source_index,
                outputs: output.outputs,
            });
        }

        let triangles = assembled
            .into_iter()
            .map(|triangle| triangle.map(|corner| corner as usize))
            .collect();

        Ok(PicaShadedDraw {
            vertices: shaded_vertices,
            triangles,
            executed_instructions,
        })
    }

    /// Executes a geometry-shader draw using the current GSH upload state.
    ///
    /// Point, fixed-primitive and variable-primitive input modes are selected
    /// from the current PICA register snapshot.
    pub fn shade_geometry_draw_at_registered_entrypoint(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        vertex_program: &PicaVertexShaderProgram,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        let geometry_program = self.geometry_shader_program();
        self.shade_geometry_draw(
            request,
            memory,
            resolved_physical_byte_base,
            vertex_program,
            &geometry_program,
            self.vertex_shader_entrypoint(),
        )
    }

    /// Runs VSH for each draw vertex, groups its outputs as GSH point inputs,
    /// and expands emitted GS triangles into the shared shaded-draw structure.
    pub fn shade_geometry_draw(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        vertex_program: &PicaVertexShaderProgram,
        geometry_program: &PicaGeometryShaderProgram,
        vertex_shader_entry: usize,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        if request.primitive_mode != super::draw::PicaPrimitiveMode::GeometryPrimitive {
            return Err(PicaDrawExecError::GeometryModeRequired);
        }
        let geometry_state = self.geometry_stage_state();
        if !geometry_state.geometry_shader_enabled {
            return Err(PicaDrawExecError::GeometryShaderDisabled);
        }
        match geometry_state.input_mode {
            PicaGeometryInputMode::VariablePrimitive => {
                if !geometry_state.variable_primitive {
                    return Err(PicaDrawExecError::GeometryVariableFlagMismatch {
                        input_mode: geometry_state.input_mode_raw,
                        variable_primitive: false,
                    });
                }
                return self.shade_variable_geometry_draw(
                    request,
                    memory,
                    resolved_physical_byte_base,
                    vertex_program,
                    geometry_program,
                    vertex_shader_entry,
                    geometry_state,
                );
            }
            PicaGeometryInputMode::FixedPrimitive => {
                if geometry_state.variable_primitive {
                    return Err(PicaDrawExecError::GeometryVariableFlagMismatch {
                        input_mode: geometry_state.input_mode_raw,
                        variable_primitive: true,
                    });
                }
                return self.shade_fixed_geometry_draw(
                    request,
                    memory,
                    resolved_physical_byte_base,
                    vertex_program,
                    geometry_program,
                    vertex_shader_entry,
                    geometry_state,
                );
            }
            PicaGeometryInputMode::Point => {
                if geometry_state.variable_primitive {
                    return Err(PicaDrawExecError::GeometryVariableFlagMismatch {
                        input_mode: geometry_state.input_mode_raw,
                        variable_primitive: true,
                    });
                }
            }
            PicaGeometryInputMode::Unknown(_) => {
                return Err(PicaDrawExecError::GeometryInputModeUnsupported {
                    mode: geometry_state.input_mode_raw,
                });
            }
        }

        let config = geometry_program.config();
        let geometry_input_count = usize::from(config.input_attribute_count);
        let vertex_output_count = usize::from(geometry_state.vertex_shader_output_attribute_count);
        let vertex_output_mask = self.register(REG_VSH_OUTMAP_MASK).unwrap_or(0) as u16;
        let vertex_output_registers: Vec<usize> = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| vertex_output_mask & (1 << register) != 0)
            .collect();

        if vertex_output_count != vertex_output_registers.len() {
            return Err(PicaDrawExecError::VertexOutputAttributeCountMismatch {
                declared: vertex_output_count,
                enabled: vertex_output_registers.len(),
            });
        }
        if vertex_output_count == 0 || geometry_input_count % vertex_output_count != 0 {
            return Err(PicaDrawExecError::GeometryInputCountNotDivisible {
                input_attributes: geometry_input_count,
                attributes_per_vertex: vertex_output_count,
            });
        }
        if !config.program_upload_complete {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::GeometryShaderProgramNotReady,
            });
        }
        if !config.is_geometry_shader_mode() {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::GeometryShaderModeNotSelected {
                    mode: config.shader_mode_raw,
                },
            });
        }
        if config.input_to_uniform_raw != 0 {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::UnsupportedGeometryInputMode {
                    input_to_uniform: config.input_to_uniform_raw,
                },
            });
        }

        let offset = request.raw_vertex_offset as i32;
        let raw_indices: Vec<u32> = match request.kind {
            PicaDrawKind::Arrays => (0..request.vertex_count).collect(),
            PicaDrawKind::Elements => request.index_buffer.read_indices(
                memory,
                resolved_physical_byte_base,
                0,
                request.vertex_count as usize,
            )?,
        };
        let shaded_indices = raw_indices
            .iter()
            .map(|&index| {
                u32::try_from(i64::from(index) + i64::from(offset))
                    .map_err(|_| PicaDrawExecError::VertexIndexOutOfRange { index, offset })
            })
            .collect::<Result<Vec<u32>, _>>()?;
        let input_layout = self.vertex_shader_input_state()?.layout;
        let geometry_output_mask = config.output_register_mask;
        let geometry_output_registers: Vec<usize> = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| geometry_output_mask & (1 << register) != 0)
            .collect();

        let mut cached_outputs: HashMap<u32, [[f32; 4]; SHADER_OUTPUT_REGISTERS]> = HashMap::new();
        let mut vertices = Vec::new();
        let mut triangles = Vec::new();
        let mut executed_instructions = 0u64;
        let mut input_batch = Vec::with_capacity(geometry_input_count);
        let mut input_batch_source = 0u32;

        for source_index in shaded_indices {
            let outputs = if let Some(outputs) = cached_outputs.get(&source_index) {
                *outputs
            } else {
                let fetched = self.read_numeric_vertex_at_physical_base(
                    memory,
                    resolved_physical_byte_base,
                    source_index,
                )?;
                let bindings = input_layout.bind_vertex(&fetched);
                if bindings.unresolved_fixed_attribute_mask != 0 {
                    return Err(PicaDrawExecError::UnresolvedFixedAttributes {
                        mask: bindings.unresolved_fixed_attribute_mask,
                    });
                }

                let mut inputs = [[0.0f32; 4]; SHADER_INPUT_REGISTERS];
                let mut bound = [false; SHADER_INPUT_REGISTERS];
                for binding in &bindings.attributes {
                    let register = usize::from(binding.shader_register);
                    if register >= SHADER_INPUT_REGISTERS {
                        return Err(PicaDrawExecError::ShaderRegisterOutOfRange {
                            register: binding.shader_register,
                        });
                    }
                    if bound[register] {
                        return Err(PicaDrawExecError::DuplicateShaderRegister {
                            register: binding.shader_register,
                        });
                    }
                    bound[register] = true;
                    inputs[register] = shader_input_vector(&binding.value);
                }

                let output = vertex_program
                    .run(vertex_shader_entry, &inputs)
                    .map_err(|error| PicaDrawExecError::Shader {
                        source_index,
                        error,
                    })?;
                account_draw_shader_instructions(
                    &mut executed_instructions,
                    output.executed_instructions,
                )?;
                cached_outputs.insert(source_index, output.outputs);
                output.outputs
            };

            if input_batch.is_empty() {
                input_batch_source = source_index;
            }
            input_batch.extend(
                vertex_output_registers
                    .iter()
                    .map(|register| outputs[*register]),
            );

            if input_batch.len() == geometry_input_count {
                let geometry_output = geometry_program.run(&input_batch).map_err(|error| {
                    PicaDrawExecError::Shader {
                        source_index: input_batch_source,
                        error,
                    }
                })?;
                account_draw_shader_instructions(
                    &mut executed_instructions,
                    geometry_output.executed_instructions,
                )?;

                for primitive in geometry_output.emitted_primitives {
                    if triangles.len() >= MAX_GEOMETRY_DRAW_PRIMITIVES {
                        return Err(PicaDrawExecError::GeometryDrawPrimitiveBudgetExceeded {
                            budget: MAX_GEOMETRY_DRAW_PRIMITIVES,
                        });
                    }
                    let base = vertices.len();
                    for attributes in primitive.vertices {
                        if attributes.len() != geometry_output_registers.len() {
                            return Err(PicaDrawExecError::GeometryOutputAttributeCountMismatch {
                                expected: geometry_output_registers.len(),
                                actual: attributes.len(),
                            });
                        }
                        let mut outputs = [[0.0; 4]; SHADER_OUTPUT_REGISTERS];
                        for (attribute, register) in
                            attributes.into_iter().zip(&geometry_output_registers)
                        {
                            outputs[*register] = attribute;
                        }
                        vertices.push(PicaShadedVertex {
                            source_index: input_batch_source,
                            outputs,
                        });
                    }
                    triangles.push(if primitive.winding_reversed {
                        [base, base + 2, base + 1]
                    } else {
                        [base, base + 1, base + 2]
                    });
                }
                input_batch.clear();
            }
        }

        if !input_batch.is_empty() {
            return Err(PicaDrawExecError::GeometryInputBatchIncomplete {
                expected: geometry_input_count,
                actual: input_batch.len(),
            });
        }

        Ok(PicaShadedDraw {
            vertices,
            triangles,
            executed_instructions,
        })
    }
    /// Consumes count-marker/index groups and buffers them into GSH c0-c95.
    ///
    /// The first index in each group is not a vertex: it announces how many
    /// subsequent indices belong to that variable primitive. The GS receives
    /// the count in c0, full VSH outputs for the configured leading vertices
    /// in c1+, and only the first output attribute for the remaining vertices.
    fn shade_variable_geometry_draw(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        vertex_program: &PicaVertexShaderProgram,
        geometry_program: &PicaGeometryShaderProgram,
        vertex_shader_entry: usize,
        geometry_state: PicaGeometryStageState,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        if request.kind != PicaDrawKind::Elements {
            return Err(PicaDrawExecError::GeometryVariableModeRequiresIndexedDraw);
        }

        let config = geometry_program.config();
        if !config.program_upload_complete {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::GeometryShaderProgramNotReady,
            });
        }
        if !config.is_geometry_shader_mode() {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::GeometryShaderModeNotSelected {
                    mode: config.shader_mode_raw,
                },
            });
        }
        if config.input_to_uniform_raw != 1 {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::UnsupportedGeometryInputMode {
                    input_to_uniform: config.input_to_uniform_raw,
                },
            });
        }

        let vertex_output_count = usize::from(geometry_state.vertex_shader_output_attribute_count);
        let vertex_output_mask = self.register(REG_VSH_OUTMAP_MASK).unwrap_or(0) as u16;
        let vertex_output_registers: Vec<usize> = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| vertex_output_mask & (1 << register) != 0)
            .collect();
        if vertex_output_count == 0 || vertex_output_count != vertex_output_registers.len() {
            return Err(PicaDrawExecError::VertexOutputAttributeCountMismatch {
                declared: vertex_output_count,
                enabled: vertex_output_registers.len(),
            });
        }
        let geometry_output_registers: Vec<usize> = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| config.output_register_mask & (1 << register) != 0)
            .collect();

        let raw_indices = request.index_buffer.read_indices(
            memory,
            resolved_physical_byte_base,
            0,
            request.vertex_count as usize,
        )?;
        if raw_indices.is_empty() {
            return Err(PicaDrawExecError::GeometryVariablePrimitiveCountInvalid { count: 0 });
        }

        let main_vertex_count = geometry_state
            .variable_primitive_main_vertex_count_raw
            .saturating_add(1) as usize;
        let input_layout = self.vertex_shader_input_state()?.layout;
        let mut cached_outputs: HashMap<u32, [[f32; 4]; SHADER_OUTPUT_REGISTERS]> = HashMap::new();
        let mut vertices = Vec::new();
        let mut triangles = Vec::new();
        let mut executed_instructions = 0u64;
        let mut index_cursor = 0usize;

        while index_cursor < raw_indices.len() {
            // The first index is a primitive count marker, not a source vertex.
            let primitive_vertex_count_raw = raw_indices[index_cursor];
            index_cursor += 1;
            if primitive_vertex_count_raw == 0 {
                return Err(PicaDrawExecError::GeometryVariablePrimitiveCountInvalid {
                    count: primitive_vertex_count_raw,
                });
            }
            let primitive_vertex_count = primitive_vertex_count_raw as usize;
            let remaining_indices = raw_indices.len() - index_cursor;
            if primitive_vertex_count > remaining_indices {
                return Err(PicaDrawExecError::GeometryVariableBatchIncomplete {
                    expected_vertices: primitive_vertex_count,
                    actual_vertices: remaining_indices,
                });
            }

            let leading_vertex_count = main_vertex_count.min(primitive_vertex_count);
            let leading_attributes = leading_vertex_count
                .checked_mul(vertex_output_count)
                .ok_or(PicaDrawExecError::GeometryVariableUniformRangeOutOfBounds {
                    required: usize::MAX,
                    available: GSH_FLOAT_UNIFORM_COUNT - 1,
                })?;
            let trailing_attributes = primitive_vertex_count - leading_vertex_count;
            let required_attributes = leading_attributes.checked_add(trailing_attributes).ok_or(
                PicaDrawExecError::GeometryVariableUniformRangeOutOfBounds {
                    required: usize::MAX,
                    available: GSH_FLOAT_UNIFORM_COUNT - 1,
                },
            )?;
            let available_attributes = GSH_FLOAT_UNIFORM_COUNT - 1;
            if required_attributes > available_attributes {
                return Err(PicaDrawExecError::GeometryVariableUniformRangeOutOfBounds {
                    required: required_attributes,
                    available: available_attributes,
                });
            }

            let mut buffered_attributes = Vec::with_capacity(required_attributes);
            let mut batch_source_index = 0u32;
            for vertex_in_batch in 0..primitive_vertex_count {
                let source_index = raw_indices[index_cursor + vertex_in_batch];
                if vertex_in_batch == 0 {
                    batch_source_index = source_index;
                }

                let outputs = if let Some(outputs) = cached_outputs.get(&source_index) {
                    *outputs
                } else {
                    // Indexed draws use the index values directly; vertex_offset is ignored.
                    let fetched = self.read_numeric_vertex_at_physical_base(
                        memory,
                        resolved_physical_byte_base,
                        source_index,
                    )?;
                    let bindings = input_layout.bind_vertex(&fetched);
                    if bindings.unresolved_fixed_attribute_mask != 0 {
                        return Err(PicaDrawExecError::UnresolvedFixedAttributes {
                            mask: bindings.unresolved_fixed_attribute_mask,
                        });
                    }

                    let mut inputs = [[0.0f32; 4]; SHADER_INPUT_REGISTERS];
                    let mut bound = [false; SHADER_INPUT_REGISTERS];
                    for binding in &bindings.attributes {
                        let register = usize::from(binding.shader_register);
                        if register >= SHADER_INPUT_REGISTERS {
                            return Err(PicaDrawExecError::ShaderRegisterOutOfRange {
                                register: binding.shader_register,
                            });
                        }
                        if bound[register] {
                            return Err(PicaDrawExecError::DuplicateShaderRegister {
                                register: binding.shader_register,
                            });
                        }
                        bound[register] = true;
                        inputs[register] = shader_input_vector(&binding.value);
                    }

                    let output =
                        vertex_program
                            .run(vertex_shader_entry, &inputs)
                            .map_err(|error| PicaDrawExecError::Shader {
                                source_index,
                                error,
                            })?;
                    account_draw_shader_instructions(
                        &mut executed_instructions,
                        output.executed_instructions,
                    )?;
                    cached_outputs.insert(source_index, output.outputs);
                    output.outputs
                };

                if vertex_in_batch < leading_vertex_count {
                    buffered_attributes.extend(
                        vertex_output_registers
                            .iter()
                            .map(|register| outputs[*register]),
                    );
                } else {
                    // The variable buffer stores only the position (first VSH output)
                    // for vertices after the leading/main-vertex prefix.
                    buffered_attributes.push(outputs[vertex_output_registers[0]]);
                }
            }
            index_cursor += primitive_vertex_count;

            let mut uniforms: [[f32; 4]; GSH_FLOAT_UNIFORM_COUNT] = std::array::from_fn(|index| {
                self.geometry_shader_uniform(index).unwrap_or([0.0; 4])
            });
            let count_value = primitive_vertex_count_raw as f32;
            uniforms[0] = [count_value; 4];
            uniforms[1..1 + buffered_attributes.len()].copy_from_slice(&buffered_attributes);

            let geometry_output =
                geometry_program
                    .run_with_uniforms(&uniforms)
                    .map_err(|error| PicaDrawExecError::Shader {
                        source_index: batch_source_index,
                        error,
                    })?;
            account_draw_shader_instructions(
                &mut executed_instructions,
                geometry_output.executed_instructions,
            )?;

            for primitive in geometry_output.emitted_primitives {
                if triangles.len() >= MAX_GEOMETRY_DRAW_PRIMITIVES {
                    return Err(PicaDrawExecError::GeometryDrawPrimitiveBudgetExceeded {
                        budget: MAX_GEOMETRY_DRAW_PRIMITIVES,
                    });
                }
                let base = vertices.len();
                for attributes in primitive.vertices {
                    if attributes.len() != geometry_output_registers.len() {
                        return Err(PicaDrawExecError::GeometryOutputAttributeCountMismatch {
                            expected: geometry_output_registers.len(),
                            actual: attributes.len(),
                        });
                    }
                    let mut outputs = [[0.0; 4]; SHADER_OUTPUT_REGISTERS];
                    for (attribute, register) in
                        attributes.into_iter().zip(&geometry_output_registers)
                    {
                        outputs[*register] = attribute;
                    }
                    vertices.push(PicaShadedVertex {
                        source_index: batch_source_index,
                        outputs,
                    });
                }
                triangles.push(if primitive.winding_reversed {
                    [base, base + 2, base + 1]
                } else {
                    [base, base + 1, base + 2]
                });
            }
        }

        Ok(PicaShadedDraw {
            vertices,
            triangles,
            executed_instructions,
        })
    }

    /// Buffers complete fixed GS primitives into the guest-selected c-register range.
    fn shade_fixed_geometry_draw(
        &self,
        request: &PicaDrawRequest,
        memory: &GpuPhysicalMemory,
        resolved_physical_byte_base: u32,
        vertex_program: &PicaVertexShaderProgram,
        geometry_program: &PicaGeometryShaderProgram,
        vertex_shader_entry: usize,
        geometry_state: super::pica200::PicaGeometryStageState,
    ) -> Result<PicaShadedDraw, PicaDrawExecError> {
        let config = geometry_program.config();
        if !config.program_upload_complete {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::GeometryShaderProgramNotReady,
            });
        }
        if !config.is_geometry_shader_mode() {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::GeometryShaderModeNotSelected {
                    mode: config.shader_mode_raw,
                },
            });
        }
        if config.input_to_uniform_raw != 1 {
            return Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::UnsupportedGeometryInputMode {
                    input_to_uniform: config.input_to_uniform_raw,
                },
            });
        }

        let vertex_output_count = usize::from(geometry_state.vertex_shader_output_attribute_count);
        let vertex_output_mask = self.register(REG_VSH_OUTMAP_MASK).unwrap_or(0) as u16;
        let vertex_output_registers: Vec<usize> = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| vertex_output_mask & (1 << register) != 0)
            .collect();
        if vertex_output_count != vertex_output_registers.len() {
            return Err(PicaDrawExecError::VertexOutputAttributeCountMismatch {
                declared: vertex_output_count,
                enabled: vertex_output_registers.len(),
            });
        }
        if vertex_output_count == 0 {
            return Err(PicaDrawExecError::GeometryInputCountNotDivisible {
                input_attributes: 0,
                attributes_per_vertex: 0,
            });
        }

        let configured_stride = usize::from(geometry_state.variable_primitive_stride);
        if configured_stride != vertex_output_count {
            return Err(PicaDrawExecError::GeometryFixedPrimitiveStrideMismatch {
                vertex_output_count,
                configured_stride,
            });
        }

        let fixed_vertex_count = usize::from(geometry_state.fixed_primitive_vertex_count);
        let attributes_per_primitive = fixed_vertex_count.checked_mul(vertex_output_count).ok_or(
            PicaDrawExecError::GeometryFixedUniformRangeOutOfBounds {
                start: usize::from(geometry_state.variable_primitive_start_index),
                count: usize::MAX,
                available: GSH_FLOAT_UNIFORM_COUNT,
            },
        )?;
        let uniform_start = usize::from(geometry_state.variable_primitive_start_index);
        let uniform_end = uniform_start.saturating_add(attributes_per_primitive);
        if uniform_end > GSH_FLOAT_UNIFORM_COUNT {
            return Err(PicaDrawExecError::GeometryFixedUniformRangeOutOfBounds {
                start: uniform_start,
                count: attributes_per_primitive,
                available: GSH_FLOAT_UNIFORM_COUNT,
            });
        }

        let offset = request.raw_vertex_offset as i32;
        let raw_indices: Vec<u32> = match request.kind {
            PicaDrawKind::Arrays => (0..request.vertex_count).collect(),
            PicaDrawKind::Elements => request.index_buffer.read_indices(
                memory,
                resolved_physical_byte_base,
                0,
                request.vertex_count as usize,
            )?,
        };
        let shaded_indices = raw_indices
            .iter()
            .map(|&index| {
                u32::try_from(i64::from(index) + i64::from(offset))
                    .map_err(|_| PicaDrawExecError::VertexIndexOutOfRange { index, offset })
            })
            .collect::<Result<Vec<u32>, _>>()?;
        let input_layout = self.vertex_shader_input_state()?.layout;
        let geometry_output_registers: Vec<usize> = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| config.output_register_mask & (1 << register) != 0)
            .collect();

        let mut cached_outputs: HashMap<u32, [[f32; 4]; SHADER_OUTPUT_REGISTERS]> = HashMap::new();
        let mut vertices = Vec::new();
        let mut triangles = Vec::new();
        let mut executed_instructions = 0u64;
        let mut input_batch = Vec::with_capacity(attributes_per_primitive);
        let mut input_batch_source = 0u32;

        for source_index in shaded_indices {
            let outputs = if let Some(outputs) = cached_outputs.get(&source_index) {
                *outputs
            } else {
                let fetched = self.read_numeric_vertex_at_physical_base(
                    memory,
                    resolved_physical_byte_base,
                    source_index,
                )?;
                let bindings = input_layout.bind_vertex(&fetched);
                if bindings.unresolved_fixed_attribute_mask != 0 {
                    return Err(PicaDrawExecError::UnresolvedFixedAttributes {
                        mask: bindings.unresolved_fixed_attribute_mask,
                    });
                }

                let mut inputs = [[0.0f32; 4]; SHADER_INPUT_REGISTERS];
                let mut bound = [false; SHADER_INPUT_REGISTERS];
                for binding in &bindings.attributes {
                    let register = usize::from(binding.shader_register);
                    if register >= SHADER_INPUT_REGISTERS {
                        return Err(PicaDrawExecError::ShaderRegisterOutOfRange {
                            register: binding.shader_register,
                        });
                    }
                    if bound[register] {
                        return Err(PicaDrawExecError::DuplicateShaderRegister {
                            register: binding.shader_register,
                        });
                    }
                    bound[register] = true;
                    inputs[register] = shader_input_vector(&binding.value);
                }

                let output = vertex_program
                    .run(vertex_shader_entry, &inputs)
                    .map_err(|error| PicaDrawExecError::Shader {
                        source_index,
                        error,
                    })?;
                account_draw_shader_instructions(
                    &mut executed_instructions,
                    output.executed_instructions,
                )?;
                cached_outputs.insert(source_index, output.outputs);
                output.outputs
            };

            if input_batch.is_empty() {
                input_batch_source = source_index;
            }
            input_batch.extend(
                vertex_output_registers
                    .iter()
                    .map(|register| outputs[*register]),
            );

            if input_batch.len() == attributes_per_primitive {
                let mut uniforms: [[f32; 4]; GSH_FLOAT_UNIFORM_COUNT] =
                    std::array::from_fn(|index| {
                        self.geometry_shader_uniform(index).unwrap_or([0.0; 4])
                    });
                uniforms[uniform_start..uniform_end].copy_from_slice(&input_batch);

                let geometry_output =
                    geometry_program
                        .run_with_uniforms(&uniforms)
                        .map_err(|error| PicaDrawExecError::Shader {
                            source_index: input_batch_source,
                            error,
                        })?;
                account_draw_shader_instructions(
                    &mut executed_instructions,
                    geometry_output.executed_instructions,
                )?;

                for primitive in geometry_output.emitted_primitives {
                    if triangles.len() >= MAX_GEOMETRY_DRAW_PRIMITIVES {
                        return Err(PicaDrawExecError::GeometryDrawPrimitiveBudgetExceeded {
                            budget: MAX_GEOMETRY_DRAW_PRIMITIVES,
                        });
                    }
                    let base = vertices.len();
                    for attributes in primitive.vertices {
                        if attributes.len() != geometry_output_registers.len() {
                            return Err(PicaDrawExecError::GeometryOutputAttributeCountMismatch {
                                expected: geometry_output_registers.len(),
                                actual: attributes.len(),
                            });
                        }
                        let mut outputs = [[0.0; 4]; SHADER_OUTPUT_REGISTERS];
                        for (attribute, register) in
                            attributes.into_iter().zip(&geometry_output_registers)
                        {
                            outputs[*register] = attribute;
                        }
                        vertices.push(PicaShadedVertex {
                            source_index: input_batch_source,
                            outputs,
                        });
                    }
                    triangles.push(if primitive.winding_reversed {
                        [base, base + 2, base + 1]
                    } else {
                        [base, base + 1, base + 2]
                    });
                }
                input_batch.clear();
            }
        }

        if !input_batch.is_empty() {
            return Err(PicaDrawExecError::GeometryInputBatchIncomplete {
                expected: attributes_per_primitive,
                actual: input_batch.len(),
            });
        }

        Ok(PicaShadedDraw {
            vertices,
            triangles,
            executed_instructions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{
        FCRAM_BASE, IMMEDIATE_ATTRIBUTE_INDEX, REG_ATTRIBBUFFER0_OFFSET,
        REG_ATTRIBBUFFERS_FORMAT_HIGH, REG_ATTRIBBUFFERS_FORMAT_LOW, REG_ATTRIBBUFFERS_LOC,
        REG_DRAWARRAYS, REG_DRAWELEMENTS, REG_FIXEDATTRIB_DATA0, REG_FIXEDATTRIB_INDEX,
        REG_INDEXBUFFER_CONFIG, REG_MAX_INPUT_ATTRIB_INDEX, REG_NUMVERTICES, REG_PRIMITIVE_CONFIG,
        REG_VERTEX_OFFSET, REG_VSH_ATTRIBUTES_PERMUTATION_HIGH, REG_VSH_ATTRIBUTES_PERMUTATION_LOW,
        REG_VSH_CODETRANSFER_DATA0, REG_VSH_CODETRANSFER_INDEX, REG_VSH_INPUTBUFFER_CONFIG,
        REG_VSH_OPDESCS_DATA0, REG_VSH_OPDESCS_INDEX,
    };

    const BASE: u32 = FCRAM_BASE + 0x1000;
    /// MOV o0, v0 (destination 0 and source 0 contribute no bits).
    const MOV_O0_V0: u32 = 0x13 << 26;
    const END: u32 = 0x22 << 26;
    /// Full write mask with an identity swizzle on all three sources.
    const FULL_IDENTITY_DESCRIPTOR: u32 = 0b1111 | (0x1B << 5) | (0x1B << 14) | (0x1B << 23);

    /// GPU with one unsigned-byte attribute in v0 and `MOV o0, v0; END` uploaded.
    fn gpu_with_byte_vertices() -> Pica200 {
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
        gpu
    }

    fn memory_with(vertices: &[u8], indices: Option<(u32, &[u8])>) -> GpuPhysicalMemory {
        let mut memory = GpuPhysicalMemory::new();
        memory.write(BASE, vertices).unwrap();
        if let Some((offset, bytes)) = indices {
            memory.write(BASE + offset, bytes).unwrap();
        }
        memory
    }

    fn draw_arrays(gpu: &mut Pica200, count: u32) -> PicaDrawRequest {
        gpu.write_register(REG_NUMVERTICES, count).unwrap();
        gpu.write_register(REG_DRAWARRAYS, 1).unwrap();
        gpu.take_draw_requests()[0]
    }

    fn draw_elements(gpu: &mut Pica200, count: u32, index_config: u32) -> PicaDrawRequest {
        gpu.write_register(REG_INDEXBUFFER_CONFIG, index_config)
            .unwrap();
        gpu.write_register(REG_NUMVERTICES, count).unwrap();
        gpu.write_register(REG_DRAWELEMENTS, 1).unwrap();
        gpu.take_draw_requests()[0]
    }

    fn o0_x(draw: &PicaShadedDraw) -> Vec<f32> {
        draw.vertices
            .iter()
            .map(|vertex| vertex.outputs[0][0])
            .collect()
    }

    #[test]
    fn aggregate_draw_shader_budget_accepts_limit_and_rejects_excess_without_wrapping() {
        let mut total = MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS - 3;
        account_draw_shader_instructions(&mut total, 3).unwrap();
        assert_eq!(total, MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS);

        let previous_total = total;
        assert_eq!(
            account_draw_shader_instructions(&mut total, 1),
            Err(PicaDrawExecError::DrawShaderInstructionBudgetExceeded {
                budget: MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS,
            })
        );
        assert_eq!(
            total, previous_total,
            "a rejected invocation must not alter the accumulated count"
        );

        let mut overflow = u64::MAX;
        assert_eq!(
            account_draw_shader_instructions(&mut overflow, 1),
            Err(PicaDrawExecError::DrawShaderInstructionBudgetExceeded {
                budget: MAX_DRAW_SHADER_EXECUTION_INSTRUCTIONS,
            })
        );
        assert_eq!(overflow, u64::MAX);
    }

    #[test]
    fn array_draw_shades_each_vertex_once_and_pads_missing_components() {
        let mut gpu = gpu_with_byte_vertices();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();

        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(o0_x(&draw), vec![10.0, 20.0, 30.0]);
        // The format supplies only x; y, z, w default to (0, 0, 1).
        assert_eq!(draw.vertices[1].outputs[0], [20.0, 0.0, 0.0, 1.0]);
        assert_eq!(draw.vertices[2].source_index, 2);
        // MOV + END for each of the three vertices.
        assert_eq!(draw.executed_instructions, 6);
    }

    #[test]
    fn captured_vertex_inputs_can_be_shaded_without_rereading_guest_memory() {
        let mut gpu = gpu_with_byte_vertices();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let program = gpu.vertex_shader_program();
        let batch = gpu
            .fetch_draw_vertex_shader_inputs(&request, &memory, BASE)
            .unwrap();
        let expected = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();

        // The batch is self-contained; the CPU reference executor does not
        // need the original request, physical memory, or live PICA registers.
        let shaded = batch.shade_reference(&program, 0).unwrap();
        assert_eq!(shaded, expected);
    }

    #[test]
    fn indexed_vertex_input_batch_is_sparse_deduplicated_and_topology_preserving() {
        let mut gpu = gpu_with_byte_vertices();
        let indices = [0u8, 0, 1, 0, 2, 0, 2, 0, 1, 0, 0, 0];
        let request = draw_elements(&mut gpu, 6, 0x8000_0010);
        let memory = memory_with(&[10, 20, 30], Some((0x10, &indices)));

        let batch = gpu
            .fetch_draw_vertex_shader_inputs(&request, &memory, BASE)
            .unwrap();

        assert_eq!(batch.vertices().len(), 3);
        assert_eq!(batch.triangles(), &[[0, 1, 2], [2, 1, 0]]);
        assert_eq!(batch.vertices()[1].source_index(), 1);
        assert_eq!(
            batch.input_registers(1).unwrap(),
            &[PicaDrawVertexInputRegister {
                shader_register: 0,
                value: [20.0, 0.0, 0.0, 1.0],
            }]
        );
        assert!(batch.input_registers(3).is_none());
    }

    #[test]
    fn generic_vertex_input_batch_rejects_geometry_protocols_explicitly() {
        let mut gpu = gpu_with_byte_vertices();
        gpu.write_register(REG_PRIMITIVE_CONFIG, 3 << 8).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);

        assert_eq!(
            gpu.fetch_draw_vertex_shader_inputs(&request, &memory, BASE),
            Err(PicaDrawExecError::GeometryShaderInputBatchUnsupported)
        );
    }

    #[test]
    fn vertex_offset_shifts_array_draws() {
        let mut gpu = gpu_with_byte_vertices();
        gpu.write_register(REG_VERTEX_OFFSET, 1).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[5, 10, 20, 30], None);
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();
        assert_eq!(o0_x(&draw), vec![10.0, 20.0, 30.0]);
        assert_eq!(draw.vertices[0].source_index, 1);
    }

    #[test]
    fn indexed_draw_reuses_shaded_vertices_and_keeps_winding() {
        let mut gpu = gpu_with_byte_vertices();
        // u16 indices at +0x10: 0,1,2 then 2,1,0.
        let indices = [0u8, 0, 1, 0, 2, 0, 2, 0, 1, 0, 0, 0];
        let request = draw_elements(&mut gpu, 6, 0x8000_0010);
        let memory = memory_with(&[10, 20, 30], Some((0x10, &indices)));
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();
        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.triangles, vec![[0, 1, 2], [2, 1, 0]]);
        assert_eq!(draw.executed_instructions, 6);
    }

    #[test]
    fn indexed_draw_applies_a_negative_vertex_offset() {
        let mut gpu = gpu_with_byte_vertices();
        gpu.write_register(REG_VERTEX_OFFSET, 0xFFFF_FFFF).unwrap();
        let indices = [1u8, 0, 2, 0, 3, 0];
        let request = draw_elements(&mut gpu, 3, 0x8000_0010);
        let memory = memory_with(&[10, 20, 30, 40], Some((0x10, &indices)));
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();
        assert_eq!(o0_x(&draw), vec![10.0, 20.0, 30.0]);
    }

    #[test]
    fn vertex_index_below_zero_after_offset_is_rejected() {
        let mut gpu = gpu_with_byte_vertices();
        gpu.write_register(REG_VERTEX_OFFSET, 0xFFFF_FFFF).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let program = gpu.vertex_shader_program();

        assert_eq!(
            gpu.shade_draw(&request, &memory, BASE, &program, 0),
            Err(PicaDrawExecError::VertexIndexOutOfRange {
                index: 0,
                offset: -1
            })
        );
    }

    #[test]
    fn strip_draw_shares_vertices_between_triangles() {
        let mut gpu = gpu_with_byte_vertices();
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x100).unwrap();
        let request = draw_arrays(&mut gpu, 4);
        let memory = memory_with(&[10, 20, 30, 40], None);
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();
        assert_eq!(draw.vertices.len(), 4);
        assert_eq!(draw.triangles, vec![[0, 1, 2], [2, 1, 3]]);
    }

    #[test]
    fn draw_uses_the_state_captured_at_the_trigger() {
        let mut gpu = gpu_with_byte_vertices();
        let request = draw_arrays(&mut gpu, 3);
        // Changing the registers after the trigger must not change the draw.
        gpu.write_register(REG_NUMVERTICES, 99).unwrap();
        gpu.write_register(REG_VERTEX_OFFSET, 7).unwrap();
        let memory = memory_with(&[10, 20, 30], None);
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();
        assert_eq!(o0_x(&draw), vec![10.0, 20.0, 30.0]);
    }

    #[test]
    fn incomplete_trailing_triangle_shades_nothing_extra() {
        let mut gpu = gpu_with_byte_vertices();
        let request = draw_arrays(&mut gpu, 4);
        let memory = memory_with(&[10, 20, 30, 40], None);
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_draw(&request, &memory, BASE, &program, 0)
            .unwrap();
        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.triangles.len(), 1);
    }

    #[test]
    fn shader_errors_report_the_failing_vertex() {
        let mut gpu = gpu_with_byte_vertices();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        // Entry 5 was never uploaded.
        let program = gpu.vertex_shader_program();

        assert_eq!(
            gpu.shade_draw(&request, &memory, BASE, &program, 5),
            Err(PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::InstructionNotUploaded { index: 5 },
            })
        );
    }

    #[test]
    fn registered_draw_entrypoint_routes_geometry_primitives_through_the_gsh() {
        let mut gpu = gpu_with_byte_vertices();
        gpu.write_register(crate::gpu::REG_USE_GEOMETRY_SHADER, 2)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GS_UNIT_EXCLUSIVE_CONFIGURATION, 1)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GS_CONFIG, 0).unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_TOTAL1, 0)
            .unwrap();
        gpu.write_register(REG_VSH_OUTMAP_MASK, 1).unwrap();

        // The point-mode GSH receives three attributes and routes them to v0-v2.
        gpu.write_register(crate::gpu::REG_GSH_INPUTBUFFER_CONFIG, 2 | (0x08 << 24))
            .unwrap();
        gpu.write_register(crate::gpu::REG_GSH_ENTRYPOINT, 0)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GSH_ATTRIBUTES_PERMUTATION_LOW, 0x210)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GSH_OUTMAP_MASK, 1)
            .unwrap();

        let set_emit = |vertex_id: u32, primitive_emit: bool| {
            (0x2B << 26) | (u32::from(primitive_emit) << 23) | (vertex_id << 24)
        };
        let geometry_code = [
            0x13 << 26,
            set_emit(0, false),
            0x2A << 26,
            (0x13 << 26) | (1 << 12),
            set_emit(1, false),
            0x2A << 26,
            (0x13 << 26) | (2 << 12),
            set_emit(2, true),
            0x2A << 26,
            END,
        ];
        gpu.write_register(crate::gpu::REG_GSH_CODETRANSFER_INDEX, 0)
            .unwrap();
        for word in geometry_code {
            gpu.write_register(crate::gpu::REG_GSH_CODETRANSFER_DATA0, word)
                .unwrap();
        }
        gpu.write_register(crate::gpu::REG_GSH_OPDESCS_INDEX, 0)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GSH_OPDESCS_DATA0, FULL_IDENTITY_DESCRIPTOR)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GSH_CODETRANSFER_END, 1)
            .unwrap();

        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let vertex_program = gpu.vertex_shader_program();

        // This is the same public entrypoint used by PicaFragmentRenderSession.
        let draw = gpu
            .shade_draw_at_registered_entrypoint(&request, &memory, BASE, &vertex_program)
            .unwrap();

        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(o0_x(&draw), vec![10.0, 20.0, 30.0]);
        assert!(draw.executed_instructions > 6);
    }

    fn geometry_program_for_three_points() -> PicaGeometryShaderProgram {
        let set_emit = |vertex_id: u32, primitive_emit: bool, winding: bool| {
            (0x2B << 26)
                | (u32::from(winding) << 22)
                | (u32::from(primitive_emit) << 23)
                | (vertex_id << 24)
        };
        let code = [
            0x13 << 26,
            set_emit(0, false, false),
            0x2A << 26,
            (0x13 << 26) | (1 << 12),
            set_emit(1, false, false),
            0x2A << 26,
            (0x13 << 26) | (2 << 12),
            set_emit(2, true, false),
            0x2A << 26,
            0x22 << 26,
        ];
        PicaGeometryShaderProgram::from_words(
            &code,
            &[FULL_IDENTITY_DESCRIPTOR],
            &[],
            crate::gpu::PicaGeometryShaderConfig {
                input_attribute_count: 3,
                input_to_uniform_raw: 0,
                shader_mode_raw: 0x08,
                entry_point: 0,
                input_attribute_register_map_low: 0x210,
                input_attribute_register_map_high: 0,
                output_register_mask: 1,
                program_upload_complete: true,
            },
        )
    }

    fn geometry_program_for_fixed_primitive() -> PicaGeometryShaderProgram {
        let set_emit = |vertex_id: u32, primitive_emit: bool| {
            (0x2B << 26) | (u32::from(primitive_emit) << 23) | (vertex_id << 24)
        };
        let code = [
            (0x13 << 26) | (0x24 << 12),
            set_emit(0, false),
            0x2A << 26,
            (0x13 << 26) | (0x25 << 12),
            set_emit(1, false),
            0x2A << 26,
            (0x13 << 26) | (0x26 << 12),
            set_emit(2, true),
            0x2A << 26,
            0x22 << 26,
        ];
        PicaGeometryShaderProgram::from_words(
            &code,
            &[FULL_IDENTITY_DESCRIPTOR],
            &[[0.0; 4]; GSH_FLOAT_UNIFORM_COUNT],
            crate::gpu::PicaGeometryShaderConfig {
                input_attribute_count: 1,
                input_to_uniform_raw: 1,
                shader_mode_raw: 0x08,
                entry_point: 0,
                input_attribute_register_map_low: 0,
                input_attribute_register_map_high: 0,
                output_register_mask: 1,
                program_upload_complete: true,
            },
        )
    }

    fn enable_fixed_geometry_stage(gpu: &mut Pica200, start_index: u8) {
        gpu.write_register(crate::gpu::REG_USE_GEOMETRY_SHADER, 2)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GS_UNIT_EXCLUSIVE_CONFIGURATION, 1)
            .unwrap();
        gpu.write_register(
            crate::gpu::REG_GS_CONFIG,
            2 | (2 << 8) | (u32::from(start_index) << 16),
        )
        .unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_TOTAL1, 0)
            .unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_MASK, 1)
            .unwrap();
    }

    fn geometry_program_for_variable_primitive() -> PicaGeometryShaderProgram {
        let mov_constant =
            |destination: u32, constant: u32| (0x13 << 26) | (destination << 21) | (constant << 12);
        let set_emit = |vertex_id: u32, primitive_emit: bool| {
            (0x2B << 26) | (u32::from(primitive_emit) << 23) | (vertex_id << 24)
        };
        let code = [
            mov_constant(0, 0x21),
            mov_constant(1, 0x22),
            set_emit(0, false),
            0x2A << 26,
            mov_constant(0, 0x23),
            mov_constant(1, 0x24),
            set_emit(1, false),
            0x2A << 26,
            mov_constant(0, 0x25),
            mov_constant(1, 0x26),
            set_emit(2, true),
            0x2A << 26,
            0x22 << 26,
        ];
        PicaGeometryShaderProgram::from_words(
            &code,
            &[FULL_IDENTITY_DESCRIPTOR],
            &[[0.0; 4]; GSH_FLOAT_UNIFORM_COUNT],
            crate::gpu::PicaGeometryShaderConfig {
                input_attribute_count: 1,
                input_to_uniform_raw: 1,
                shader_mode_raw: 0x08,
                entry_point: 0,
                input_attribute_register_map_low: 0,
                input_attribute_register_map_high: 0,
                output_register_mask: 3,
                program_upload_complete: true,
            },
        )
    }

    fn enable_variable_geometry_stage(gpu: &mut Pica200) {
        gpu.write_register(crate::gpu::REG_USE_GEOMETRY_SHADER, 2 | (1 << 31))
            .unwrap();
        gpu.write_register(crate::gpu::REG_GS_UNIT_EXCLUSIVE_CONFIGURATION, 1)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GS_CONFIG, 1).unwrap();
        gpu.write_register(crate::gpu::REG_GS_VARIABLE_PRIMITIVE_MAIN_COUNT, 1)
            .unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_TOTAL1, 1)
            .unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_MASK, 3)
            .unwrap();

        // o0 = v0, o1 = v0 + v0; the latter makes main-vertex packing observable.
        gpu.write_register(crate::gpu::REG_VSH_CODETRANSFER_INDEX, 0)
            .unwrap();
        for word in [0x13 << 26, 1 << 21, 0x22 << 26] {
            gpu.write_register(crate::gpu::REG_VSH_CODETRANSFER_DATA0, word)
                .unwrap();
        }
    }

    fn enable_point_geometry_stage(gpu: &mut Pica200) {
        gpu.write_register(crate::gpu::REG_USE_GEOMETRY_SHADER, 2)
            .unwrap();
        gpu.write_register(crate::gpu::REG_GS_CONFIG, 0).unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_TOTAL1, 0)
            .unwrap();
        gpu.write_register(crate::gpu::REG_VSH_OUTMAP_MASK, 1)
            .unwrap();
    }

    #[test]
    fn point_geometry_draw_runs_vsh_groups_inputs_and_emits_a_triangle() {
        let mut gpu = gpu_with_byte_vertices();
        enable_point_geometry_stage(&mut gpu);
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_three_points();

        let draw = gpu
            .shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            )
            .unwrap();

        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(
            draw.vertices
                .iter()
                .map(|vertex| vertex.outputs[0][0])
                .collect::<Vec<_>>(),
            vec![10.0, 20.0, 30.0]
        );
        assert!(draw.executed_instructions > 3);
    }

    #[test]
    fn fixed_primitive_geometry_draw_buffers_vsh_outputs_into_gsh_uniforms() {
        let mut gpu = gpu_with_byte_vertices();
        enable_fixed_geometry_stage(&mut gpu, 4);
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_fixed_primitive();

        let draw = gpu
            .shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            )
            .unwrap();

        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(
            draw.vertices
                .iter()
                .map(|vertex| vertex.outputs[0][0])
                .collect::<Vec<_>>(),
            vec![10.0, 20.0, 30.0]
        );
    }

    #[test]
    fn fixed_primitive_geometry_draw_rejects_uniform_ranges_past_c95() {
        let mut gpu = gpu_with_byte_vertices();
        enable_fixed_geometry_stage(&mut gpu, 95);
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_fixed_primitive();

        assert_eq!(
            gpu.shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            ),
            Err(PicaDrawExecError::GeometryFixedUniformRangeOutOfBounds {
                start: 95,
                count: 3,
                available: GSH_FLOAT_UNIFORM_COUNT,
            })
        );
    }

    #[test]
    fn variable_primitive_uses_first_index_as_count_and_buffers_main_attributes() {
        use crate::gpu::REG_PRIMITIVE_CONFIG;

        let mut gpu = gpu_with_byte_vertices();
        enable_variable_geometry_stage(&mut gpu);
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();

        // u16 index stream: count marker 3, then three actual vertex indices.
        let index_bytes = [3u8, 0, 0, 0, 1, 0, 2, 0];
        let request = draw_elements(&mut gpu, 4, 0x8000_0010);
        let memory = memory_with(&[10, 20, 30], Some((0x10, &index_bytes)));
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_variable_primitive();

        let draw = gpu
            .shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            )
            .unwrap();

        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(
            draw.vertices
                .iter()
                .map(|vertex| vertex.outputs[0][0])
                .collect::<Vec<_>>(),
            vec![10.0, 20.0, 30.0]
        );
        // The first two vertices are "main" vertices and keep both VSH outputs.
        // The last vertex contributes only o0, so c6 remains the zero base uniform.
        assert_eq!(
            draw.vertices
                .iter()
                .map(|vertex| vertex.outputs[1][0])
                .collect::<Vec<_>>(),
            vec![20.0, 40.0, 0.0]
        );
    }

    #[test]
    fn variable_primitive_reports_incomplete_index_batches() {
        let mut gpu = gpu_with_byte_vertices();
        enable_variable_geometry_stage(&mut gpu);
        gpu.write_register(crate::gpu::REG_PRIMITIVE_CONFIG, 0x300)
            .unwrap();
        let index_bytes = [3u8, 0, 0, 0, 1, 0];
        let request = draw_elements(&mut gpu, 3, 0x8000_0010);
        let memory = memory_with(&[10, 20], Some((0x10, &index_bytes)));
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_variable_primitive();

        assert_eq!(
            gpu.shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            ),
            Err(PicaDrawExecError::GeometryVariableBatchIncomplete {
                expected_vertices: 3,
                actual_vertices: 2,
            })
        );
    }

    #[test]
    fn variable_primitive_rejects_non_indexed_draws() {
        let mut gpu = gpu_with_byte_vertices();
        enable_variable_geometry_stage(&mut gpu);
        gpu.write_register(crate::gpu::REG_PRIMITIVE_CONFIG, 0x300)
            .unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_variable_primitive();

        assert_eq!(
            gpu.shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            ),
            Err(PicaDrawExecError::GeometryVariableModeRequiresIndexedDraw)
        );
    }

    #[test]
    fn variable_input_mode_requires_the_use_gs_variable_primitive_flag() {
        let mut gpu = gpu_with_byte_vertices();
        enable_point_geometry_stage(&mut gpu);
        gpu.write_register(crate::gpu::REG_GS_CONFIG, 1).unwrap();
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_three_points();

        assert_eq!(
            gpu.shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            ),
            Err(PicaDrawExecError::GeometryVariableFlagMismatch {
                input_mode: 1,
                variable_primitive: false,
            })
        );
    }

    #[test]
    fn point_geometry_draw_rejects_incomplete_input_groups() {
        let mut gpu = gpu_with_byte_vertices();
        enable_point_geometry_stage(&mut gpu);
        gpu.write_register(REG_PRIMITIVE_CONFIG, 0x300).unwrap();
        let request = draw_arrays(&mut gpu, 2);
        let memory = memory_with(&[10, 20], None);
        let vertex_program = gpu.vertex_shader_program();
        let geometry_program = geometry_program_for_three_points();

        assert_eq!(
            gpu.shade_geometry_draw(
                &request,
                &memory,
                BASE,
                &vertex_program,
                &geometry_program,
                0,
            ),
            Err(PicaDrawExecError::GeometryInputBatchIncomplete {
                expected: 3,
                actual: 2,
            })
        );
    }

    #[test]
    fn missing_vertex_memory_reports_a_fetch_error() {
        let mut gpu = gpu_with_byte_vertices();
        let request = draw_arrays(&mut gpu, 3);
        let program = gpu.vertex_shader_program();

        // 0x1000 is not backed by any region.
        assert!(matches!(
            gpu.shade_draw(&request, &GpuPhysicalMemory::new(), 0x1000, &program, 0),
            Err(PicaDrawExecError::Vertex(_))
        ));
    }

    #[test]
    fn two_attributes_targeting_one_register_are_rejected() {
        let mut gpu = gpu_with_byte_vertices();
        // Two u8 attributes in one array, both permuted onto v0.
        gpu.write_register(REG_ATTRIBBUFFERS_FORMAT_LOW, 0x11)
            .unwrap();
        // Two active attributes (bits 28..31 hold the count minus one).
        gpu.write_register(REG_ATTRIBBUFFERS_FORMAT_HIGH, 1 << 28)
            .unwrap();
        // Component 0 belongs to attribute 0, component 1 to attribute 1.
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET + 1, 0x10)
            .unwrap();
        gpu.write_register(REG_ATTRIBBUFFER0_OFFSET + 2, (2 << 16) | (2 << 28))
            .unwrap();
        gpu.write_register(REG_VSH_INPUTBUFFER_CONFIG, 1).unwrap();
        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[1, 2, 3, 4, 5, 6], None);
        let program = gpu.vertex_shader_program();

        assert_eq!(
            gpu.shade_draw(&request, &memory, BASE, &program, 0),
            Err(PicaDrawExecError::DuplicateShaderRegister { register: 0 })
        );
    }

    #[test]
    fn registered_entrypoint_and_output_map_produce_geometry_vertices() {
        use crate::gpu::{
            REG_SH_OUTMAP_O0, REG_SH_OUTMAP_TOTAL, REG_VSH_ENTRYPOINT, REG_VSH_OUTMAP_MASK,
        };

        let mut gpu = gpu_with_byte_vertices();
        // Code layout: [0] = END (skipped), [1] = MOV o0, v0, [2] = END.
        gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
        for word in [END, MOV_O0_V0, END] {
            gpu.write_register(REG_VSH_CODETRANSFER_DATA0, word)
                .unwrap();
        }
        gpu.write_register(REG_VSH_ENTRYPOINT, 1).unwrap();
        // o0 carries the position; every other output register is unused.
        for index in 0..7u16 {
            gpu.write_register(REG_SH_OUTMAP_O0 + index, 0x1F1F_1F1F)
                .unwrap();
        }
        gpu.write_register(REG_SH_OUTMAP_O0, 0x0302_0100).unwrap();
        gpu.write_register(REG_SH_OUTMAP_TOTAL, 1).unwrap();
        gpu.write_register(REG_VSH_OUTMAP_MASK, 1).unwrap();

        let request = draw_arrays(&mut gpu, 3);
        let memory = memory_with(&[10, 20, 30], None);
        let program = gpu.vertex_shader_program();
        let draw = gpu
            .shade_draw_at_registered_entrypoint(&request, &memory, BASE, &program)
            .unwrap();

        let map = gpu.vertex_output_map().unwrap();
        let vertices: Vec<_> = draw
            .vertices
            .iter()
            .map(|vertex| vertex.resolve(&map).unwrap().to_geometry_vertex([255; 4]))
            .collect();
        assert_eq!(vertices[0].position, [10.0, 0.0, 0.0, 1.0]);
        assert_eq!(vertices[2].position, [30.0, 0.0, 0.0, 1.0]);
        assert_eq!(vertices[1].color, [255; 4]);
        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
    }

    #[test]
    fn missing_components_default_helper_keeps_supplied_lanes() {
        use crate::gpu::{AttributeBitWidth, AttributeDataType, VertexAttributeFormat};
        let attribute = NumericVertexAttribute {
            format: VertexAttributeFormat {
                data_type: AttributeDataType::Float,
                bit_width: AttributeBitWidth::Bits32,
            },
            components: [7.0, 8.0, 0.0, 0.0],
            component_count: 2,
        };
        assert_eq!(shader_input_vector(&attribute), [7.0, 8.0, 0.0, 1.0]);
    }

    /// `MOV o0, v1`: source 1 index sits at bits 12-20 of the instruction.
    const MOV_O0_V1: u32 = (0x13 << 26) | (1 << 12);

    // Raw PICA float1.7.16 encodings used by the immediate-mode tests.
    const F24_ZERO: u32 = 0;
    const F24_ONE: u32 = 0x003F_0000;
    const F24_TWO: u32 = 0x0040_0000;
    const F24_FOUR: u32 = 0x0041_0000;
    const F24_EIGHT: u32 = 0x0042_0000;

    /// Selects immediate mode and sets how many attributes make up one vertex.
    fn begin_immediate_mode(gpu: &mut Pica200, attributes_per_vertex: u32) {
        gpu.write_register(REG_MAX_INPUT_ATTRIB_INDEX, attributes_per_vertex - 1)
            .unwrap();
        gpu.write_register(REG_FIXEDATTRIB_INDEX, u32::from(IMMEDIATE_ATTRIBUTE_INDEX))
            .unwrap();
    }

    /// Streams one packed float24 XYZW attribute through the three-word FIFO.
    fn push_immediate_attribute(gpu: &mut Pica200, x: u32, y: u32, z: u32, w: u32) {
        let data2 = x | ((y & 0xFF) << 24);
        let data1 = ((y >> 8) & 0xFFFF) | ((z & 0xFFFF) << 16);
        let data0 = ((z >> 16) & 0xFF) | (w << 8);
        for word in [data0, data1, data2] {
            gpu.write_register(REG_FIXEDATTRIB_DATA0, word).unwrap();
        }
    }

    fn set_primitive_mode(gpu: &mut Pica200, mode: u32) {
        gpu.write_register(REG_PRIMITIVE_CONFIG, mode << 8).unwrap();
    }

    #[test]
    fn immediate_triangle_list_runs_the_vertex_shader_on_every_vertex() {
        let mut gpu = gpu_with_byte_vertices();
        begin_immediate_mode(&mut gpu, 1);
        push_immediate_attribute(&mut gpu, F24_ONE, F24_TWO, F24_FOUR, F24_ONE);
        push_immediate_attribute(&mut gpu, F24_TWO, F24_ZERO, F24_EIGHT, F24_ONE);
        push_immediate_attribute(&mut gpu, F24_FOUR, F24_FOUR, F24_ZERO, F24_TWO);
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();

        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(draw.vertices.len(), 3);
        assert_eq!(draw.vertices[0].outputs[0], [1.0, 2.0, 4.0, 1.0]);
        assert_eq!(draw.vertices[1].outputs[0], [2.0, 0.0, 8.0, 1.0]);
        assert_eq!(draw.vertices[2].outputs[0], [4.0, 4.0, 0.0, 2.0]);
        assert_eq!(
            draw.vertices
                .iter()
                .map(|vertex| vertex.source_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        // MOV + END for each of the three vertices.
        assert_eq!(draw.executed_instructions, 6);
    }

    #[test]
    fn immediate_vertices_follow_the_attribute_permutation() {
        let mut gpu = gpu_with_byte_vertices();
        // Attribute 0 goes to v1 and the program now reads v1.
        gpu.write_register(REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 1)
            .unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, MOV_O0_V1)
            .unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, END).unwrap();
        begin_immediate_mode(&mut gpu, 1);
        for _ in 0..3 {
            push_immediate_attribute(&mut gpu, F24_TWO, F24_ONE, F24_ZERO, F24_FOUR);
        }
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();
        assert_eq!(draw.vertices[0].outputs[0], [2.0, 1.0, 0.0, 4.0]);

        // With the original permutation the program's v1 stays unwritten.
        gpu.write_register(REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 0)
            .unwrap();
        let unrouted = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();
        assert_eq!(unrouted.vertices[0].outputs[0], [0.0; 4]);
    }

    #[test]
    fn immediate_vertices_with_two_attributes_bind_each_one_to_its_register() {
        let mut gpu = gpu_with_byte_vertices();
        // Two inputs: attribute 0 -> v1, attribute 1 -> v0 (permutation nibbles 1, 0).
        gpu.write_register(REG_VSH_INPUTBUFFER_CONFIG, 1).unwrap();
        gpu.write_register(REG_VSH_ATTRIBUTES_PERMUTATION_LOW, 1)
            .unwrap();
        begin_immediate_mode(&mut gpu, 2);
        for _ in 0..3 {
            push_immediate_attribute(&mut gpu, F24_ONE, F24_ONE, F24_ONE, F24_ONE);
            push_immediate_attribute(&mut gpu, F24_EIGHT, F24_ZERO, F24_ZERO, F24_TWO);
        }
        let immediate = gpu.take_immediate_vertices();
        assert_eq!(immediate.len(), 3);
        assert_eq!(immediate[0].attribute_count(), 2);
        let program = gpu.vertex_shader_program();

        // The uploaded program is MOV o0, v0: it observes attribute 1.
        let draw = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();
        assert_eq!(draw.vertices[0].outputs[0], [8.0, 0.0, 0.0, 2.0]);
    }

    #[test]
    fn immediate_strip_and_fan_assemble_with_the_primitive_config_topology() {
        let mut gpu = gpu_with_byte_vertices();
        begin_immediate_mode(&mut gpu, 1);
        for x in [F24_ONE, F24_TWO, F24_FOUR, F24_EIGHT] {
            push_immediate_attribute(&mut gpu, x, F24_ZERO, F24_ZERO, F24_ONE);
        }
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();

        set_primitive_mode(&mut gpu, 1);
        let strip = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();
        // The second strip triangle swaps its first two corners to keep winding.
        assert_eq!(strip.triangles, vec![[0, 1, 2], [2, 1, 3]]);

        set_primitive_mode(&mut gpu, 2);
        let fan = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();
        assert_eq!(fan.triangles, vec![[0, 1, 2], [0, 2, 3]]);
        assert_eq!(fan.vertices.len(), 4);
    }

    #[test]
    fn immediate_list_drops_the_incomplete_trailing_primitive_but_still_shades_it() {
        let mut gpu = gpu_with_byte_vertices();
        begin_immediate_mode(&mut gpu, 1);
        for _ in 0..4 {
            push_immediate_attribute(&mut gpu, F24_ONE, F24_ONE, F24_ONE, F24_ONE);
        }
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();

        let draw = gpu
            .shade_immediate_vertices(&immediate, &program, 0)
            .unwrap();
        assert_eq!(draw.triangles, vec![[0, 1, 2]]);
        assert_eq!(draw.vertices.len(), 4);
    }

    #[test]
    fn empty_immediate_batch_produces_an_empty_draw() {
        let gpu = gpu_with_byte_vertices();
        let program = gpu.vertex_shader_program();

        let draw = gpu.shade_immediate_vertices(&[], &program, 0).unwrap();
        assert!(draw.vertices.is_empty());
        assert!(draw.triangles.is_empty());
        assert_eq!(draw.executed_instructions, 0);
    }

    #[test]
    fn immediate_geometry_topology_is_rejected_explicitly() {
        let mut gpu = gpu_with_byte_vertices();
        begin_immediate_mode(&mut gpu, 1);
        for _ in 0..3 {
            push_immediate_attribute(&mut gpu, F24_ONE, F24_ONE, F24_ONE, F24_ONE);
        }
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();
        set_primitive_mode(&mut gpu, 3);

        assert_eq!(
            gpu.shade_immediate_vertices(&immediate, &program, 0),
            Err(PicaDrawExecError::Draw(
                PicaDrawError::GeometryPrimitiveUnsupported
            ))
        );
    }

    #[test]
    fn immediate_vertices_reject_two_attributes_mapped_to_one_register() {
        let mut gpu = gpu_with_byte_vertices();
        // Both attributes keep the default permutation and land in v0.
        gpu.write_register(REG_VSH_INPUTBUFFER_CONFIG, 1).unwrap();
        begin_immediate_mode(&mut gpu, 2);
        for _ in 0..3 {
            push_immediate_attribute(&mut gpu, F24_ONE, F24_ONE, F24_ONE, F24_ONE);
            push_immediate_attribute(&mut gpu, F24_TWO, F24_TWO, F24_TWO, F24_TWO);
        }
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();

        assert_eq!(
            gpu.shade_immediate_vertices(&immediate, &program, 0),
            Err(PicaDrawExecError::DuplicateShaderRegister { register: 0 })
        );
    }

    #[test]
    fn immediate_shading_reports_the_failing_vertex_position() {
        let mut gpu = gpu_with_byte_vertices();
        begin_immediate_mode(&mut gpu, 1);
        for _ in 0..3 {
            push_immediate_attribute(&mut gpu, F24_ONE, F24_ONE, F24_ONE, F24_ONE);
        }
        let immediate = gpu.take_immediate_vertices();
        let program = gpu.vertex_shader_program();

        // Entry 100 lies in code space but was never uploaded (only words 0-1 were),
        // so the very first vertex must fail.
        let error = gpu
            .shade_immediate_vertices(&immediate, &program, 100)
            .unwrap_err();
        assert!(matches!(
            error,
            PicaDrawExecError::Shader {
                source_index: 0,
                error: PicaShaderExecError::InstructionNotUploaded { index: 100 },
            }
        ));
    }
}
