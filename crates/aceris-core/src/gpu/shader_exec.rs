//! Reference execution of the implemented PICA200 vertex and geometry shader ISA subset.
//!
//! The shared executor covers documented arithmetic and vector operations,
//! MOVA/CMP, relative constant addressing and the PICA200's independent
//! CALL/IF/LOOP stacks. Geometry-shader runs additionally process EMIT/SETEMIT
//! through the geometry primitive emitter.
//!
//! Shader vectors use f32 host values, matching Azahar's current f24 wrapper:
//! packed float24 inputs are decoded at their boundaries, while arithmetic
//! results remain f32 intermediates. Exact hardware timing and the hardware's
//! reciprocal/transcendental approximations are not modeled.

use super::pica200::{
    GSH_CODE_TRANSFER_WORDS, GSH_FLOAT_UNIFORM_COUNT, GSH_OPDESC_TRANSFER_WORDS, Pica200,
    PicaGeometryShaderConfig, REG_GSH_BOOLUNIFORM, REG_GSH_INTUNIFORM_I0, REG_VSH_BOOLUNIFORM,
    REG_VSH_INTUNIFORM_I0, VSH_CODE_TRANSFER_WORDS, VSH_FLOAT_UNIFORM_COUNT,
    VSH_OPDESC_TRANSFER_WORDS,
};
use super::vertex_shader::{
    PicaShaderFormat4Emit, PicaShaderOperandDescriptor, PicaVertexShaderInstruction,
    PicaVertexShaderInstructionFormat,
};
use std::sync::{Arc, OnceLock};

/// Number of shader input registers (v0..v15).
pub const SHADER_INPUT_REGISTERS: usize = 16;
/// Number of shader output registers (o0..o15).
pub const SHADER_OUTPUT_REGISTERS: usize = 16;
/// Number of shader temporary registers (r0..r15).
pub const SHADER_TEMPORARY_REGISTERS: usize = 16;
/// Maximum instructions executed for one vertex, including flow-control loops.
pub const MAX_SHADER_EXECUTION_INSTRUCTIONS: usize = 1_000_000;

const CALL_STACK_LIMIT: usize = 4;
const IF_STACK_LIMIT: usize = 8;
const LOOP_STACK_LIMIT: usize = 4;
const GEOMETRY_PRIMITIVE_LIMIT: usize = 4096;

/// Instructions this executor understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicaShaderOpcode {
    Add,
    Dst,
    Dp3,
    Dp4,
    Dph,
    Ex2,
    Lg2,
    Litp,
    Mul,
    Sge,
    Slt,
    Flr,
    Max,
    Min,
    Rcp,
    Rsq,
    Mova,
    Mov,
    Dphi,
    Dsti,
    Cmp,
    Sgei,
    Slti,
    Break,
    Nop,
    End,
    BreakC,
    Call,
    CallC,
    CallU,
    IfU,
    IfC,
    Loop,
    Emit,
    SetEmit,
    JmpC,
    JmpU,
    Mad,
    Madi,
}

impl PicaShaderOpcode {
    /// Identifies a supported instruction from a raw 32-bit shader word.
    ///
    /// Multiply-add forms use only the top three bits of the opcode field
    /// (0b110 = MADI, 0b111 = MAD); everything else uses the full 6-bit field.
    pub const fn from_word(word: u32) -> Option<Self> {
        match word >> 29 {
            0b111 => return Some(Self::Mad),
            0b110 => return Some(Self::Madi),
            _ => {}
        }
        // Format 1c stores CMP's opcode in bits 27..31; bit 26 belongs to CMPX.
        if word >> 27 == 0x17 {
            return Some(Self::Cmp);
        }
        match word >> 26 {
            0x00 => Some(Self::Add),
            0x01 => Some(Self::Dp3),
            0x02 => Some(Self::Dp4),
            0x03 => Some(Self::Dph),
            0x04 => Some(Self::Dst),
            0x05 => Some(Self::Ex2),
            0x06 => Some(Self::Lg2),
            0x07 => Some(Self::Litp),
            0x08 => Some(Self::Mul),
            0x09 => Some(Self::Sge),
            0x0A => Some(Self::Slt),
            0x0B => Some(Self::Flr),
            0x0C => Some(Self::Max),
            0x0D => Some(Self::Min),
            0x0E => Some(Self::Rcp),
            0x0F => Some(Self::Rsq),
            0x12 => Some(Self::Mova),
            0x13 => Some(Self::Mov),
            0x18 => Some(Self::Dphi),
            0x19 => Some(Self::Dsti),
            0x1A => Some(Self::Sgei),
            0x1B => Some(Self::Slti),
            0x20 => Some(Self::Break),
            0x21 => Some(Self::Nop),
            0x22 => Some(Self::End),
            0x23 => Some(Self::BreakC),
            0x24 => Some(Self::Call),
            0x25 => Some(Self::CallC),
            0x26 => Some(Self::CallU),
            0x27 => Some(Self::IfU),
            0x28 => Some(Self::IfC),
            0x29 => Some(Self::Loop),
            0x2A => Some(Self::Emit),
            0x2B => Some(Self::SetEmit),
            0x2C => Some(Self::JmpC),
            0x2D => Some(Self::JmpU),
            _ => None,
        }
    }

    const fn format(self) -> Option<PicaVertexShaderInstructionFormat> {
        match self {
            Self::Add
            | Self::Dp3
            | Self::Dp4
            | Self::Dph
            | Self::Dst
            | Self::Mul
            | Self::Sge
            | Self::Slt
            | Self::Max
            | Self::Min => Some(PicaVertexShaderInstructionFormat::Format1),
            Self::Ex2
            | Self::Lg2
            | Self::Litp
            | Self::Flr
            | Self::Rcp
            | Self::Rsq
            | Self::Mova
            | Self::Mov => Some(PicaVertexShaderInstructionFormat::Format1Unary),
            Self::Dphi | Self::Dsti | Self::Sgei | Self::Slti => {
                Some(PicaVertexShaderInstructionFormat::Format1Inverted)
            }
            Self::Cmp => Some(PicaVertexShaderInstructionFormat::Format1Compare),
            Self::BreakC | Self::Call | Self::CallC | Self::IfC | Self::JmpC => {
                Some(PicaVertexShaderInstructionFormat::Format2Flow)
            }
            Self::CallU | Self::IfU | Self::Loop | Self::JmpU => {
                Some(PicaVertexShaderInstructionFormat::Format3BooleanFlow)
            }
            Self::SetEmit => Some(PicaVertexShaderInstructionFormat::Format4Emit),
            Self::Mad => Some(PicaVertexShaderInstructionFormat::Format5MultiplyAdd),
            Self::Madi => Some(PicaVertexShaderInstructionFormat::Format5InvertedMultiplyAdd),
            Self::Break | Self::Emit | Self::Nop | Self::End => None,
        }
    }
}

/// Failure while running a vertex shader program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PicaShaderExecError {
    /// The program counter reached a word that was never uploaded (or the end of code space).
    InstructionNotUploaded { index: usize },
    /// The instruction names an operand descriptor that was never uploaded.
    DescriptorNotUploaded { index: usize, descriptor: usize },
    /// The opcode is not part of the supported subset.
    UnsupportedOpcode { index: usize, word: u32 },
    /// A control-flow target or block boundary lies outside uploaded code.
    InvalidControlFlowTarget { index: usize, target: usize },
    /// A conditional flow instruction names a special constant outside its bank.
    InvalidFlowConstant {
        index: usize,
        constant: usize,
        integer: bool,
    },
    /// BREAK was executed without an active LOOP.
    BreakOutsideLoop { index: usize },
    /// BREAK was executed from inside a subroutine in the LOOP body.
    BreakInsideCall { index: usize },
    /// BREAK was executed from inside an IF block in the LOOP body.
    BreakInsideIf { index: usize },
    /// EMIT/SETEMIT belong to the geometry-shader stage, not the vertex stage.
    UnsupportedGeometryInstruction { index: usize, opcode: u8 },
    /// A malformed shader exceeded its defensive execution limit.
    InstructionBudgetExceeded { budget: usize },
    /// The geometry shader program has not been finalized by the guest.
    GeometryShaderProgramNotReady,
    /// The geometry shader input buffer is not configured for point-mode input.
    UnsupportedGeometryInputMode { input_to_uniform: u8 },
    /// The configured shader mode does not select the geometry shader unit.
    GeometryShaderModeNotSelected { mode: u8 },
    /// The provided input attribute count differs from the configured buffer size.
    GeometryShaderInputCountMismatch { expected: usize, actual: usize },
    /// The dynamic geometry uniform bank has the wrong number of c-registers.
    GeometryUniformCountMismatch { expected: usize, actual: usize },
    /// SETEMIT selected vertex slot 3, which is outside the three-slot emitter.
    GeometryVertexIdOutOfRange { index: usize, vertex_id: u8 },
    /// The geometry shader emitted more primitives than the defensive limit.
    GeometryPrimitiveBudgetExceeded { budget: usize },
}

impl std::fmt::Display for PicaShaderExecError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InstructionNotUploaded { index } => {
                write!(formatter, "shader instruction {index} was not uploaded")
            }
            Self::DescriptorNotUploaded { index, descriptor } => write!(
                formatter,
                "shader instruction {index} uses operand descriptor {descriptor}, which was not uploaded"
            ),
            Self::UnsupportedOpcode { index, word } => write!(
                formatter,
                "shader instruction {index} ({word:#010x}) is not in the supported subset"
            ),
            Self::InvalidControlFlowTarget { index, target } => write!(
                formatter,
                "shader instruction {index} targets invalid code offset {target}"
            ),
            Self::InvalidFlowConstant {
                index,
                constant,
                integer,
            } => write!(
                formatter,
                "shader instruction {index} uses invalid {} constant {constant}",
                if *integer { "integer" } else { "boolean" }
            ),
            Self::BreakOutsideLoop { index } => {
                write!(
                    formatter,
                    "shader BREAK at instruction {index} has no active LOOP"
                )
            }
            Self::BreakInsideCall { index } => write!(
                formatter,
                "shader BREAK at instruction {index} crosses an active CALL frame"
            ),
            Self::BreakInsideIf { index } => write!(
                formatter,
                "shader BREAK at instruction {index} is inside an active IF block"
            ),
            Self::UnsupportedGeometryInstruction { index, opcode } => write!(
                formatter,
                "geometry-shader instruction {opcode:#04x} at {index} cannot run in the vertex stage"
            ),
            Self::InstructionBudgetExceeded { budget } => {
                write!(
                    formatter,
                    "shader exceeded the {budget}-instruction execution budget"
                )
            }
            Self::GeometryShaderProgramNotReady => {
                formatter.write_str("geometry shader program upload is not finalized")
            }
            Self::UnsupportedGeometryInputMode { input_to_uniform } => write!(
                formatter,
                "geometry shader input-to-uniform mode {input_to_uniform} is not supported yet"
            ),
            Self::GeometryShaderModeNotSelected { mode } => write!(
                formatter,
                "geometry shader mode {mode:#04x} is not selected"
            ),
            Self::GeometryShaderInputCountMismatch { expected, actual } => write!(
                formatter,
                "geometry shader expects {expected} input attributes, received {actual}"
            ),
            Self::GeometryUniformCountMismatch { expected, actual } => write!(
                formatter,
                "geometry shader expects {expected} dynamic c-registers, received {actual}"
            ),
            Self::GeometryVertexIdOutOfRange { index, vertex_id } => write!(
                formatter,
                "geometry shader EMIT at {index} selected invalid vertex slot {vertex_id}"
            ),
            Self::GeometryPrimitiveBudgetExceeded { budget } => write!(
                formatter,
                "geometry shader exceeded the {budget}-primitive emission limit"
            ),
        }
    }
}

impl std::error::Error for PicaShaderExecError {}

/// One triangle emitted by the PICA geometry shader, in guest output-mask order.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaGeometryEmittedPrimitive {
    pub vertices: [Vec<[f32; 4]>; 3],
    pub winding_reversed: bool,
}

/// Result of executing a geometry shader over one assembled point-mode input batch.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaGeometryShaderOutput {
    pub emitted_primitives: Vec<PicaGeometryEmittedPrimitive>,
    pub executed_instructions: usize,
    pub comparison_flags: [bool; 2],
    pub address_registers: [i32; 2],
    pub loop_counter: i32,
}

/// Registers produced by one vertex shader run.
#[derive(Clone, Debug, PartialEq)]
pub struct PicaVertexShaderOutput {
    pub outputs: [[f32; 4]; SHADER_OUTPUT_REGISTERS],
    pub executed_instructions: usize,
    pub comparison_flags: [bool; 2],
    pub address_registers: [i32; 2],
    pub loop_counter: i32,
}

/// Predecoded metadata shared by every vertex executed by a program snapshot.
#[derive(Clone, Copy, Debug)]
struct DecodedShaderInstruction {
    opcode: PicaShaderOpcode,
    instruction: Option<PicaVertexShaderInstruction>,
    descriptor_index: Option<usize>,
    descriptor: Option<PicaShaderOperandDescriptor>,
}

/// Identity of guest shader instructions and operand descriptors.
///
/// Constant banks are deliberately excluded: they are runtime data, not a
/// reason to create another host graphics pipeline. Arc-backed words make
/// cloning a pipeline key cheap while equality still compares the full code.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PicaShaderProgramKey {
    code: Arc<[Option<u32>]>,
    descriptors: Arc<[Option<u32>]>,
}

impl PicaShaderProgramKey {
    pub fn code_words(&self) -> &[Option<u32>] {
        &self.code
    }

    pub fn operand_descriptor_words(&self) -> &[Option<u32>] {
        &self.descriptors
    }
}

/// Failure while lowering a PICA vertex shader to the supported WGSL subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PicaShaderTranslationError {
    InstructionNotUploaded {
        index: usize,
    },
    UnsupportedInstruction {
        index: usize,
        word: u32,
    },
    UnsupportedOpcode {
        index: usize,
        opcode: PicaShaderOpcode,
    },
    DescriptorNotUploaded {
        index: usize,
        descriptor: usize,
    },
    RelativeAddressingUnsupported {
        index: usize,
        register: u8,
        address_index: u8,
    },
    InvalidBooleanUniform {
        index: usize,
        constant: usize,
    },
    InvalidFlowTarget {
        index: usize,
        target: usize,
    },
    BackwardJumpUnsupported {
        index: usize,
        target: usize,
    },
    RecursiveCallUnsupported {
        index: usize,
        target: usize,
    },
    CallDepthExceeded {
        index: usize,
        depth: usize,
    },
    /// Four CALL scopes would close at the same instruction. Hardware (and the
    /// CPU interpreter) lose the fourth return address there, which in-place
    /// expansion cannot reproduce, so the shader must run on the CPU.
    FourthReturnHardwareBug {
        index: usize,
    },
    InvalidEntrypoint {
        entrypoint: usize,
    },
    MissingEndInstruction,
}

impl std::fmt::Display for PicaShaderTranslationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InstructionNotUploaded { index } => {
                write!(
                    formatter,
                    "PICA shader instruction {index} was not uploaded before END"
                )
            }
            Self::UnsupportedInstruction { index, word } => write!(
                formatter,
                "PICA shader instruction {index} ({word:#010x}) cannot be decoded"
            ),
            Self::UnsupportedOpcode { index, opcode } => write!(
                formatter,
                "PICA shader opcode {opcode:?} at instruction {index} is not supported by the WGSL lowering"
            ),
            Self::DescriptorNotUploaded { index, descriptor } => write!(
                formatter,
                "PICA shader instruction {index} needs operand descriptor {descriptor}, which was not uploaded"
            ),
            Self::RelativeAddressingUnsupported {
                index,
                register,
                address_index,
            } => write!(
                formatter,
                "PICA shader instruction {index} uses relative constant register {register:#04x} through address register {address_index}, which is not supported by the WGSL lowering"
            ),
            Self::InvalidBooleanUniform { index, constant } => write!(
                formatter,
                "PICA shader IFU at instruction {index} references invalid boolean uniform b{constant}"
            ),
            Self::InvalidFlowTarget { index, target } => write!(
                formatter,
                "PICA shader flow instruction at index {index} has invalid target {target}"
            ),
            Self::BackwardJumpUnsupported { index, target } => write!(
                formatter,
                "PICA shader jump at instruction {index} targets {target}; backward/self jumps require the dynamic-PC WGSL dispatcher"
            ),
            Self::RecursiveCallUnsupported { index, target } => write!(
                formatter,
                "PICA shader CALL at instruction {index} recursively re-enters subroutine {target}, which cannot be statically expanded"
            ),
            Self::CallDepthExceeded { index, depth } => write!(
                formatter,
                "PICA shader CALL at instruction {index} exceeds the statically expandable call depth ({depth})"
            ),
            Self::FourthReturnHardwareBug { index } => write!(
                formatter,
                "PICA shader CALL at instruction {index} closes four call scopes at once; the hardware drops the fourth return address, which static expansion cannot reproduce"
            ),
            Self::InvalidEntrypoint { entrypoint } => write!(
                formatter,
                "PICA shader entrypoint {entrypoint} is outside the available instruction buffer"
            ),
            Self::MissingEndInstruction => {
                formatter.write_str("PICA shader has no END instruction or implicit final END slot")
            }
        }
    }
}

impl std::error::Error for PicaShaderTranslationError {}

/// Snapshot of an uploaded vertex shader program, ready to run per vertex.
#[derive(Clone, Debug)]
pub struct PicaVertexShaderProgram {
    code: Arc<[Option<u32>]>,
    descriptors: Arc<[Option<u32>]>,
    decoded: Arc<[Option<DecodedShaderInstruction>]>,
    /// Translated source is keyed by immutable code/descriptors and shared by runtime snapshots.
    wgsl_cache: Arc<OnceLock<Result<Arc<str>, PicaShaderTranslationError>>>,
    uniforms: Arc<[[f32; 4]]>,
    boolean_uniforms: u16,
    integer_uniforms: [[u8; 4]; 4],
}

impl PicaVertexShaderProgram {
    /// Creates a program where `None` marks words that were never uploaded.
    pub fn new(
        code: Vec<Option<u32>>,
        descriptors: Vec<Option<u32>>,
        uniforms: Vec<[f32; 4]>,
    ) -> Self {
        let decoded: Vec<Option<DecodedShaderInstruction>> = code
            .iter()
            .map(|uploaded| {
                let word = (*uploaded)?;
                let opcode = PicaShaderOpcode::from_word(word)?;
                let instruction = opcode
                    .format()
                    .map(|format| PicaVertexShaderInstruction::decode(word, format));
                let descriptor_index =
                    instruction.and_then(PicaVertexShaderInstruction::operand_descriptor_index);
                let descriptor = descriptor_index.and_then(|index| {
                    descriptors
                        .get(index)
                        .copied()
                        .flatten()
                        .map(PicaShaderOperandDescriptor::decode)
                });
                Some(DecodedShaderInstruction {
                    opcode,
                    instruction,
                    descriptor_index,
                    descriptor,
                })
            })
            .collect();
        Self {
            code: Arc::from(code),
            descriptors: Arc::from(descriptors),
            decoded: Arc::from(decoded),
            wgsl_cache: Arc::new(OnceLock::new()),
            uniforms: Arc::from(uniforms),
            boolean_uniforms: 0,
            integer_uniforms: [[0; 4]; 4],
        }
    }

    /// Returns a collision-safe identity for static pipeline lookup.
    pub fn pipeline_key(&self) -> PicaShaderProgramKey {
        PicaShaderProgramKey {
            code: Arc::clone(&self.code),
            descriptors: Arc::clone(&self.descriptors),
        }
    }

    /// Raw uploaded instruction words. Unwritten slots remain None.
    pub fn code_words(&self) -> &[Option<u32>] {
        &self.code
    }

    /// Raw uploaded operand-descriptor words. Unwritten slots remain None.
    pub fn operand_descriptor_words(&self) -> &[Option<u32>] {
        &self.descriptors
    }

    /// Captured c0-c95 vector constants.
    pub fn vector_uniforms(&self) -> &[[f32; 4]] {
        &self.uniforms
    }

    /// Captured raw b0-b15 boolean constant bank.
    pub const fn boolean_uniforms_raw(&self) -> u16 {
        self.boolean_uniforms
    }

    /// Captured raw i0-i3 integer constant bank.
    pub const fn integer_uniforms_raw(&self) -> &[[u8; 4]; 4] {
        &self.integer_uniforms
    }

    /// Adds the PICA200 boolean and integer constant banks to this program snapshot.
    pub fn with_special_registers(
        mut self,
        boolean_uniforms: u16,
        integer_uniforms: [[u8; 4]; 4],
    ) -> Self {
        self.boolean_uniforms = boolean_uniforms;
        self.integer_uniforms = integer_uniforms;
        self
    }

    /// Refreshes per-draw constants while retaining the decoded instruction stream.
    pub fn with_runtime_state(
        mut self,
        uniforms: Vec<[f32; 4]>,
        boolean_uniforms: u16,
        integer_uniforms: [[u8; 4]; 4],
    ) -> Self {
        self.uniforms = Arc::from(uniforms);
        self.boolean_uniforms = boolean_uniforms;
        self.integer_uniforms = integer_uniforms;
        self
    }

    /// Lowers the supported PICA vertex-shader subset into a WGSL function.
    ///
    /// The generated function accepts sixteen vec4 input registers and a
    /// 96-entry float constant bank, and returns the sixteen PICA output
    /// registers. MOVA, CMP, IFU/IFC, bounded acyclic CALL/CALLC/CALLU,
    /// forward JMPC/JMPU within the enclosing structured region, and a0/a1
    /// relative constant addressing are supported. Recursive/deep calls,
    /// backward or out-of-region jumps, LOOP, BREAK/BREAKC, geometry emission,
    /// and aL-based addressing remain unsupported.
    ///
    /// This is a backend-neutral lowering step. It does not create a wgpu
    /// pipeline or replace the reference CPU executor.
    pub fn to_wgsl(&self) -> Result<String, PicaShaderTranslationError> {
        self.to_wgsl_shared().map(|source| source.to_string())
    }

    /// Returns cached WGSL source shared across clones and runtime-constant snapshots.
    ///
    /// The cache is safe to share because generated source depends only on
    /// uploaded instruction words and operand descriptors, not guest uniforms.
    pub fn to_wgsl_shared(&self) -> Result<Arc<str>, PicaShaderTranslationError> {
        self.wgsl_cache
            .get_or_init(|| lower_vertex_shader_to_wgsl(self, 0).map(Arc::<str>::from))
            .clone()
    }

    /// Lowers this program starting at one of its uploaded PICA instruction slots.
    ///
    /// Entry point zero reuses the shared source cache. Other entrypoints are
    /// lowered independently because they produce different static shader code.
    pub fn to_wgsl_at_entrypoint(
        &self,
        entrypoint: usize,
    ) -> Result<String, PicaShaderTranslationError> {
        if entrypoint == 0 {
            return self.to_wgsl();
        }
        lower_vertex_shader_to_wgsl(self, entrypoint)
    }

    /// Returns one of the sixteen PICA200 boolean constants b0-b15.
    pub fn boolean_uniform(&self, index: usize) -> Option<bool> {
        (index < 16).then(|| self.boolean_uniforms & (1 << index) != 0)
    }

    /// Returns one uploaded integer constant i0-i3 as its four guest bytes.
    pub fn integer_uniform(&self, index: usize) -> Option<[u8; 4]> {
        self.integer_uniforms.get(index).copied()
    }

    /// Creates a program from fully uploaded code and descriptor words.
    pub fn from_words(code: &[u32], descriptors: &[u32], uniforms: &[[f32; 4]]) -> Self {
        Self::new(
            code.iter().copied().map(Some).collect(),
            descriptors.iter().copied().map(Some).collect(),
            uniforms.to_vec(),
        )
    }

    /// Runs the program from `entry` until END with the given v0..v15 inputs.
    ///
    /// Temporaries and outputs start at zero. Constants that were never
    /// uploaded read as zero.
    /// Runs the vertex stage. Geometry-only instructions remain rejected here.
    pub fn run(
        &self,
        entry: usize,
        inputs: &[[f32; 4]; SHADER_INPUT_REGISTERS],
    ) -> Result<PicaVertexShaderOutput, PicaShaderExecError> {
        self.run_internal(entry, inputs, None, None)
            .map(|(output, _)| output)
    }

    fn run_geometry(
        &self,
        entry: usize,
        inputs: &[[f32; 4]; SHADER_INPUT_REGISTERS],
        output_mask: u16,
    ) -> Result<PicaGeometryShaderOutput, PicaShaderExecError> {
        let (output, emitted_primitives) =
            self.run_internal(entry, inputs, Some(output_mask), None)?;
        Ok(PicaGeometryShaderOutput {
            emitted_primitives,
            executed_instructions: output.executed_instructions,
            comparison_flags: output.comparison_flags,
            address_registers: output.address_registers,
            loop_counter: output.loop_counter,
        })
    }

    fn run_geometry_with_uniforms(
        &self,
        entry: usize,
        uniforms: &[[f32; 4]],
        output_mask: u16,
    ) -> Result<PicaGeometryShaderOutput, PicaShaderExecError> {
        let inputs = [[0.0; 4]; SHADER_INPUT_REGISTERS];
        let (output, emitted_primitives) =
            self.run_internal(entry, &inputs, Some(output_mask), Some(uniforms))?;
        Ok(PicaGeometryShaderOutput {
            emitted_primitives,
            executed_instructions: output.executed_instructions,
            comparison_flags: output.comparison_flags,
            address_registers: output.address_registers,
            loop_counter: output.loop_counter,
        })
    }

    fn run_internal<'a>(
        &'a self,
        entry: usize,
        inputs: &'a [[f32; 4]; SHADER_INPUT_REGISTERS],
        geometry_output_mask: Option<u16>,
        uniforms_override: Option<&'a [[f32; 4]]>,
    ) -> Result<(PicaVertexShaderOutput, Vec<PicaGeometryEmittedPrimitive>), PicaShaderExecError>
    {
        let mut machine = Machine {
            program: self,
            inputs,
            uniforms_override,
            temporaries: [[0.0; 4]; SHADER_TEMPORARY_REGISTERS],
            outputs: [[[0.0; 4]; SHADER_OUTPUT_REGISTERS]; 2],
            output_bank: 0,
            geometry_emitter: geometry_output_mask.map(GeometryEmitter::new),
            comparison_flags: [false; 2],
            address_registers: [0; 2],
            loop_counter: 0,
            call_stack: Vec::new(),
            if_stack: Vec::new(),
            loop_stack: Vec::new(),
        };
        let mut index = entry;
        let mut executed_instructions = 0usize;
        let mut should_stop = false;
        loop {
            if executed_instructions >= MAX_SHADER_EXECUTION_INSTRUCTIONS {
                return Err(PicaShaderExecError::InstructionBudgetExceeded {
                    budget: MAX_SHADER_EXECUTION_INSTRUCTIONS,
                });
            }
            // Azahar reserves the last word of the 4096-entry PICA
            // program space as an implicit END, regardless of the uploaded
            // contents at that address. Real PICA snapshots always carry the
            // full transfer space; short synthetic programs retain strict
            // uploaded-word validation.
            let implicit_end =
                self.code.len() == VSH_CODE_TRANSFER_WORDS && index >= VSH_CODE_TRANSFER_WORDS - 1;
            let (word, decoded) = if implicit_end {
                (
                    0x22 << 26,
                    DecodedShaderInstruction {
                        opcode: PicaShaderOpcode::End,
                        instruction: None,
                        descriptor_index: None,
                        descriptor: None,
                    },
                )
            } else {
                let word = self
                    .code
                    .get(index)
                    .copied()
                    .flatten()
                    .ok_or(PicaShaderExecError::InstructionNotUploaded { index })?;
                let decoded = self
                    .decoded
                    .get(index)
                    .copied()
                    .flatten()
                    .ok_or(PicaShaderExecError::UnsupportedOpcode { index, word })?;
                (word, decoded)
            };
            let opcode = decoded.opcode;
            executed_instructions += 1;
            let mut next_index =
                index
                    .checked_add(1)
                    .ok_or(PicaShaderExecError::InvalidControlFlowTarget {
                        index,
                        target: usize::MAX,
                    })?;
            let instruction_next_index = next_index;
            let mut jump_target = None;
            let mut break_pending = opcode == PicaShaderOpcode::Break;
            match opcode {
                PicaShaderOpcode::Nop => {}
                PicaShaderOpcode::End => {
                    // The reference interpreter resolves CALL/IF/LOOP stack
                    // boundaries for END before terminating the shader.
                    should_stop = true;
                }
                PicaShaderOpcode::Break => {}
                PicaShaderOpcode::BreakC
                | PicaShaderOpcode::Call
                | PicaShaderOpcode::CallC
                | PicaShaderOpcode::CallU
                | PicaShaderOpcode::IfU
                | PicaShaderOpcode::IfC
                | PicaShaderOpcode::Loop
                | PicaShaderOpcode::JmpC
                | PicaShaderOpcode::JmpU => {
                    machine.execute_flow(
                        index,
                        decoded,
                        &mut next_index,
                        &mut jump_target,
                        &mut break_pending,
                    )?;
                }
                PicaShaderOpcode::Emit => {
                    if geometry_output_mask.is_none() {
                        return Err(PicaShaderExecError::UnsupportedGeometryInstruction {
                            index,
                            opcode: (word >> 26) as u8,
                        });
                    }
                    machine.emit_geometry_vertex(index)?;
                }
                PicaShaderOpcode::SetEmit => {
                    if geometry_output_mask.is_none() {
                        return Err(PicaShaderExecError::UnsupportedGeometryInstruction {
                            index,
                            opcode: (word >> 26) as u8,
                        });
                    }
                    machine.set_geometry_emit_state(index, decoded, (word >> 26) as u8)?;
                }
                _ => machine.execute(index, decoded)?,
            }
            machine.resolve_control_flow(
                instruction_next_index,
                &mut next_index,
                jump_target,
                break_pending,
            );
            index = next_index;
            if should_stop {
                let output_registers = machine.outputs[0];
                let emitted_primitives = machine
                    .geometry_emitter
                    .take()
                    .map(|emitter| emitter.emitted_primitives)
                    .unwrap_or_default();
                return Ok((
                    PicaVertexShaderOutput {
                        outputs: output_registers,
                        executed_instructions,
                        comparison_flags: machine.comparison_flags,
                        address_registers: machine.address_registers,
                        loop_counter: machine.loop_counter,
                    },
                    emitted_primitives,
                ));
            }
        }
    }
}

fn wgsl_shader_source(
    source: Source,
    selector: u8,
    negate: bool,
    instruction_index: usize,
) -> Result<String, PicaShaderTranslationError> {
    // aL is only changed by LOOP, which is not part of this straight-line
    // lowering yet. MOVA-driven a0/a1 indexing is supported.
    if source.register >= 0x20 && source.address_index == 3 {
        return Err(PicaShaderTranslationError::RelativeAddressingUnsupported {
            index: instruction_index,
            register: source.register,
            address_index: source.address_index,
        });
    }

    let register_expression = match source.register {
        0x00..=0x0F => format!("inputs[{}]", source.register),
        0x10..=0x1F => format!("temporaries[{}]", source.register - 0x10),
        register => {
            let constant_index = (usize::from(register - 0x20)) & 0x7F;
            match source.address_index {
                0 => {
                    if constant_index < VSH_FLOAT_UNIFORM_COUNT {
                        format!("constants.values[{constant_index}]")
                    } else {
                        "vec4<f32>(1.0)".to_string()
                    }
                }
                1 => {
                    format!("pica_read_constant(constants, {constant_index}, address_registers[0])")
                }
                2 => {
                    format!("pica_read_constant(constants, {constant_index}, address_registers[1])")
                }
                _ => {
                    return Err(PicaShaderTranslationError::RelativeAddressingUnsupported {
                        index: instruction_index,
                        register,
                        address_index: source.address_index,
                    });
                }
            }
        }
    };

    let components = ['x', 'y', 'z', 'w'];
    let mut swizzle = String::with_capacity(4);
    for lane in 0..4 {
        let component = PicaShaderOperandDescriptor::source_component(selector, lane)
            .expect("WGSL lowering iterates the four valid vector lanes");
        swizzle.push(components[usize::from(component)]);
    }
    let sign = if negate { "-" } else { "" };
    Ok(format!("({sign}({register_expression})).{swizzle}"))
}

fn is_wgsl_opcode_supported(opcode: PicaShaderOpcode) -> bool {
    matches!(
        opcode,
        PicaShaderOpcode::Add
            | PicaShaderOpcode::Dst
            | PicaShaderOpcode::Dph
            | PicaShaderOpcode::Mul
            | PicaShaderOpcode::Sge
            | PicaShaderOpcode::Slt
            | PicaShaderOpcode::Flr
            | PicaShaderOpcode::Max
            | PicaShaderOpcode::Min
            | PicaShaderOpcode::Dp3
            | PicaShaderOpcode::Dp4
            | PicaShaderOpcode::Ex2
            | PicaShaderOpcode::Lg2
            | PicaShaderOpcode::Litp
            | PicaShaderOpcode::Rcp
            | PicaShaderOpcode::Rsq
            | PicaShaderOpcode::Mov
            | PicaShaderOpcode::Mova
            | PicaShaderOpcode::Cmp
            | PicaShaderOpcode::Call
            | PicaShaderOpcode::CallC
            | PicaShaderOpcode::CallU
            | PicaShaderOpcode::IfC
            | PicaShaderOpcode::IfU
            | PicaShaderOpcode::JmpC
            | PicaShaderOpcode::JmpU
            | PicaShaderOpcode::Dphi
            | PicaShaderOpcode::Dsti
            | PicaShaderOpcode::Sgei
            | PicaShaderOpcode::Slti
            | PicaShaderOpcode::Mad
            | PicaShaderOpcode::Madi
    )
}

fn wgsl_expression(opcode: PicaShaderOpcode, index: usize) -> Option<String> {
    let a = format!("pica_{index}_a");
    let b = format!("pica_{index}_b");
    let c = format!("pica_{index}_c");
    let expression = match opcode {
        PicaShaderOpcode::Add => format!("{a} + {b}"),
        PicaShaderOpcode::Dst => {
            format!("vec4<f32>(1.0, pica_mul({a}.y, {b}.y), {a}.z, {b}.w)")
        }
        PicaShaderOpcode::Dsti => {
            format!("vec4<f32>(1.0, pica_mul({b}.y, {a}.y), {b}.z, {a}.w)")
        }
        PicaShaderOpcode::Mul => format!("pica_mul4({a}, {b})"),
        PicaShaderOpcode::Sge | PicaShaderOpcode::Sgei => {
            format!("select(vec4<f32>(0.0), vec4<f32>(1.0), {a} >= {b})")
        }
        PicaShaderOpcode::Slt | PicaShaderOpcode::Slti => {
            format!("select(vec4<f32>(0.0), vec4<f32>(1.0), {a} < {b})")
        }
        PicaShaderOpcode::Flr => format!("floor({a})"),
        PicaShaderOpcode::Max => format!("select({b}, {a}, {a} > {b})"),
        PicaShaderOpcode::Min => format!("select({b}, {a}, {a} < {b})"),
        PicaShaderOpcode::Dp3 => format!("vec4<f32>(pica_dot3({a}, {b}))"),
        PicaShaderOpcode::Dp4 => format!("vec4<f32>(pica_dot4({a}, {b}))"),
        PicaShaderOpcode::Dph | PicaShaderOpcode::Dphi => {
            format!("vec4<f32>(pica_dot4(vec4<f32>({a}.xyz, 1.0), {b}))")
        }
        PicaShaderOpcode::Ex2 => format!("vec4<f32>(exp2({a}.x))"),
        PicaShaderOpcode::Lg2 => format!("vec4<f32>(log2({a}.x))"),
        // LITP's comparison flags feed the conditional-flow subset supported by
        // this lowering. Its four result lanes, including PICA's NaN/equality
        // selection rules, match the reference interpreter.
        PicaShaderOpcode::Litp => format!(
            "vec4<f32>(pica_max({a}.x, 0.0), pica_max(pica_min({a}.y, 127.99609), -127.99609), 0.0, pica_max({a}.w, 0.0))"
        ),
        PicaShaderOpcode::Rcp => format!("vec4<f32>(1.0 / {a}.x)"),
        PicaShaderOpcode::Rsq => format!("vec4<f32>(1.0 / sqrt({a}.x))"),
        PicaShaderOpcode::Mov => a,
        PicaShaderOpcode::Mad | PicaShaderOpcode::Madi => format!("pica_mul4({a}, {b}) + {c}"),
        _ => return None,
    };
    Some(expression)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StaticCallRange {
    start: usize,
    /// First instruction after the subroutine body.
    end: usize,
    /// Instruction the CALL returns to.
    return_pc: usize,
}

fn lower_shader_range_with_context(
    program: &PicaVertexShaderProgram,
    start: usize,
    end: usize,
    call_path: &[StaticCallRange],
) -> Result<String, PicaShaderTranslationError> {
    let mut body = String::new();
    let mut index = start;
    while index < end {
        let (statement, next_index) = lower_shader_instruction(program, index, end, call_path)?;
        if next_index <= index || next_index > end {
            return Err(PicaShaderTranslationError::InvalidFlowTarget {
                index,
                target: next_index,
            });
        }
        body.push_str(&statement);
        index = next_index;
    }
    Ok(body)
}

fn lower_shader_instruction(
    program: &PicaVertexShaderProgram,
    index: usize,
    enclosing_end: usize,
    call_path: &[StaticCallRange],
) -> Result<(String, usize), PicaShaderTranslationError> {
    let Some(word) = program.code.get(index).copied().flatten() else {
        return Err(PicaShaderTranslationError::InstructionNotUploaded { index });
    };
    let opcode = PicaShaderOpcode::from_word(word)
        .ok_or(PicaShaderTranslationError::UnsupportedInstruction { index, word })?;
    if opcode == PicaShaderOpcode::End {
        return Err(PicaShaderTranslationError::UnsupportedOpcode { index, opcode });
    }
    if opcode == PicaShaderOpcode::Nop {
        return Ok((String::new(), index + 1));
    }
    if !is_wgsl_opcode_supported(opcode) {
        return Err(PicaShaderTranslationError::UnsupportedOpcode { index, opcode });
    }

    let decoded = program
        .decoded
        .get(index)
        .copied()
        .flatten()
        .ok_or(PicaShaderTranslationError::UnsupportedInstruction { index, word })?;
    let instruction = decoded
        .instruction
        .ok_or(PicaShaderTranslationError::UnsupportedOpcode { index, opcode })?;

    if opcode == PicaShaderOpcode::IfU || opcode == PicaShaderOpcode::IfC {
        let (else_target, else_length, condition) = match (opcode, instruction) {
            (PicaShaderOpcode::IfU, PicaVertexShaderInstruction::Format3BooleanFlow(flow)) => {
                let constant = usize::from(flow.constant_id);
                if constant >= 16 {
                    return Err(PicaShaderTranslationError::InvalidBooleanUniform {
                        index,
                        constant,
                    });
                }
                (
                    usize::from(flow.destination_offset),
                    usize::from(flow.instruction_count),
                    format!("(constants.boolean_uniforms & (1u << {constant}u)) != 0u"),
                )
            }
            (PicaShaderOpcode::IfC, PicaVertexShaderInstruction::Format2Flow(flow)) => (
                usize::from(flow.destination_offset),
                usize::from(flow.instruction_count),
                format!(
                    "pica_flow_condition(comparison_flags[0], comparison_flags[1], {}u, {}, {})",
                    flow.condition_operator, flow.reference_x, flow.reference_y
                ),
            ),
            _ => {
                return Err(PicaShaderTranslationError::UnsupportedOpcode { index, opcode });
            }
        };

        let resume_target = else_target.checked_add(else_length).ok_or(
            PicaShaderTranslationError::InvalidFlowTarget {
                index,
                target: usize::MAX,
            },
        )?;
        if else_target < index + 1 || resume_target > enclosing_end {
            return Err(PicaShaderTranslationError::InvalidFlowTarget {
                index,
                target: resume_target,
            });
        }

        let true_body =
            lower_shader_range_with_context(program, index + 1, else_target, call_path)?;
        let false_body =
            lower_shader_range_with_context(program, else_target, resume_target, call_path)?;
        let statement =
            format!("    if ({condition}) {{\n{true_body}    }} else {{\n{false_body}    }}\n");
        return Ok((statement, resume_target));
    }

    if opcode == PicaShaderOpcode::JmpC || opcode == PicaShaderOpcode::JmpU {
        let (target, condition) = match (opcode, instruction) {
            (PicaShaderOpcode::JmpC, PicaVertexShaderInstruction::Format2Flow(flow)) => (
                usize::from(flow.destination_offset),
                format!(
                    "pica_flow_condition(comparison_flags[0], comparison_flags[1], {}u, {}, {})",
                    flow.condition_operator, flow.reference_x, flow.reference_y
                ),
            ),
            (PicaShaderOpcode::JmpU, PicaVertexShaderInstruction::Format3BooleanFlow(flow)) => {
                let constant = usize::from(flow.constant_id);
                if constant >= 16 {
                    return Err(PicaShaderTranslationError::InvalidBooleanUniform {
                        index,
                        constant,
                    });
                }
                let base = format!("((constants.boolean_uniforms & (1u << {constant}u)) != 0u)");
                let condition = if flow.instruction_count & 1 != 0 {
                    format!("!({base})")
                } else {
                    base
                };
                (usize::from(flow.destination_offset), condition)
            }
            _ => {
                return Err(PicaShaderTranslationError::UnsupportedOpcode { index, opcode });
            }
        };

        if target <= index {
            return Err(PicaShaderTranslationError::BackwardJumpUnsupported { index, target });
        }
        if target >= enclosing_end {
            return Err(PicaShaderTranslationError::InvalidFlowTarget { index, target });
        }

        // A taken forward jump skips the intervening instruction range. When
        // the condition is false, the range executes normally before the
        // lowering resumes at the absolute destination.
        let fallthrough_body =
            lower_shader_range_with_context(program, index + 1, target, call_path)?;
        let statement = format!("    if (!({condition})) {{\n{fallthrough_body}    }}\n");
        return Ok((statement, target));
    }

    if matches!(
        opcode,
        PicaShaderOpcode::Call | PicaShaderOpcode::CallC | PicaShaderOpcode::CallU
    ) {
        let (target, instruction_count, condition) = match (opcode, instruction) {
            (PicaShaderOpcode::Call, PicaVertexShaderInstruction::Format2Flow(flow)) => (
                usize::from(flow.destination_offset),
                usize::from(flow.instruction_count),
                None,
            ),
            (PicaShaderOpcode::CallC, PicaVertexShaderInstruction::Format2Flow(flow)) => (
                usize::from(flow.destination_offset),
                usize::from(flow.instruction_count),
                Some(format!(
                    "pica_flow_condition(comparison_flags[0], comparison_flags[1], {}u, {}, {})",
                    flow.condition_operator, flow.reference_x, flow.reference_y
                )),
            ),
            (PicaShaderOpcode::CallU, PicaVertexShaderInstruction::Format3BooleanFlow(flow)) => {
                let constant = usize::from(flow.constant_id);
                if constant >= 16 {
                    return Err(PicaShaderTranslationError::InvalidBooleanUniform {
                        index,
                        constant,
                    });
                }
                (
                    usize::from(flow.destination_offset),
                    usize::from(flow.instruction_count),
                    Some(format!(
                        "((constants.boolean_uniforms & (1u << {constant}u)) != 0u)"
                    )),
                )
            }
            _ => {
                return Err(PicaShaderTranslationError::UnsupportedOpcode { index, opcode });
            }
        };

        let end_target = target.checked_add(instruction_count).ok_or(
            PicaShaderTranslationError::InvalidFlowTarget {
                index,
                target: usize::MAX,
            },
        )?;
        if instruction_count == 0 || target >= program.code.len() || end_target > program.code.len()
        {
            return Err(PicaShaderTranslationError::InvalidFlowTarget {
                index,
                target: end_target,
            });
        }

        if call_path.len() >= CALL_STACK_LIMIT {
            return Err(PicaShaderTranslationError::CallDepthExceeded {
                index,
                depth: call_path.len() + 1,
            });
        }
        if call_path.iter().any(|range| range.start == target) {
            return Err(PicaShaderTranslationError::RecursiveCallUnsupported { index, target });
        }

        // Expand a bounded, acyclic call graph in place. This preserves register
        // and comparison-flag sharing without introducing WGSL recursion. Paths
        // that exceed the PICA call-stack depth or re-enter an active target are
        // rejected rather than being assigned different return semantics.
        let mut nested_call_path = call_path.to_vec();
        nested_call_path.push(StaticCallRange {
            start: target,
            end: end_target,
            return_pc: index + 1,
        });
        let call_body =
            lower_shader_range_with_context(program, target, end_target, &nested_call_path)?;
        // Checked after the body so a deeper CALL still reports CallDepthExceeded.
        if let [outer, second, third, innermost] = nested_call_path[..] {
            if innermost.return_pc == third.end
                && third.return_pc == second.end
                && second.return_pc == outer.end
            {
                return Err(PicaShaderTranslationError::FourthReturnHardwareBug { index });
            }
        }
        let statement = if let Some(condition) = condition {
            format!("    if ({condition}) {{\n{call_body}    }}\n")
        } else {
            call_body
        };
        return Ok((statement, index + 1));
    }

    if opcode == PicaShaderOpcode::Cmp {
        let PicaVertexShaderInstruction::Format1Compare(compare) = instruction else {
            return Err(PicaShaderTranslationError::UnsupportedOpcode { index, opcode });
        };
        let descriptor =
            decoded
                .descriptor
                .ok_or(PicaShaderTranslationError::DescriptorNotUploaded {
                    index,
                    descriptor: decoded
                        .descriptor_index
                        .unwrap_or(usize::from(compare.descriptor)),
                })?;
        let source_a = wgsl_shader_source(
            Source {
                register: compare.source1,
                address_index: compare.source1_address_index,
            },
            descriptor.source1_selector,
            descriptor.source1_negate,
            index,
        )?;
        let source_b = wgsl_shader_source(
            Source {
                register: compare.source2,
                address_index: 0,
            },
            descriptor.source2_selector,
            descriptor.source2_negate,
            index,
        )?;
        let statement = format!(
            "    let pica_{index}_cmp_a = {source_a};\n    let pica_{index}_cmp_b = {source_b};\n    comparison_flags[0] = pica_compare(pica_{index}_cmp_a.x, pica_{index}_cmp_b.x, {}u);\n    comparison_flags[1] = pica_compare(pica_{index}_cmp_a.y, pica_{index}_cmp_b.y, {}u);\n",
            compare.compare_x, compare.compare_y
        );
        return Ok((statement, index + 1));
    }

    let (destination, descriptor_index, sources) = operands(instruction);
    let descriptor =
        decoded
            .descriptor
            .ok_or(PicaShaderTranslationError::DescriptorNotUploaded {
                index,
                descriptor: decoded.descriptor_index.unwrap_or(descriptor_index),
            })?;
    let selectors = [
        (descriptor.source1_selector, descriptor.source1_negate),
        (descriptor.source2_selector, descriptor.source2_negate),
        (descriptor.source3_selector, descriptor.source3_negate),
    ];
    let source_names = ["a", "b", "c"];
    let mut body = String::new();
    for (slot, source) in sources.iter().enumerate() {
        if let Some(source) = source {
            let expression =
                wgsl_shader_source(*source, selectors[slot].0, selectors[slot].1, index)?;
            body.push_str(&format!(
                "    let pica_{index}_{} = {expression};\n",
                source_names[slot]
            ));
        }
    }

    if opcode == PicaShaderOpcode::Mova {
        let source = format!("pica_{index}_a");
        if descriptor.destination_lane_enabled(0) {
            body.push_str(&format!(
                "    address_registers[0] = pica_to_i32({source}.x);\n"
            ));
        }
        if descriptor.destination_lane_enabled(1) {
            body.push_str(&format!(
                "    address_registers[1] = pica_to_i32({source}.y);\n"
            ));
        }
        return Ok((body, index + 1));
    }

    let result_expression = wgsl_expression(opcode, index)
        .ok_or(PicaShaderTranslationError::UnsupportedOpcode { index, opcode })?;
    body.push_str(&format!(
        "    let pica_{index}_result = {result_expression};\n"
    ));

    let (target, target_index) = if destination < 0x10 {
        ("outputs", destination)
    } else {
        ("temporaries", destination - 0x10)
    };
    for lane in 0..4u8 {
        if descriptor.destination_lane_enabled(lane) {
            let component = ['x', 'y', 'z', 'w'][usize::from(lane)];
            body.push_str(&format!(
                "    {target}[{target_index}].{component} = pica_{index}_result.{component};\n"
            ));
        }
    }
    Ok((body, index + 1))
}

fn lower_vertex_shader_to_wgsl(
    program: &PicaVertexShaderProgram,
    entrypoint: usize,
) -> Result<String, PicaShaderTranslationError> {
    if program.code.is_empty() && entrypoint == 0 {
        return Err(PicaShaderTranslationError::MissingEndInstruction);
    }
    if entrypoint >= program.code.len() {
        return Err(PicaShaderTranslationError::InvalidEntrypoint { entrypoint });
    }

    let mut body = String::new();
    let mut index = entrypoint;
    let mut terminated = false;

    while index < program.code.len() {
        // The PICA instruction RAM's final slot behaves as an implicit END.
        if program.code.len() == VSH_CODE_TRANSFER_WORDS && index == VSH_CODE_TRANSFER_WORDS - 1 {
            terminated = true;
            break;
        }
        let Some(word) = program.code[index] else {
            return Err(PicaShaderTranslationError::InstructionNotUploaded { index });
        };
        let opcode = PicaShaderOpcode::from_word(word)
            .ok_or(PicaShaderTranslationError::UnsupportedInstruction { index, word })?;
        if opcode == PicaShaderOpcode::End {
            terminated = true;
            break;
        }
        let (statement, next_index) =
            lower_shader_instruction(program, index, program.code.len(), &[])?;
        body.push_str(&statement);
        index = next_index;
    }

    if !terminated {
        return Err(PicaShaderTranslationError::MissingEndInstruction);
    }

    Ok(format!(
        r#"struct PicaShaderConstants {{
    values: array<vec4<f32>, 96>,
    boolean_uniforms: u32,
}};

fn pica_is_nan(value: f32) -> bool {{
    let bits = bitcast<u32>(value);
    return (bits & 0x7f800000u) == 0x7f800000u
        && (bits & 0x007fffffu) != 0u;
}}

fn pica_mul(a: f32, b: f32) -> f32 {{
    let product = a * b;
    if (pica_is_nan(product) && !pica_is_nan(a) && !pica_is_nan(b)) {{
        return 0.0;
    }}
    return product;
}}

fn pica_mul4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {{
    return vec4<f32>(
        pica_mul(a.x, b.x),
        pica_mul(a.y, b.y),
        pica_mul(a.z, b.z),
        pica_mul(a.w, b.w),
    );
}}

fn pica_max(a: f32, b: f32) -> f32 {{
    if (a > b) {{
        return a;
    }}
    return b;
}}

fn pica_min(a: f32, b: f32) -> f32 {{
    if (a < b) {{
        return a;
    }}
    return b;
}}

fn pica_to_i32(value: f32) -> i32 {{
    if (pica_is_nan(value)) {{
        return 0;
    }}
    let truncated = clamp(trunc(value), -2147483648.0, 2147483520.0);
    return i32(truncated);
}}

fn pica_read_constant(
    constants: PicaShaderConstants,
    base: i32,
    offset: i32,
) -> vec4<f32> {{
    let bounded_offset = select(0, offset, offset >= -128 && offset <= 127);
    let index = u32((base + bounded_offset) & 127);
    if (index >= 96u) {{
        return vec4<f32>(1.0);
    }}
    return constants.values[index];
}}

fn pica_compare(a: f32, b: f32, operation: u32) -> bool {{
    if (operation == 0u) {{
        return a == b;
    }}
    if (operation == 1u) {{
        return a != b;
    }}
    if (operation == 2u) {{
        return a < b;
    }}
    if (operation == 3u) {{
        return a <= b;
    }}
    if (operation == 4u) {{
        return a > b;
    }}
    if (operation == 5u) {{
        return a >= b;
    }}
    return operation == 6u || operation == 7u;
}}

fn pica_flow_condition(
    comparison_x: bool,
    comparison_y: bool,
    operation: u32,
    reference_x: bool,
    reference_y: bool,
) -> bool {{
    let x_matches = comparison_x == reference_x;
    let y_matches = comparison_y == reference_y;
    if (operation == 0u) {{
        return x_matches || y_matches;
    }}
    if (operation == 1u) {{
        return x_matches && y_matches;
    }}
    if (operation == 2u) {{
        return x_matches;
    }}
    if (operation == 3u) {{
        return y_matches;
    }}
    return false;
}}

fn pica_dot3(a: vec4<f32>, b: vec4<f32>) -> f32 {{
    return pica_mul(a.x, b.x) + pica_mul(a.y, b.y) + pica_mul(a.z, b.z);
}}

fn pica_dot4(a: vec4<f32>, b: vec4<f32>) -> f32 {{
    return pica_dot3(a, b) + pica_mul(a.w, b.w);
}}

// The host backend supplies the input registers and constant bank.
// This helper intentionally has no @vertex entry point until an output-map
// layout and host vertex-buffer contract are selected by the graphics layer.
fn pica_vertex(
    inputs: array<vec4<f32>, 16>,
    constants: PicaShaderConstants,
) -> array<vec4<f32>, 16> {{
    var temporaries: array<vec4<f32>, 16>;
    var address_registers: array<i32, 2> = array<i32, 2>(0, 0);
    var comparison_flags: array<bool, 2> = array<bool, 2>(false, false);
    var outputs: array<vec4<f32>, 16>;
{body}    return outputs;
}}
"#
    ))
}

impl Pica200 {
    /// Snapshots the uploaded vertex shader while reusing its decoded instruction stream.
    ///
    /// Code and operand descriptors invalidate the cache when written. Float,
    /// boolean and integer constants remain dynamic and are refreshed for each draw.
    pub fn vertex_shader_program(&self) -> PicaVertexShaderProgram {
        let static_program = {
            let mut cache = self.vertex_shader_program_cache.borrow_mut();
            if cache.is_none() {
                *cache = Some(PicaVertexShaderProgram::new(
                    (0..VSH_CODE_TRANSFER_WORDS)
                        .map(|index| self.vertex_shader_instruction(index))
                        .collect(),
                    (0..VSH_OPDESC_TRANSFER_WORDS)
                        .map(|index| self.vertex_shader_operand_descriptor(index))
                        .collect(),
                    vec![[0.0; 4]; VSH_FLOAT_UNIFORM_COUNT],
                ));
            }
            cache
                .as_ref()
                .expect("the vertex shader cache was initialized above")
                .clone()
        };

        let uniforms = (0..VSH_FLOAT_UNIFORM_COUNT)
            .map(|index| self.vertex_shader_uniform(index).unwrap_or([0.0; 4]))
            .collect();
        let integer_uniforms = std::array::from_fn(|index| {
            self.register(REG_VSH_INTUNIFORM_I0 + index as u16)
                .unwrap_or(0)
                .to_le_bytes()
        });

        static_program.with_runtime_state(
            uniforms,
            self.register(REG_VSH_BOOLUNIFORM).unwrap_or(0) as u16,
            integer_uniforms,
        )
    }
}

/// Source operand: a 5- or 7-bit register number and its address-index field.
#[derive(Clone, Copy)]
struct Source {
    register: u8,
    address_index: u8,
}

#[derive(Clone, Copy)]
struct CallFrame {
    return_pc: usize,
    end_pc: usize,
}

#[derive(Clone, Copy)]
struct IfFrame {
    else_pc: usize,
    resume_pc: usize,
}

#[derive(Clone, Copy)]
struct LoopFrame {
    start_pc: usize,
    end_pc: usize,
    remaining_iterations: u16,
    step: i32,
    previous_loop_counter: u8,
}

fn push_bounded<T>(stack: &mut Vec<T>, frame: T, capacity: usize) {
    if stack.len() == capacity {
        stack.remove(0);
    }
    stack.push(frame);
}

#[derive(Clone, Copy, Debug, Default)]
struct GeometryEmitState {
    vertex_id: u8,
    primitive_emit: bool,
    winding: bool,
}

struct GeometryEmitter {
    output_mask: u16,
    state: GeometryEmitState,
    vertices: [Vec<[f32; 4]>; 3],
    emitted_primitives: Vec<PicaGeometryEmittedPrimitive>,
}

impl GeometryEmitter {
    fn new(output_mask: u16) -> Self {
        Self {
            output_mask,
            state: GeometryEmitState::default(),
            vertices: [Vec::new(), Vec::new(), Vec::new()],
            emitted_primitives: Vec::new(),
        }
    }
}

struct Machine<'a> {
    program: &'a PicaVertexShaderProgram,
    inputs: &'a [[f32; 4]; SHADER_INPUT_REGISTERS],
    uniforms_override: Option<&'a [[f32; 4]]>,
    temporaries: [[f32; 4]; SHADER_TEMPORARY_REGISTERS],
    outputs: [[[f32; 4]; SHADER_OUTPUT_REGISTERS]; 2],
    output_bank: usize,
    geometry_emitter: Option<GeometryEmitter>,
    comparison_flags: [bool; 2],
    address_registers: [i32; 2],
    loop_counter: i32,
    call_stack: Vec<CallFrame>,
    if_stack: Vec<IfFrame>,
    loop_stack: Vec<LoopFrame>,
}

impl Machine<'_> {
    fn set_geometry_emit_state(
        &mut self,
        index: usize,
        decoded: DecodedShaderInstruction,
        raw_opcode: u8,
    ) -> Result<(), PicaShaderExecError> {
        let Some(emitter) = self.geometry_emitter.as_mut() else {
            return Err(PicaShaderExecError::UnsupportedGeometryInstruction {
                index,
                opcode: raw_opcode,
            });
        };
        let Some(PicaVertexShaderInstruction::Format4Emit(PicaShaderFormat4Emit {
            winding,
            primitive_emit,
            vertex_id,
            ..
        })) = decoded.instruction
        else {
            return Err(PicaShaderExecError::UnsupportedGeometryInstruction {
                index,
                opcode: raw_opcode,
            });
        };
        emitter.state = GeometryEmitState {
            vertex_id,
            primitive_emit,
            winding,
        };
        Ok(())
    }

    fn emit_geometry_vertex(&mut self, index: usize) -> Result<(), PicaShaderExecError> {
        let output_registers = self.outputs[self.output_bank];
        let Some(emitter) = self.geometry_emitter.as_mut() else {
            return Err(PicaShaderExecError::UnsupportedGeometryInstruction {
                index,
                opcode: PicaShaderOpcode::Emit as u8,
            });
        };
        let vertex_id = emitter.state.vertex_id;
        if vertex_id >= 3 {
            return Err(PicaShaderExecError::GeometryVertexIdOutOfRange { index, vertex_id });
        }
        if emitter.state.primitive_emit
            && emitter.emitted_primitives.len() >= GEOMETRY_PRIMITIVE_LIMIT
        {
            return Err(PicaShaderExecError::GeometryPrimitiveBudgetExceeded {
                budget: GEOMETRY_PRIMITIVE_LIMIT,
            });
        }

        let attributes = (0..SHADER_OUTPUT_REGISTERS)
            .filter(|register| emitter.output_mask & (1 << register) != 0)
            .map(|register| output_registers[register])
            .collect();
        emitter.vertices[usize::from(vertex_id)] = attributes;

        if emitter.state.primitive_emit {
            emitter
                .emitted_primitives
                .push(PicaGeometryEmittedPrimitive {
                    vertices: emitter.vertices.clone(),
                    winding_reversed: emitter.state.winding,
                });
        }
        self.output_bank ^= 1;
        Ok(())
    }

    fn execute(
        &mut self,
        index: usize,
        decoded: DecodedShaderInstruction,
    ) -> Result<(), PicaShaderExecError> {
        let opcode = decoded.opcode;
        if opcode == PicaShaderOpcode::Cmp {
            return self.execute_compare(index, decoded);
        }
        if decoded.opcode == PicaShaderOpcode::Mova {
            return self.execute_mova(index, decoded);
        }
        let instruction = decoded
            .instruction
            .expect("arithmetic shader opcodes have a decoded instruction format");
        let (destination, descriptor_index, sources) = operands(instruction);
        let descriptor = decoded
            .descriptor
            .ok_or(PicaShaderExecError::DescriptorNotUploaded {
                index,
                descriptor: decoded.descriptor_index.unwrap_or(descriptor_index),
            })?;

        let selectors = [
            (descriptor.source1_selector, descriptor.source1_negate),
            (descriptor.source2_selector, descriptor.source2_negate),
            (descriptor.source3_selector, descriptor.source3_negate),
        ];
        let mut values = [[0.0f32; 4]; 3];
        for (slot, source) in sources.iter().enumerate() {
            if let Some(source) = source {
                let raw = self.read_register(*source);
                values[slot] = swizzle(raw, selectors[slot].0, selectors[slot].1);
            }
        }
        let [a, b, c] = values;

        let result = match opcode {
            PicaShaderOpcode::Add => lanewise(a, b, |x, y| x + y),
            PicaShaderOpcode::Dst => [1.0, pica_mul(a[1], b[1]), a[2], b[3]],
            PicaShaderOpcode::Dsti => [1.0, pica_mul(b[1], a[1]), b[2], a[3]],
            PicaShaderOpcode::Mul => lanewise(a, b, pica_mul),
            PicaShaderOpcode::Max => lanewise(a, b, pica_max),
            PicaShaderOpcode::Min => lanewise(a, b, pica_min),
            PicaShaderOpcode::Slt | PicaShaderOpcode::Slti => {
                lanewise(a, b, |x, y| if x < y { 1.0 } else { 0.0 })
            }
            PicaShaderOpcode::Sge | PicaShaderOpcode::Sgei => {
                lanewise(a, b, |x, y| if x >= y { 1.0 } else { 0.0 })
            }
            PicaShaderOpcode::Dp3 => [dot(a, b, 3); 4],
            PicaShaderOpcode::Dp4 => [dot(a, b, 4); 4],
            PicaShaderOpcode::Dph | PicaShaderOpcode::Dphi => {
                // Homogeneous dot product: the first source's w is treated as 1.0.
                [dot([a[0], a[1], a[2], 1.0], b, 4); 4]
            }
            PicaShaderOpcode::Flr => [a[0].floor(), a[1].floor(), a[2].floor(), a[3].floor()],
            PicaShaderOpcode::Litp => {
                self.comparison_flags = [a[0] >= 0.0, a[3] >= 0.0];
                [
                    pica_max(a[0], 0.0),
                    pica_max(pica_min(a[1], 127.996_09), -127.996_09),
                    0.0,
                    pica_max(a[3], 0.0),
                ]
            }
            PicaShaderOpcode::Ex2 => [a[0].exp2(); 4],
            PicaShaderOpcode::Lg2 => [a[0].log2(); 4],
            PicaShaderOpcode::Rcp => [pica_rcp(a[0]); 4],
            PicaShaderOpcode::Rsq => [pica_rsq(a[0]); 4],
            PicaShaderOpcode::Mov => a,
            PicaShaderOpcode::Mad | PicaShaderOpcode::Madi => {
                let product = lanewise(a, b, pica_mul);
                lanewise(product, c, |x, y| x + y)
            }
            PicaShaderOpcode::Mova
            | PicaShaderOpcode::Cmp
            | PicaShaderOpcode::Break
            | PicaShaderOpcode::Nop
            | PicaShaderOpcode::End
            | PicaShaderOpcode::BreakC
            | PicaShaderOpcode::Call
            | PicaShaderOpcode::CallC
            | PicaShaderOpcode::CallU
            | PicaShaderOpcode::IfU
            | PicaShaderOpcode::IfC
            | PicaShaderOpcode::Loop
            | PicaShaderOpcode::Emit
            | PicaShaderOpcode::SetEmit
            | PicaShaderOpcode::JmpC
            | PicaShaderOpcode::JmpU => unreachable!("handled by the caller"),
        };

        let target = if destination < 0x10 {
            &mut self.outputs[self.output_bank][usize::from(destination)]
        } else {
            &mut self.temporaries[usize::from(destination - 0x10)]
        };
        for lane in 0..4u8 {
            if descriptor.destination_lane_enabled(lane) {
                target[usize::from(lane)] = result[usize::from(lane)];
            }
        }
        Ok(())
    }

    /// Reads v0-v15, r0-r15 and c0-c95. Relative indexes affect only c-registers.
    fn read_register(&self, source: Source) -> [f32; 4] {
        let register = usize::from(source.register);
        if register < 0x10 {
            return self.inputs[register];
        }
        if register < 0x20 {
            return self.temporaries[register - 0x10];
        }
        let relative_offset = match source.address_index {
            0 => 0,
            1 => self.address_registers[0],
            2 => self.address_registers[1],
            3 => self.loop_counter,
            _ => 0,
        };
        let base = (register - 0x20) as i32;
        let offset = if (-128..=127).contains(&relative_offset) {
            relative_offset
        } else {
            0
        };
        let constant_index = (base + offset) & 0x7F;
        if constant_index >= VSH_FLOAT_UNIFORM_COUNT as i32 {
            [1.0; 4]
        } else {
            self.uniforms_override
                .unwrap_or(&self.program.uniforms)
                .get(constant_index as usize)
                .copied()
                .unwrap_or([0.0; 4])
        }
    }

    fn execute_mova(
        &mut self,
        index: usize,
        decoded: DecodedShaderInstruction,
    ) -> Result<(), PicaShaderExecError> {
        let instruction = decoded
            .instruction
            .expect("MOVA predecodes as Format1Unary");
        let (destination, descriptor_index, sources) = operands(instruction);
        let descriptor = decoded
            .descriptor
            .ok_or(PicaShaderExecError::DescriptorNotUploaded {
                index,
                descriptor: decoded.descriptor_index.unwrap_or(descriptor_index),
            })?;
        let source = sources[0].expect("MOVA has one source");
        let value = swizzle(
            self.read_register(source),
            descriptor.source1_selector,
            descriptor.source1_negate,
        );
        if descriptor.destination_lane_enabled(0) {
            self.address_registers[0] = value[0] as i32;
        }
        if descriptor.destination_lane_enabled(1) {
            self.address_registers[1] = value[1] as i32;
        }
        let _ = destination;
        Ok(())
    }

    fn execute_compare(
        &mut self,
        index: usize,
        decoded_instruction: DecodedShaderInstruction,
    ) -> Result<(), PicaShaderExecError> {
        let Some(PicaVertexShaderInstruction::Format1Compare(decoded)) =
            decoded_instruction.instruction
        else {
            unreachable!("CMP predecodes as Format1Compare");
        };
        let descriptor =
            decoded_instruction
                .descriptor
                .ok_or(PicaShaderExecError::DescriptorNotUploaded {
                    index,
                    descriptor: decoded_instruction
                        .descriptor_index
                        .unwrap_or(usize::from(decoded.descriptor)),
                })?;
        let a = swizzle(
            self.read_register(Source {
                register: decoded.source1,
                address_index: decoded.source1_address_index,
            }),
            descriptor.source1_selector,
            descriptor.source1_negate,
        );
        let b = swizzle(
            self.read_register(Source {
                register: decoded.source2,
                address_index: 0,
            }),
            descriptor.source2_selector,
            descriptor.source2_negate,
        );
        self.comparison_flags = [
            compare(a[0], b[0], decoded.compare_x),
            compare(a[1], b[1], decoded.compare_y),
        ];
        Ok(())
    }

    fn absolute_target(&self, index: usize, target: u16) -> Result<usize, PicaShaderExecError> {
        let target = usize::from(target);
        if target > self.program.code.len() {
            return Err(PicaShaderExecError::InvalidControlFlowTarget { index, target });
        }
        Ok(target)
    }

    fn flow_condition(&self, operator: u8, reference_x: bool, reference_y: bool) -> bool {
        let x_matches = self.comparison_flags[0] == reference_x;
        let y_matches = self.comparison_flags[1] == reference_y;
        match operator {
            0 => x_matches || y_matches,
            1 => x_matches && y_matches,
            2 => x_matches,
            3 => y_matches,
            _ => false,
        }
    }

    fn execute_flow(
        &mut self,
        index: usize,
        decoded: DecodedShaderInstruction,
        next_pc: &mut usize,
        jump_target: &mut Option<usize>,
        break_pending: &mut bool,
    ) -> Result<(), PicaShaderExecError> {
        let opcode = decoded.opcode;
        match opcode {
            PicaShaderOpcode::BreakC
            | PicaShaderOpcode::Call
            | PicaShaderOpcode::CallC
            | PicaShaderOpcode::IfC
            | PicaShaderOpcode::JmpC => {
                let Some(PicaVertexShaderInstruction::Format2Flow(flow)) = decoded.instruction
                else {
                    unreachable!("conditional flow opcodes predecode as Format2Flow");
                };
                let condition = self.flow_condition(
                    flow.condition_operator,
                    flow.reference_x,
                    flow.reference_y,
                );
                match opcode {
                    PicaShaderOpcode::BreakC => {
                        if condition {
                            *break_pending = true;
                        }
                    }
                    PicaShaderOpcode::Call | PicaShaderOpcode::CallC => {
                        if opcode == PicaShaderOpcode::Call || condition {
                            self.call(
                                index,
                                flow.destination_offset,
                                flow.instruction_count,
                                next_pc,
                            )?;
                        }
                    }
                    PicaShaderOpcode::IfC => {
                        self.if_branch(
                            index,
                            condition,
                            flow.destination_offset,
                            flow.instruction_count,
                            next_pc,
                        )?;
                    }
                    PicaShaderOpcode::JmpC => {
                        if condition {
                            *jump_target =
                                Some(self.absolute_target(index, flow.destination_offset)?);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            PicaShaderOpcode::CallU
            | PicaShaderOpcode::IfU
            | PicaShaderOpcode::Loop
            | PicaShaderOpcode::JmpU => {
                let Some(PicaVertexShaderInstruction::Format3BooleanFlow(flow)) =
                    decoded.instruction
                else {
                    unreachable!("boolean flow opcodes predecode as Format3BooleanFlow");
                };
                let constant_id = usize::from(flow.constant_id);
                match opcode {
                    PicaShaderOpcode::CallU => {
                        let condition = self.boolean_condition(index, constant_id)?;
                        if condition {
                            self.call(
                                index,
                                flow.destination_offset,
                                flow.instruction_count,
                                next_pc,
                            )?;
                        }
                    }
                    PicaShaderOpcode::IfU => {
                        let condition = self.boolean_condition(index, constant_id)?;
                        self.if_branch(
                            index,
                            condition,
                            flow.destination_offset,
                            flow.instruction_count,
                            next_pc,
                        )?;
                    }
                    PicaShaderOpcode::Loop => {
                        let integer = self.program.integer_uniform(constant_id).ok_or(
                            PicaShaderExecError::InvalidFlowConstant {
                                index,
                                constant: constant_id,
                                integer: true,
                            },
                        )?;
                        self.start_loop(index, flow.destination_offset, integer, next_pc)?;
                    }
                    PicaShaderOpcode::JmpU => {
                        let mut condition = self.boolean_condition(index, constant_id)?;
                        if flow.instruction_count & 1 != 0 {
                            condition = !condition;
                        }
                        if condition {
                            *jump_target =
                                Some(self.absolute_target(index, flow.destination_offset)?);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => unreachable!("only flow-control opcodes are dispatched here"),
        }
        Ok(())
    }

    fn boolean_condition(
        &self,
        index: usize,
        constant_id: usize,
    ) -> Result<bool, PicaShaderExecError> {
        self.program
            .boolean_uniform(constant_id)
            .ok_or(PicaShaderExecError::InvalidFlowConstant {
                index,
                constant: constant_id,
                integer: false,
            })
    }

    fn call(
        &mut self,
        index: usize,
        destination: u16,
        instruction_count: u8,
        next_pc: &mut usize,
    ) -> Result<(), PicaShaderExecError> {
        let target = self.absolute_target(index, destination)?;
        let end_pc = target.checked_add(usize::from(instruction_count)).ok_or(
            PicaShaderExecError::InvalidControlFlowTarget {
                index,
                target: usize::MAX,
            },
        )?;
        if end_pc > self.program.code.len() {
            return Err(PicaShaderExecError::InvalidControlFlowTarget {
                index,
                target: end_pc,
            });
        }

        push_bounded(
            &mut self.call_stack,
            CallFrame {
                return_pc: *next_pc,
                end_pc,
            },
            CALL_STACK_LIMIT,
        );
        *next_pc = target;
        Ok(())
    }

    fn if_branch(
        &mut self,
        index: usize,
        condition: bool,
        destination: u16,
        instruction_count: u8,
        next_pc: &mut usize,
    ) -> Result<(), PicaShaderExecError> {
        let else_pc = self.absolute_target(index, destination)?;
        let resume_pc = else_pc.checked_add(usize::from(instruction_count)).ok_or(
            PicaShaderExecError::InvalidControlFlowTarget {
                index,
                target: usize::MAX,
            },
        )?;
        if resume_pc > self.program.code.len() {
            return Err(PicaShaderExecError::InvalidControlFlowTarget {
                index,
                target: resume_pc,
            });
        }

        if condition {
            // The reference interpreter pushes an IF frame even when the
            // encoded body length is zero; the frame closes at its boundary
            // during the common post-instruction stack-resolution step.
            push_bounded(
                &mut self.if_stack,
                IfFrame { else_pc, resume_pc },
                IF_STACK_LIMIT,
            );
        } else {
            *next_pc = else_pc;
        }
        Ok(())
    }

    fn start_loop(
        &mut self,
        index: usize,
        destination: u16,
        integer: [u8; 4],
        next_pc: &mut usize,
    ) -> Result<(), PicaShaderExecError> {
        let end_instruction = self.absolute_target(index, destination)?;
        let end_pc = end_instruction.checked_add(1).ok_or(
            PicaShaderExecError::InvalidControlFlowTarget {
                index,
                target: usize::MAX,
            },
        )?;
        if end_instruction < *next_pc || end_instruction >= self.program.code.len() {
            return Err(PicaShaderExecError::InvalidControlFlowTarget {
                index,
                target: end_instruction,
            });
        }

        let previous_loop_counter = self.loop_counter as u8;
        self.loop_counter = i32::from(integer[1]);
        push_bounded(
            &mut self.loop_stack,
            LoopFrame {
                start_pc: *next_pc,
                end_pc,
                remaining_iterations: u16::from(integer[0]) + 1,
                step: i32::from(integer[2]),
                previous_loop_counter,
            },
            LOOP_STACK_LIMIT,
        );
        Ok(())
    }

    /// Resolves the three independent PICA flow stacks after the instruction.
    ///
    /// Azahar compares CALL, IF and LOOP boundaries with the original
    /// fall-through PC. Their resulting PC priority is LOOP, then IF, then
    /// CALL, then JMP. BREAK is a deferred LOOP-stack signal: CALL/IF scopes
    /// that also end at this instruction are resolved before the loop exits.
    fn resolve_control_flow(
        &mut self,
        instruction_next_pc: usize,
        next_pc: &mut usize,
        jump_target: Option<usize>,
        break_pending: bool,
    ) {
        // CALL may unwind multiple nested scopes that share an end address.
        // The PICA interpreter has a hardware quirk on the fourth pop: the
        // frame is removed, but its return address is not applied.
        let mut call_pc = instruction_next_pc;
        let mut call_updated = false;
        for pop_index in 0..CALL_STACK_LIMIT {
            let Some(frame) = self.call_stack.last().copied() else {
                break;
            };
            if frame.end_pc != call_pc {
                break;
            }
            self.call_stack.pop();
            if pop_index < CALL_STACK_LIMIT - 1 {
                call_pc = frame.return_pc;
                call_updated = true;
            }
        }

        // IF boundaries are checked against the instruction's original
        // fall-through PC, not the return address produced by CALL unwinding.
        let mut if_pc = instruction_next_pc;
        let mut if_updated = false;
        if self
            .if_stack
            .last()
            .is_some_and(|frame| frame.else_pc == instruction_next_pc)
        {
            if let Some(frame) = self.if_stack.pop() {
                if_pc = frame.resume_pc;
                if_updated = true;
            }
        }

        let mut loop_pc = instruction_next_pc;
        let mut loop_updated = false;
        if let Some(frame) = self.loop_stack.last().copied() {
            if frame.end_pc == instruction_next_pc || break_pending {
                self.loop_counter = self.loop_counter.wrapping_add(frame.step);
                if !break_pending && frame.remaining_iterations > 1 {
                    if let Some(active) = self.loop_stack.last_mut() {
                        active.remaining_iterations -= 1;
                    }
                    loop_pc = frame.start_pc;
                } else {
                    self.loop_stack.pop();
                    // Nested loops restore the enclosing loop's aL value.
                    // The outermost loop leaves its final updated value.
                    if !self.loop_stack.is_empty() {
                        self.loop_counter = i32::from(frame.previous_loop_counter);
                    }
                    loop_pc = frame.end_pc;
                }
                loop_updated = true;
            }
        }

        if loop_updated {
            *next_pc = loop_pc;
        } else if if_updated {
            *next_pc = if_pc;
        } else if call_updated {
            *next_pc = call_pc;
        } else if let Some(target) = jump_target {
            *next_pc = target;
        }
    }
}

/// Extracts destination, descriptor index and up to three sources.
fn operands(instruction: PicaVertexShaderInstruction) -> (u8, usize, [Option<Source>; 3]) {
    let plain = |register: u8| Source {
        register,
        address_index: 0,
    };
    match instruction {
        PicaVertexShaderInstruction::Format1(value) => (
            value.destination,
            usize::from(value.descriptor),
            [
                Some(Source {
                    register: value.source1,
                    address_index: value.source1_address_index,
                }),
                Some(plain(value.source2)),
                None,
            ],
        ),
        PicaVertexShaderInstruction::Format1Unary(value) => (
            value.destination,
            usize::from(value.descriptor),
            [
                Some(Source {
                    register: value.source1,
                    address_index: value.source1_address_index,
                }),
                None,
                None,
            ],
        ),
        PicaVertexShaderInstruction::Format1Inverted(value) => (
            value.destination,
            usize::from(value.descriptor),
            [
                Some(plain(value.source1)),
                Some(Source {
                    register: value.source2,
                    address_index: value.source2_address_index,
                }),
                None,
            ],
        ),
        PicaVertexShaderInstruction::Format5MultiplyAdd(value) => (
            value.destination,
            usize::from(value.descriptor),
            [
                Some(plain(value.source1)),
                Some(Source {
                    register: value.source2,
                    address_index: value.source2_address_index,
                }),
                Some(plain(value.source3)),
            ],
        ),
        PicaVertexShaderInstruction::Format5InvertedMultiplyAdd(value) => (
            value.destination,
            usize::from(value.descriptor),
            [
                Some(plain(value.source1)),
                Some(plain(value.source2)),
                Some(Source {
                    register: value.source3,
                    address_index: value.source3_address_index,
                }),
            ],
        ),
        PicaVertexShaderInstruction::Format1Compare(_)
        | PicaVertexShaderInstruction::Format2Flow(_)
        | PicaVertexShaderInstruction::Format3BooleanFlow(_)
        | PicaVertexShaderInstruction::Format4Emit(_) => {
            unreachable!("opcode table never selects these formats")
        }
    }
}

/// Applies a source swizzle (x lane in selector bits 6..7) and optional negation.
fn swizzle(value: [f32; 4], selector: u8, negate: bool) -> [f32; 4] {
    let mut result = [0.0f32; 4];
    for lane in 0..4u8 {
        let component =
            PicaShaderOperandDescriptor::source_component(selector, lane).expect("lane is in 0..4");
        let component_value = value[usize::from(component)];
        result[usize::from(lane)] = if negate {
            -component_value
        } else {
            component_value
        };
    }
    result
}

fn lanewise(a: [f32; 4], b: [f32; 4], operation: impl Fn(f32, f32) -> f32) -> [f32; 4] {
    [
        operation(a[0], b[0]),
        operation(a[1], b[1]),
        operation(a[2], b[2]),
        operation(a[3], b[3]),
    ]
}

/// PICA multiplication, matching the float24 wrapper used by Azahar.
///
/// The software reference keeps arithmetic intermediates in f32. Its
/// multiplication special case maps infinity-times-zero to zero while
/// preserving NaN operands and signed zero.
fn pica_mul(a: f32, b: f32) -> f32 {
    let product = a * b;
    if product.is_nan() && !a.is_nan() && !b.is_nan() {
        0.0
    } else {
        product
    }
}

/// PICA MAX returns its second operand when the values compare equal or the
/// first operand is NaN.
fn pica_max(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

/// PICA MIN returns its second operand when the values compare equal or the
/// first operand is NaN.
fn pica_min(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// Reciprocal using the f32 intermediate behaviour of the reference interpreter.
fn pica_rcp(value: f32) -> f32 {
    1.0 / value
}

/// Reciprocal square root using the f32 intermediate behaviour of the
/// reference interpreter.
fn pica_rsq(value: f32) -> f32 {
    1.0 / value.sqrt()
}

fn dot(a: [f32; 4], b: [f32; 4], lanes: usize) -> f32 {
    (0..lanes).fold(0.0, |sum, lane| sum + pica_mul(a[lane], b[lane]))
}

fn compare(a: f32, b: f32, operation: u8) -> bool {
    match operation {
        0 => a == b,
        1 => a != b,
        2 => a < b,
        3 => a <= b,
        4 => a > b,
        5 => a >= b,
        6 | 7 => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{
        REG_GSH_CODETRANSFER_DATA0, REG_GSH_CODETRANSFER_INDEX, REG_GSH_FLOATUNIFORM_DATA0,
        REG_GSH_FLOATUNIFORM_INDEX, REG_USE_GEOMETRY_SHADER, REG_VSH_CODETRANSFER_DATA0,
        REG_VSH_CODETRANSFER_INDEX, REG_VSH_FLOATUNIFORM_DATA0, REG_VSH_FLOATUNIFORM_INDEX,
        REG_VSH_OPDESCS_DATA0, REG_VSH_OPDESCS_INDEX,
    };

    // Register numbers used by the hand-assembled test programs.
    const V0: u32 = 0x00;
    const V1: u32 = 0x01;
    const R0: u32 = 0x10;
    const C0: u32 = 0x20;
    const O0: u32 = 0x00;
    const O1: u32 = 0x01;
    const O2: u32 = 0x02;
    const R0_DEST: u32 = 0x10;

    const IDENTITY: u32 = 0x1B; // x, y, z, w
    const REVERSE: u32 = 0xE4; // w, z, y, x
    const END: u32 = 0x22 << 26;
    const NOP: u32 = 0x21 << 26;

    /// Operand descriptor: mask bit 3 = x ... bit 0 = w, per-source negate/swizzle.
    fn descriptor(mask: u32, sources: [(bool, u32); 3]) -> u32 {
        mask | (u32::from(sources[0].0) << 4)
            | (sources[0].1 << 5)
            | (u32::from(sources[1].0) << 13)
            | (sources[1].1 << 14)
            | (u32::from(sources[2].0) << 22)
            | (sources[2].1 << 23)
    }

    fn plain_descriptor(mask: u32) -> u32 {
        descriptor(
            mask,
            [(false, IDENTITY), (false, IDENTITY), (false, IDENTITY)],
        )
    }

    fn format1(opcode: u32, destination: u32, source1: u32, source2: u32) -> u32 {
        (opcode << 26) | (destination << 21) | (source1 << 12) | (source2 << 7)
    }

    fn format1_unary(opcode: u32, destination: u32, source1: u32) -> u32 {
        (opcode << 26) | (destination << 21) | (source1 << 12)
    }

    fn format1_inverted(opcode: u32, destination: u32, source1: u32, source2: u32) -> u32 {
        (opcode << 26) | (destination << 21) | (source1 << 14) | (source2 << 7)
    }

    fn mad(destination: u32, source1: u32, source2: u32, source3: u32) -> u32 {
        (7 << 29) | (destination << 24) | (source1 << 17) | (source2 << 10) | (source3 << 5)
    }

    fn mad_inverted(destination: u32, source1: u32, source2: u32, source3: u32) -> u32 {
        (6 << 29) | (destination << 24) | (source1 << 17) | (source2 << 12) | (source3 << 5)
    }

    fn format1_compare(source1: u32, source2: u32, compare_x: u32, compare_y: u32) -> u32 {
        (0x17 << 27) | (compare_x << 24) | (compare_y << 21) | (source1 << 12) | (source2 << 7)
    }

    fn format2(
        opcode: u32,
        instruction_count: u32,
        destination_offset: u32,
        condition_operator: u32,
        reference_x: bool,
        reference_y: bool,
    ) -> u32 {
        (opcode << 26)
            | (u32::from(reference_x) << 25)
            | (u32::from(reference_y) << 24)
            | (condition_operator << 22)
            | (destination_offset << 10)
            | instruction_count
    }

    fn format3(
        opcode: u32,
        instruction_count: u32,
        destination_offset: u32,
        constant_id: u32,
    ) -> u32 {
        (opcode << 26) | (constant_id << 22) | (destination_offset << 10) | instruction_count
    }

    fn inputs(v0: [f32; 4], v1: [f32; 4]) -> [[f32; 4]; SHADER_INPUT_REGISTERS] {
        let mut registers = [[0.0; 4]; SHADER_INPUT_REGISTERS];
        registers[0] = v0;
        registers[1] = v1;
        registers
    }

    /// Runs one instruction followed by END; returns o0.
    fn run_one(word: u32, descriptor_word: u32, v0: [f32; 4], v1: [f32; 4]) -> [f32; 4] {
        let program =
            PicaVertexShaderProgram::from_words(&[word, END], &[descriptor_word], &[[0.0; 4]; 96]);
        program.run(0, &inputs(v0, v1)).unwrap().outputs[0]
    }

    fn set_emit(vertex_id: u32, primitive_emit: bool, winding: bool) -> u32 {
        (0x2B << 26)
            | (u32::from(winding) << 22)
            | (u32::from(primitive_emit) << 23)
            | (vertex_id << 24)
    }

    fn point_geometry_config(input_attribute_count: u8) -> PicaGeometryShaderConfig {
        PicaGeometryShaderConfig {
            input_attribute_count,
            input_to_uniform_raw: 0,
            shader_mode_raw: 0x08,
            entry_point: 0,
            input_attribute_register_map_low: 0x10,
            input_attribute_register_map_high: 0,
            output_register_mask: 1,
            program_upload_complete: true,
        }
    }

    #[test]
    fn wgsl_lowering_respects_nonzero_vertex_shader_entrypoints() {
        const END: u32 = 0x22 << 26;
        const MOV_O0_V0: u32 = 0x13 << 26;
        const FULL_IDENTITY_DESCRIPTOR: u32 =
            0b1111 | (0x1B << 5) | (0x1B << 14) | (0x1B << 23);
        let program = PicaVertexShaderProgram::from_words(
            &[END, MOV_O0_V0, END],
            &[FULL_IDENTITY_DESCRIPTOR],
            &[],
        );

        let entry_zero = program.to_wgsl_at_entrypoint(0).unwrap();
        let entry_one = program.to_wgsl_at_entrypoint(1).unwrap();
        assert_ne!(entry_zero, entry_one);
        assert!(!entry_zero.contains("pica_1_a"));
        assert!(entry_one.contains("pica_1_a"));
        assert_eq!(
            program.to_wgsl_at_entrypoint(3),
            Err(PicaShaderTranslationError::InvalidEntrypoint { entrypoint: 3 })
        );
        let empty_program = PicaVertexShaderProgram::from_words(&[], &[], &[]);
        assert_eq!(
            empty_program.to_wgsl(),
            Err(PicaShaderTranslationError::MissingEndInstruction)
        );
    }

    #[test]
    fn geometry_shader_emits_three_vertices_and_preserves_the_two_output_banks() {
        let code = [
            format1_unary(0x13, O0, V0),
            set_emit(0, false, false),
            0x2A << 26,
            format1_unary(0x13, O0, V1),
            set_emit(1, false, false),
            0x2A << 26,
            set_emit(2, true, true),
            0x2A << 26,
            format1_unary(0x13, O0, V1),
            set_emit(0, true, true),
            0x2A << 26,
            END,
        ];
        let program = PicaGeometryShaderProgram::from_words(
            &code,
            &[plain_descriptor(0b1111)],
            &[],
            point_geometry_config(2),
        );
        let first = [1.0, 2.0, 3.0, 4.0];
        let second = [5.0, 6.0, 7.0, 8.0];
        let output = program.run(&[first, second]).unwrap();

        assert_eq!(output.emitted_primitives.len(), 2);
        let primitive = &output.emitted_primitives[0];
        assert_eq!(primitive.vertices[0], vec![first]);
        assert_eq!(primitive.vertices[1], vec![second]);
        // The PICA geometry unit alternates two output banks: the third emit
        // sees the first bank's unchanged value, not the second bank's value.
        assert_eq!(primitive.vertices[2], vec![first]);
        assert!(primitive.winding_reversed);

        // The PICA emitter keeps its three-slot buffer between primitive
        // callbacks. Updating only slot 0 leaves slots 1 and 2 intact.
        let reused = &output.emitted_primitives[1];
        assert_eq!(reused.vertices[0], vec![second]);
        assert_eq!(reused.vertices[1], vec![second]);
        assert_eq!(reused.vertices[2], vec![first]);
        assert!(reused.winding_reversed);
        assert_eq!(output.executed_instructions, code.len());
    }

    #[test]
    fn geometry_shader_program_executes_the_real_register_upload_snapshot() {
        use crate::gpu::{
            REG_GS_UNIT_EXCLUSIVE_CONFIGURATION, REG_GSH_ATTRIBUTES_PERMUTATION_LOW,
            REG_GSH_CODETRANSFER_DATA0, REG_GSH_CODETRANSFER_END, REG_GSH_CODETRANSFER_INDEX,
            REG_GSH_ENTRYPOINT, REG_GSH_INPUTBUFFER_CONFIG, REG_GSH_OPDESCS_DATA0,
            REG_GSH_OPDESCS_INDEX, REG_GSH_OUTMAP_MASK,
        };

        let mut gpu = Pica200::new();
        gpu.write_register(REG_GS_UNIT_EXCLUSIVE_CONFIGURATION, 1)
            .unwrap();
        gpu.write_register(REG_GSH_INPUTBUFFER_CONFIG, 2 | (0x08 << 24))
            .unwrap();
        gpu.write_register(REG_GSH_ENTRYPOINT, 0).unwrap();
        gpu.write_register(REG_GSH_ATTRIBUTES_PERMUTATION_LOW, 0x210)
            .unwrap();
        gpu.write_register(REG_GSH_OUTMAP_MASK, 1).unwrap();

        let code = [
            format1_unary(0x13, O0, V0),
            set_emit(0, false, false),
            0x2A << 26,
            format1_unary(0x13, O0, V1),
            set_emit(1, false, false),
            0x2A << 26,
            format1_unary(0x13, O0, 0x02),
            set_emit(2, true, true),
            0x2A << 26,
            END,
        ];
        gpu.write_register(REG_GSH_CODETRANSFER_INDEX, 0).unwrap();
        for word in code {
            gpu.write_register(REG_GSH_CODETRANSFER_DATA0, word)
                .unwrap();
        }
        gpu.write_register(REG_GSH_OPDESCS_INDEX, 0).unwrap();
        gpu.write_register(REG_GSH_OPDESCS_DATA0, plain_descriptor(0b1111))
            .unwrap();
        gpu.write_register(REG_GSH_CODETRANSFER_END, 1).unwrap();

        let program = gpu.geometry_shader_program();
        let first = [1.0, 2.0, 3.0, 4.0];
        let second = [5.0, 6.0, 7.0, 8.0];
        let third = [9.0, 10.0, 11.0, 12.0];
        let output = program.run(&[first, second, third]).unwrap();

        assert_eq!(output.emitted_primitives.len(), 1);
        assert_eq!(
            output.emitted_primitives[0].vertices,
            [vec![first], vec![second], vec![third]]
        );
        assert!(output.emitted_primitives[0].winding_reversed);
        assert_eq!(output.executed_instructions, code.len());
    }

    #[test]
    fn geometry_shader_reads_fixed_input_attributes_from_dynamic_uniform_bank() {
        let code = [
            format1_unary(0x13, O0, C0 + 4),
            set_emit(0, false, false),
            0x2A << 26,
            format1_unary(0x13, O0, C0 + 5),
            set_emit(1, false, false),
            0x2A << 26,
            format1_unary(0x13, O0, C0 + 6),
            set_emit(2, true, false),
            0x2A << 26,
            END,
        ];
        let config = PicaGeometryShaderConfig {
            input_attribute_count: 1,
            input_to_uniform_raw: 1,
            shader_mode_raw: 0x08,
            entry_point: 0,
            input_attribute_register_map_low: 0,
            input_attribute_register_map_high: 0,
            output_register_mask: 1,
            program_upload_complete: true,
        };
        let program = PicaGeometryShaderProgram::from_words(
            &code,
            &[plain_descriptor(0b1111)],
            &[[0.0; 4]; GSH_FLOAT_UNIFORM_COUNT],
            config,
        );
        let first = [1.0, 2.0, 3.0, 4.0];
        let second = [5.0, 6.0, 7.0, 8.0];
        let third = [9.0, 10.0, 11.0, 12.0];
        let mut uniforms = [[0.0; 4]; GSH_FLOAT_UNIFORM_COUNT];
        uniforms[4] = first;
        uniforms[5] = second;
        uniforms[6] = third;

        let output = program.run_with_uniforms(&uniforms).unwrap();
        assert_eq!(output.emitted_primitives.len(), 1);
        assert_eq!(
            output.emitted_primitives[0].vertices,
            [vec![first], vec![second], vec![third]]
        );
        assert_eq!(
            program.run_with_uniforms(&uniforms[..GSH_FLOAT_UNIFORM_COUNT - 1]),
            Err(PicaShaderExecError::GeometryUniformCountMismatch {
                expected: GSH_FLOAT_UNIFORM_COUNT,
                actual: GSH_FLOAT_UNIFORM_COUNT - 1,
            })
        );
    }

    #[test]
    fn geometry_shader_rejects_invalid_emit_slots_and_non_point_inputs() {
        let invalid_slot = PicaGeometryShaderProgram::from_words(
            &[set_emit(3, true, false), 0x2A << 26, END],
            &[],
            &[],
            point_geometry_config(1),
        );
        assert_eq!(
            invalid_slot.run(&[[0.0; 4]]),
            Err(PicaShaderExecError::GeometryVertexIdOutOfRange {
                index: 1,
                vertex_id: 3,
            })
        );

        let mut unsupported = point_geometry_config(1);
        unsupported.input_to_uniform_raw = 1;
        let program = PicaGeometryShaderProgram::from_words(&[END], &[], &[], unsupported);
        assert_eq!(
            program.run(&[[0.0; 4]]),
            Err(PicaShaderExecError::UnsupportedGeometryInputMode {
                input_to_uniform: 1,
            })
        );

        let mut not_ready = point_geometry_config(1);
        not_ready.program_upload_complete = false;
        let program = PicaGeometryShaderProgram::from_words(&[END], &[], &[], not_ready);
        assert_eq!(
            program.run(&[[0.0; 4]]),
            Err(PicaShaderExecError::GeometryShaderProgramNotReady)
        );
    }

    #[test]
    fn geometry_shader_input_attribute_permutation_routes_registers() {
        let code = [
            format1_unary(0x13, O0, V1),
            set_emit(0, true, false),
            0x2A << 26,
            END,
        ];
        let mut config = point_geometry_config(2);
        config.input_attribute_register_map_low = 0x10;
        let program =
            PicaGeometryShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[], config);
        let first = [1.0, 2.0, 3.0, 4.0];
        let second = [8.0, 7.0, 6.0, 5.0];
        let output = program.run(&[first, second]).unwrap();
        assert_eq!(output.emitted_primitives[0].vertices[0], vec![second]);
    }

    #[test]
    fn add_sums_lanes_and_mask_preserves_disabled_lanes() {
        // Full mask first.
        let all = run_one(
            format1(0x00, O0, V0, V1),
            plain_descriptor(0b1111),
            [1.0, 2.0, 3.0, 4.0],
            [10.0, 20.0, 30.0, 40.0],
        );
        assert_eq!(all, [11.0, 22.0, 33.0, 44.0]);

        // Only x and w written; y and z stay at the initial zero of o0.
        let masked = run_one(
            format1(0x00, O0, V0, V1),
            plain_descriptor(0b1001),
            [1.0, 2.0, 3.0, 4.0],
            [10.0, 20.0, 30.0, 40.0],
        );
        assert_eq!(masked, [11.0, 0.0, 0.0, 44.0]);
    }

    #[test]
    fn mov_applies_swizzle_then_negation() {
        let word = format1_unary(0x13, O0, V0);
        let reversed_negated = descriptor(
            0b1111,
            [(true, REVERSE), (false, IDENTITY), (false, IDENTITY)],
        );
        assert_eq!(
            run_one(word, reversed_negated, [1.0, 2.0, 3.0, 4.0], [0.0; 4]),
            [-4.0, -3.0, -2.0, -1.0]
        );
    }

    #[test]
    fn mul_treats_zero_as_absorbing_even_against_infinity_and_nan() {
        let result = run_one(
            format1(0x08, O0, V0, V1),
            plain_descriptor(0b1111),
            [0.0, 2.0, f32::INFINITY, 3.0],
            [f32::INFINITY, 0.5, 0.0, f32::NAN],
        );
        assert_eq!(result[0], 0.0);
        assert_eq!(result[1], 1.0);
        assert_eq!(result[2], 0.0);
        assert!(result[3].is_nan());
    }

    #[test]
    fn dot_products_broadcast_to_every_enabled_lane() {
        let a = [1.0, 2.0, 3.0, 4.0];
        let b = [5.0, 6.0, 7.0, 8.0];
        let mask = plain_descriptor(0b1111);
        assert_eq!(run_one(format1(0x01, O0, V0, V1), mask, a, b), [38.0; 4]);
        assert_eq!(run_one(format1(0x02, O0, V0, V1), mask, a, b), [70.0; 4]);
        // DPH: a.w is replaced by 1.0, so 5 + 12 + 21 + 8 = 46.
        assert_eq!(run_one(format1(0x03, O0, V0, V1), mask, a, b), [46.0; 4]);
        // DPHI uses the inverted field layout but the same operation.
        assert_eq!(
            run_one(format1_inverted(0x18, O0, V0, V1), mask, a, b),
            [46.0; 4]
        );
    }

    #[test]
    fn set_on_less_than_and_greater_equal_produce_one_or_zero() {
        let a = [1.0, 5.0, 3.0, f32::NAN];
        let b = [2.0, 5.0, 1.0, 0.0];
        let mask = plain_descriptor(0b1111);
        assert_eq!(
            run_one(format1(0x0A, O0, V0, V1), mask, a, b),
            [1.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(
            run_one(format1(0x09, O0, V0, V1), mask, a, b),
            [0.0, 1.0, 1.0, 0.0]
        );
        assert_eq!(
            run_one(format1_inverted(0x1B, O0, V0, V1), mask, a, b),
            [1.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(
            run_one(format1_inverted(0x1A, O0, V0, V1), mask, a, b),
            [0.0, 1.0, 1.0, 0.0]
        );
    }

    #[test]
    fn max_min_and_floor_work_per_lane() {
        let a = [1.0, 5.0, -3.0, 2.0];
        let b = [2.0, 4.0, -4.0, 2.0];
        let mask = plain_descriptor(0b1111);
        assert_eq!(
            run_one(format1(0x0C, O0, V0, V1), mask, a, b),
            [2.0, 5.0, -3.0, 2.0]
        );
        assert_eq!(
            run_one(format1(0x0D, O0, V0, V1), mask, a, b),
            [1.0, 4.0, -4.0, 2.0]
        );
        assert_eq!(
            run_one(
                format1_unary(0x0B, O0, V0),
                mask,
                [1.5, -1.5, 2.0, 0.25],
                [0.0; 4]
            ),
            [1.0, -2.0, 2.0, 0.0]
        );
    }

    #[test]
    fn reciprocal_and_inverse_square_root_use_the_first_swizzled_lane() {
        let mask = plain_descriptor(0b1111);
        assert_eq!(
            run_one(
                format1_unary(0x0E, O0, V0),
                mask,
                [4.0, 9.0, 9.0, 9.0],
                [0.0; 4]
            ),
            [0.25; 4]
        );
        assert_eq!(
            run_one(
                format1_unary(0x0F, O0, V0),
                mask,
                [16.0, 9.0, 9.0, 9.0],
                [0.0; 4]
            ),
            [0.25; 4]
        );
        // Broadcasting y into the x slot of the swizzle picks the y value.
        let pick_y = descriptor(
            0b1111,
            [(false, 0x55), (false, IDENTITY), (false, IDENTITY)],
        );
        assert_eq!(
            run_one(
                format1_unary(0x0E, O0, V0),
                pick_y,
                [9.0, 2.0, 9.0, 9.0],
                [0.0; 4]
            ),
            [0.5; 4]
        );
        assert!(
            run_one(
                format1_unary(0x0E, O0, V0),
                mask,
                [0.0, 0.0, 0.0, 0.0],
                [0.0; 4]
            )[0]
            .is_infinite()
        );
    }

    #[test]
    fn ex2_and_lg2_broadcast_the_first_swizzled_source_lane() {
        let mask = plain_descriptor(0b1111);
        assert_eq!(
            run_one(
                format1_unary(0x05, O0, V0),
                mask,
                [3.0, 0.0, 0.0, 0.0],
                [0.0; 4]
            ),
            [8.0; 4]
        );
        assert_eq!(
            run_one(
                format1_unary(0x05, O0, V0),
                mask,
                [-2.0, 0.0, 0.0, 0.0],
                [0.0; 4]
            ),
            [0.25; 4]
        );
        assert_eq!(
            run_one(
                format1_unary(0x06, O0, V0),
                mask,
                [8.0, 0.0, 0.0, 0.0],
                [0.0; 4]
            ),
            [3.0; 4]
        );

        let pick_y = descriptor(
            0b1111,
            [(false, 0x55), (false, IDENTITY), (false, IDENTITY)],
        );
        assert_eq!(
            run_one(
                format1_unary(0x06, O0, V0),
                pick_y,
                [9.0, 2.0, 9.0, 9.0],
                [0.0; 4]
            ),
            [1.0; 4]
        );
    }

    #[test]
    fn ex2_and_lg2_respect_destination_masks_and_ieee_domain_results() {
        let only_y_and_w = plain_descriptor(0b0101);
        let ex2 = run_one(
            format1_unary(0x05, O0, V0),
            only_y_and_w,
            [2.0, 0.0, 0.0, 0.0],
            [0.0; 4],
        );
        assert_eq!(ex2, [0.0, 4.0, 0.0, 4.0]);

        let log_zero = run_one(
            format1_unary(0x06, O0, V0),
            plain_descriptor(0b1111),
            [0.0, 0.0, 0.0, 0.0],
            [0.0; 4],
        );
        assert!(
            log_zero
                .iter()
                .all(|value| value.is_infinite() && value.is_sign_negative())
        );

        let log_negative = run_one(
            format1_unary(0x06, O0, V0),
            plain_descriptor(0b1111),
            [-1.0, 0.0, 0.0, 0.0],
            [0.0; 4],
        );
        assert!(log_negative.iter().all(|value| value.is_nan()));
    }

    #[test]
    fn multiply_add_forms_read_constants_through_their_wide_source_field() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[0] = [2.0, 2.0, 2.0, 2.0];
        let program = PicaVertexShaderProgram::from_words(
            &[
                // o0 = v0 * c0 + v1 (MAD: second source may be a constant)
                mad(O0, V0, C0, V1),
                // o1 = v0 * v1 + c0 (MADI: third source may be a constant)
                mad_inverted(O1, V0, V1, C0),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        );
        let result = program
            .run(0, &inputs([1.0, 2.0, 3.0, 4.0], [10.0, 10.0, 10.0, 10.0]))
            .unwrap();
        assert_eq!(result.outputs[0], [12.0, 14.0, 16.0, 18.0]);
        assert_eq!(result.outputs[1], [12.0, 22.0, 32.0, 42.0]);
        assert_eq!(result.executed_instructions, 3);
    }

    #[test]
    fn temporaries_carry_results_between_instructions() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format1(0x00, R0_DEST, V0, V1), // r0 = v0 + v1
                format1_unary(0x13, O0, R0),    // o0 = r0
                NOP,
                format1(0x08, O1, R0, R0), // o1 = r0 * r0
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program
            .run(0, &inputs([1.0, 2.0, 3.0, 4.0], [1.0, 1.0, 1.0, 1.0]))
            .unwrap();
        assert_eq!(result.outputs[0], [2.0, 3.0, 4.0, 5.0]);
        assert_eq!(result.outputs[1], [4.0, 9.0, 16.0, 25.0]);
        assert_eq!(result.executed_instructions, 5);
    }

    #[test]
    fn execution_can_start_at_a_nonzero_entry_point() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format1_unary(0x13, O0, V0),
                END,
                format1_unary(0x13, O0, V1),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let input = inputs([1.0; 4], [7.0; 4]);
        assert_eq!(program.run(0, &input).unwrap().outputs[0], [1.0; 4]);
        assert_eq!(program.run(2, &input).unwrap().outputs[0], [7.0; 4]);
    }

    #[test]
    fn unsupported_and_incomplete_programs_report_precise_errors() {
        let descriptors = [plain_descriptor(0b1111)];
        let input = inputs([0.0; 4], [0.0; 4]);

        // Reserved opcode values must still report an unsupported instruction.
        let reserved = 0x10u32 << 26;
        let program = PicaVertexShaderProgram::from_words(&[reserved, END], &descriptors, &[]);
        assert_eq!(
            program.run(0, &input),
            Err(PicaShaderExecError::UnsupportedOpcode {
                index: 0,
                word: reserved
            })
        );

        // No END: execution runs off the end of the uploaded code.
        let program =
            PicaVertexShaderProgram::from_words(&[format1_unary(0x13, O0, V0)], &descriptors, &[]);
        assert_eq!(
            program.run(0, &input),
            Err(PicaShaderExecError::InstructionNotUploaded { index: 1 })
        );

        // Descriptor 5 was never uploaded.
        let word = format1_unary(0x13, O0, V0) | 5;
        let program = PicaVertexShaderProgram::from_words(&[word, END], &descriptors, &[]);
        assert_eq!(
            program.run(0, &input),
            Err(PicaShaderExecError::DescriptorNotUploaded {
                index: 0,
                descriptor: 5
            })
        );

        // Relative indexing on input registers is ignored; only c-registers are indexed.
        let word = format1_unary(0x13, O0, V0) | (1 << 19);
        let program = PicaVertexShaderProgram::from_words(&[word, END], &descriptors, &[]);
        assert_eq!(program.run(0, &input).unwrap().outputs[0], [0.0; 4]);
    }

    #[test]
    fn opcode_table_identifies_supported_words_only() {
        assert_eq!(
            PicaShaderOpcode::from_word(0x00 << 26),
            Some(PicaShaderOpcode::Add)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x13 << 26),
            Some(PicaShaderOpcode::Mov)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x38 << 26),
            Some(PicaShaderOpcode::Mad)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x05 << 26),
            Some(PicaShaderOpcode::Ex2)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x06 << 26),
            Some(PicaShaderOpcode::Lg2)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x37 << 26),
            Some(PicaShaderOpcode::Madi)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x30 << 26),
            Some(PicaShaderOpcode::Madi)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x04 << 26),
            Some(PicaShaderOpcode::Dst)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x07 << 26),
            Some(PicaShaderOpcode::Litp)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x12 << 26),
            Some(PicaShaderOpcode::Mova)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x19 << 26),
            Some(PicaShaderOpcode::Dsti)
        );
        assert_eq!(
            PicaShaderOpcode::from_word(0x17 << 27),
            Some(PicaShaderOpcode::Cmp)
        );
        for (opcode, expected) in [
            (0x20u32, PicaShaderOpcode::Break),
            (0x23, PicaShaderOpcode::BreakC),
            (0x24, PicaShaderOpcode::Call),
            (0x25, PicaShaderOpcode::CallC),
            (0x26, PicaShaderOpcode::CallU),
            (0x27, PicaShaderOpcode::IfU),
            (0x28, PicaShaderOpcode::IfC),
            (0x29, PicaShaderOpcode::Loop),
            (0x2A, PicaShaderOpcode::Emit),
            (0x2B, PicaShaderOpcode::SetEmit),
            (0x2C, PicaShaderOpcode::JmpC),
            (0x2D, PicaShaderOpcode::JmpU),
        ] {
            assert_eq!(PicaShaderOpcode::from_word(opcode << 26), Some(expected));
        }
        assert_eq!(PicaShaderOpcode::from_word(0x10 << 26), None);
    }

    #[test]
    fn program_snapshot_predecodes_opcode_instruction_and_operand_descriptor() {
        let instruction = format1(0x00, O0, V0, V1);
        let descriptor = plain_descriptor(0b1011);
        let program = PicaVertexShaderProgram::from_words(&[instruction, END], &[descriptor], &[]);
        let decoded = program.decoded[0].expect("uploaded instruction should be predecoded");
        assert_eq!(decoded.opcode, PicaShaderOpcode::Add);
        assert!(matches!(
            decoded.instruction,
            Some(PicaVertexShaderInstruction::Format1(_))
        ));
        assert_eq!(decoded.descriptor_index, Some(0));
        assert_eq!(
            decoded.descriptor,
            Some(PicaShaderOperandDescriptor::decode(descriptor))
        );
        assert_eq!(
            program.decoded[1]
                .expect("END opcode should be identified")
                .opcode,
            PicaShaderOpcode::End
        );
    }

    #[test]
    fn program_snapshot_keeps_unsupported_and_unuploaded_errors_distinct() {
        let unsupported = PicaVertexShaderProgram::from_words(&[0x10 << 26], &[], &[]);
        assert_eq!(
            unsupported.run(0, &inputs([0.0; 4], [0.0; 4])),
            Err(PicaShaderExecError::UnsupportedOpcode {
                index: 0,
                word: 0x10 << 26,
            })
        );
        let missing = PicaVertexShaderProgram::new(vec![None], vec![], vec![]);
        assert_eq!(
            missing.run(0, &inputs([0.0; 4], [0.0; 4])),
            Err(PicaShaderExecError::InstructionNotUploaded { index: 0 })
        );
    }

    #[test]
    fn dst_dsti_and_litp_follow_documented_component_rules() {
        let dst = run_one(
            format1(0x04, O0, V0, V1),
            plain_descriptor(0b1111),
            [7.0, 2.0, 3.0, 4.0],
            [8.0, 5.0, 6.0, 9.0],
        );
        assert_eq!(dst, [1.0, 10.0, 3.0, 9.0]);

        let dsti = run_one(
            format1_inverted(0x19, O0, V0, V1),
            plain_descriptor(0b1111),
            [7.0, 2.0, 3.0, 4.0],
            [8.0, 5.0, 6.0, 9.0],
        );
        assert_eq!(dsti, [1.0, 10.0, 6.0, 4.0]);

        let program = PicaVertexShaderProgram::from_words(
            &[format1_unary(0x07, O0, V0), END],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program
            .run(0, &inputs([-1.0, 200.0, 3.0, 0.5], [0.0; 4]))
            .unwrap();
        assert_eq!(result.outputs[0], [0.0, 127.996_09, 0.0, 0.5]);
        assert_eq!(result.comparison_flags, [false, true]);
    }

    #[test]
    fn mova_and_relative_addressing_select_float_constants() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[0] = [10.0, 11.0, 12.0, 13.0];
        uniforms[1] = [20.0, 21.0, 22.0, 23.0];
        let program = PicaVertexShaderProgram::from_words(
            &[
                format1_unary(0x12, 0, V0),              // MOVA a0.x, v0.x
                format1_unary(0x13, O0, C0) | (1 << 19), // MOV o0, c0[a0.x]
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        );
        let result = program
            .run(0, &inputs([1.9, 0.0, 0.0, 0.0], [0.0; 4]))
            .unwrap();
        assert_eq!(result.outputs[0], uniforms[1]);
        assert_eq!(result.address_registers, [1, 0]);
    }

    #[test]
    fn relative_addressing_uses_signed_mova_offsets_and_loop_counter() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[0] = [10.0; 4];
        uniforms[1] = [11.0; 4];
        uniforms[3] = [13.0; 4];
        uniforms[5] = [15.0; 4];
        let program = PicaVertexShaderProgram::from_words(
            &[
                format1_unary(0x12, 0, V0), // a0.x = trunc(-1.9), a0.y = trunc(2.9)
                format1_unary(0x13, O0, C0 + 1) | (1 << 19), // c1 + a0.x = c0
                format1_unary(0x13, O1, C0 + 1) | (2 << 19), // c1 + a0.y = c3
                format3(0x29, 0, 4, 0),     // LOOP sets aL=5 for its one instruction
                format1_unary(0x13, 2, C0) | (3 << 19), // c0 + aL = c5
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        )
        .with_special_registers(0, [[0, 5, 1, 0], [0; 4], [0; 4], [0; 4]]);
        let result = program
            .run(0, &inputs([-1.9, 2.9, 0.0, 0.0], [0.0; 4]))
            .unwrap();
        assert_eq!(result.outputs[0], [10.0; 4]);
        assert_eq!(result.outputs[1], [13.0; 4]);
        assert_eq!(result.outputs[2], [15.0; 4]);
        assert_eq!(result.address_registers, [-1, 2]);
        assert_eq!(result.loop_counter, 6);
    }

    #[test]
    fn out_of_range_relative_offsets_are_ignored_and_uniform_oob_returns_ones() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[1] = [21.0; 4];
        let ignored_offset = PicaVertexShaderProgram::from_words(
            &[
                format1_unary(0x12, 0, V0),                  // a0.x = 200
                format1_unary(0x13, O0, C0 + 1) | (1 << 19), // out-of-range offset means c1
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        );
        let result = ignored_offset
            .run(0, &inputs([200.0, 0.0, 0.0, 0.0], [0.0; 4]))
            .unwrap();
        assert_eq!(result.outputs[0], [21.0; 4]);

        let mut uniforms = [[0.0; 4]; 96];
        uniforms[95] = [95.0; 4];
        let masked_oob = PicaVertexShaderProgram::from_words(
            &[
                format1_unary(0x12, 0, V0),                // a0.x = 1
                format1_unary(0x13, O0, 0x7F) | (1 << 19), // c95 + a0.x -> c96
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        );
        let result = masked_oob
            .run(0, &inputs([1.0, 0.0, 0.0, 0.0], [0.0; 4]))
            .unwrap();
        assert_eq!(result.outputs[0], [1.0; 4]);
    }

    #[test]
    fn cmp_sets_independent_x_and_y_flags() {
        let program = PicaVertexShaderProgram::from_words(
            &[format1_compare(V0, V1, 2, 5), END],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program
            .run(0, &inputs([1.0, 4.0, 0.0, 0.0], [2.0, 3.0, 0.0, 0.0]))
            .unwrap();
        assert_eq!(result.comparison_flags, [true, true]);
    }

    #[test]
    fn ifc_uses_absolute_else_and_resume_offsets() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format1_compare(V0, V1, 2, 5),
                format2(0x28, 1, 4, 2, true, false),
                format1_unary(0x13, O0, V0),
                NOP,
                format1_unary(0x13, O1, V1),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let true_result = program.run(0, &inputs([1.0; 4], [2.0; 4])).unwrap();
        assert_eq!(true_result.outputs[0], [1.0; 4]);
        assert_eq!(true_result.outputs[1], [0.0; 4]);

        let false_result = program.run(0, &inputs([3.0; 4], [2.0; 4])).unwrap();
        assert_eq!(false_result.outputs[0], [0.0; 4]);
        assert_eq!(false_result.outputs[1], [2.0; 4]);
    }

    #[test]
    fn callc_and_callu_gate_subroutines_from_cmp_and_boolean_flags() {
        let callc = PicaVertexShaderProgram::from_words(
            &[
                format1_compare(V0, V1, 2, 5),
                format2(0x25, 1, 4, 2, true, false), // CALLC on cmp.x
                format1_unary(0x13, O0, V0),
                END,
                format1_unary(0x13, O1, V1),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let called = callc.run(0, &inputs([1.0; 4], [2.0; 4])).unwrap();
        assert_eq!(called.outputs[0], [1.0; 4]);
        assert_eq!(called.outputs[1], [2.0; 4]);

        let skipped = callc.run(0, &inputs([3.0; 4], [2.0; 4])).unwrap();
        assert_eq!(skipped.outputs[0], [3.0; 4]);
        assert_eq!(skipped.outputs[1], [0.0; 4]);

        let callu = PicaVertexShaderProgram::from_words(
            &[
                format3(0x26, 1, 3, 5), // CALLU b5
                format1_unary(0x13, O0, V0),
                END,
                format1_unary(0x13, O1, V1),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(1 << 5, [[0; 4]; 4]);
        let called = callu.run(0, &inputs([4.0; 4], [8.0; 4])).unwrap();
        assert_eq!(called.outputs[0], [4.0; 4]);
        assert_eq!(called.outputs[1], [8.0; 4]);
    }

    #[test]
    fn jmpc_and_breakc_apply_condition_flags_to_the_next_pc() {
        let jmpc = PicaVertexShaderProgram::from_words(
            &[
                format1_compare(V0, V1, 2, 5),
                format2(0x2C, 0, 4, 2, true, false), // JMPC on cmp.x to pc 4
                format1_unary(0x13, O0, V0),
                END,
                format1_unary(0x13, O1, V1),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let taken = jmpc.run(0, &inputs([1.0; 4], [2.0; 4])).unwrap();
        assert_eq!(taken.outputs[0], [0.0; 4]);
        assert_eq!(taken.outputs[1], [2.0; 4]);

        let not_taken = jmpc.run(0, &inputs([3.0; 4], [2.0; 4])).unwrap();
        assert_eq!(not_taken.outputs[0], [3.0; 4]);
        assert_eq!(not_taken.outputs[1], [0.0; 4]);

        let breakc = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 5, 0), // LOOP body 1..=5
                format1_compare(V0, V1, 2, 5),
                format2(0x23, 0, 0, 2, true, false), // BREAKC on cmp.x
                format1_unary(0x13, O0, V0),
                NOP,
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(0, [[1, 0, 1, 0], [0; 4], [0; 4], [0; 4]]);
        let broken = breakc.run(0, &inputs([1.0; 4], [2.0; 4])).unwrap();
        assert_eq!(broken.outputs[0], [0.0; 4]);

        let continued = breakc.run(0, &inputs([3.0; 4], [2.0; 4])).unwrap();
        assert_eq!(continued.outputs[0], [3.0; 4]);
    }

    #[test]
    fn call_runs_the_absolute_subroutine_range_then_returns() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format2(0x24, 1, 3, 0, false, false),
                format1_unary(0x13, O0, V0),
                END,
                NOP,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program.run(0, &inputs([6.0; 4], [0.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [6.0; 4]);
        assert_eq!(result.executed_instructions, 4);
    }

    #[test]
    fn ifu_reads_guest_boolean_uniforms() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x27, 1, 4, 3),
                format1_unary(0x13, O0, V0),
                NOP,
                NOP,
                format1_unary(0x13, O1, V1),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(1 << 3, [[0; 4]; 4]);
        let result = program.run(0, &inputs([3.0; 4], [9.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [3.0; 4]);
        assert_eq!(result.outputs[1], [0.0; 4]);
    }

    #[test]
    fn loop_repeats_through_its_absolute_end_and_updates_a_l() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[5] = [5.0; 4];
        uniforms[6] = [6.0; 4];
        uniforms[7] = [7.0; 4];
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 2, 0),
                format1_unary(0x13, O0, C0) | (3 << 19),
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        )
        .with_special_registers(0, [[2, 5, 1, 0], [0; 4], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([0.0; 4], [0.0; 4])).unwrap();
        assert_eq!(result.outputs[0], uniforms[7]);
        assert_eq!(result.loop_counter, 8);
        assert_eq!(result.executed_instructions, 8);
    }

    #[test]
    fn break_leaves_the_innermost_loop_and_updates_a_l() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 3, 0),
                0x20 << 26,
                format1_unary(0x13, O0, V0),
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(0, [[3, 0, 1, 0], [0; 4], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([4.0; 4], [0.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [0.0; 4]);
        assert_eq!(result.loop_counter, 1);
        assert_eq!(result.executed_instructions, 3);
    }

    #[test]
    fn break_inside_a_call_is_deferred_until_call_and_loop_stacks_resolve() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 5, 0),               // LOOP body 1..=5
                format2(0x24, 1, 4, 0, false, false), // CALL pc 4..5
                format1_unary(0x13, O0, V0),          // skipped by BREAK
                NOP,
                0x20 << 26, // BREAK at the end of the called subroutine
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(0, [[0, 0, 1, 0], [0; 4], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([6.0; 4], [0.0; 4])).unwrap();

        assert_eq!(result.outputs[0], [0.0; 4]);
        assert_eq!(result.loop_counter, 1);
        assert_eq!(result.executed_instructions, 4);
    }

    #[test]
    fn nested_loops_restore_the_outer_loop_counter() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[10] = [10.0; 4];
        uniforms[20] = [20.0; 4];
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 8, 0), // outer: aL=10, one iteration
                format1_unary(0x13, O0, C0) | (3 << 19),
                format3(0x29, 0, 5, 1), // inner: aL=20, one iteration
                format1_unary(0x13, O1, C0) | (3 << 19),
                NOP,
                NOP,
                format1_unary(0x13, O2, C0) | (3 << 19),
                NOP,
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        )
        .with_special_registers(0, [[0, 10, 1, 0], [0, 20, 2, 0], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([0.0; 4], [0.0; 4])).unwrap();

        assert_eq!(result.outputs[0], [10.0; 4]);
        assert_eq!(result.outputs[1], [20.0; 4]);
        assert_eq!(result.outputs[2], [10.0; 4]);
        assert_eq!(result.loop_counter, 11);
    }

    #[test]
    fn nested_loop_restores_the_reference_interpreters_eight_bit_a_l_snapshot() {
        let mut uniforms = [[0.0; 4]; 96];
        uniforms[0] = [10.0; 4];
        uniforms[1] = [20.0; 4];
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 8, 0), // outer: aL=255, two iterations, step=2
                format3(0x29, 0, 5, 1), // inner: aL=10, one iteration
                NOP,
                NOP,
                NOP,
                NOP,
                format1_unary(0x13, O2, C0) | (3 << 19), // reads c1 after restore
                NOP,
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &uniforms,
        )
        .with_special_registers(0, [[1, 255, 2, 0], [0, 10, 1, 0], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([0.0; 4], [0.0; 4])).unwrap();

        // The reference interpreter stores previous aL in an unsigned byte.
        // 257 therefore restores as 1, which selects c1 rather than c0.
        assert_eq!(result.outputs[2], [20.0; 4]);
        assert_eq!(result.loop_counter, 3);
    }

    #[test]
    fn full_pica_program_space_uses_an_implicit_end_at_the_last_word() {
        let mut code = vec![Some(NOP); VSH_CODE_TRANSFER_WORDS];
        code[0] = Some(format1_unary(0x13, O0, V0));
        code[VSH_CODE_TRANSFER_WORDS - 2] = Some(format1_unary(0x13, O1, V1));
        // Even an explicitly unsupported opcode in the reserved last slot is
        // treated as END by the reference interpreter.
        code[VSH_CODE_TRANSFER_WORDS - 1] = Some(0x10 << 26);
        let mut descriptors = vec![None; VSH_OPDESC_TRANSFER_WORDS];
        descriptors[0] = Some(plain_descriptor(0b1111));
        let program = PicaVertexShaderProgram::new(code, descriptors, vec![]);
        let result = program.run(0, &inputs([3.0; 4], [7.0; 4])).unwrap();

        assert_eq!(result.outputs[0], [3.0; 4]);
        assert_eq!(result.outputs[1], [7.0; 4]);
        assert_eq!(result.executed_instructions, VSH_CODE_TRANSFER_WORDS);
    }

    #[test]
    fn end_resolves_the_active_loop_boundary_before_terminating() {
        let program = PicaVertexShaderProgram::from_words(&[format3(0x29, 0, 1, 0), END], &[], &[])
            .with_special_registers(0, [[1, 5, 2, 0], [0; 4], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([0.0; 4], [0.0; 4])).unwrap();

        // The loop's end is the END instruction. Azahar applies the loop step
        // and updates its counter before honoring END's stop request.
        assert_eq!(result.loop_counter, 7);
        assert_eq!(result.executed_instructions, 2);
    }

    #[test]
    fn break_without_an_active_loop_is_non_fatal() {
        let program = PicaVertexShaderProgram::from_words(
            &[0x20 << 26, format1_unary(0x13, O0, V0), END],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program.run(0, &inputs([7.0; 4], [0.0; 4])).unwrap();

        assert_eq!(result.outputs[0], [7.0; 4]);
        assert_eq!(result.executed_instructions, 3);
    }

    #[test]
    fn malformed_flow_targets_and_endless_jumps_fail_safely() {
        let descriptors = [plain_descriptor(0b1111)];
        let input = inputs([0.0; 4], [0.0; 4]);
        let invalid_call = PicaVertexShaderProgram::from_words(
            &[format2(0x24, 2, 7, 0, false, false), END],
            &descriptors,
            &[],
        );
        assert_eq!(
            invalid_call.run(0, &input),
            Err(PicaShaderExecError::InvalidControlFlowTarget {
                index: 0,
                target: 7
            })
        );

        let endless = PicaVertexShaderProgram::from_words(&[format3(0x2D, 0, 0, 0), END], &[], &[])
            .with_special_registers(1, [[0; 4]; 4]);
        assert_eq!(
            endless.run(0, &input),
            Err(PicaShaderExecError::InstructionBudgetExceeded {
                budget: MAX_SHADER_EXECUTION_INSTRUCTIONS
            })
        );
    }

    #[test]
    fn control_flow_stacks_are_independent_for_nested_if_and_loop() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 6, 0),
                format3(0x27, 1, 4, 3),
                format1_unary(0x13, O0, V0),
                NOP,
                format1_unary(0x13, O1, V1),
                NOP,
                NOP,
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(1 << 3, [[1, 0, 1, 0], [0; 4], [0; 4], [0; 4]]);
        let result = program.run(0, &inputs([5.0; 4], [9.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [5.0; 4]);
        assert_eq!(result.outputs[1], [0.0; 4]);
        assert_eq!(result.loop_counter, 2);
    }

    #[test]
    fn boolean_uniform_bank_exposes_all_sixteen_register_bits() {
        let program = PicaVertexShaderProgram::from_words(&[END], &[], &[])
            .with_special_registers(0x8001, [[0; 4]; 4]);
        assert_eq!(program.boolean_uniform(0), Some(true));
        assert_eq!(program.boolean_uniform(7), Some(false));
        assert_eq!(program.boolean_uniform(15), Some(true));
        assert_eq!(program.boolean_uniform(16), None);
    }

    #[test]
    fn shader_registers_preserve_f32_intermediates_like_the_reference_wrapper() {
        let precise = f32::from_bits((127 << 23) | (0x1234 << 7) | 1);
        assert_eq!(
            run_one(
                format1_unary(0x13, O0, V0),
                plain_descriptor(0b1111),
                [precise; 4],
                [0.0; 4],
            ),
            [precise; 4]
        );
    }

    #[test]
    fn pica_multiply_preserves_nan_zero_products_signed_zero_and_infinity_zero_rule() {
        assert_eq!(pica_mul(f32::INFINITY, 0.0), 0.0);
        assert!(pica_mul(f32::NAN, 0.0).is_nan());
        assert_eq!(pica_mul(-0.0, 2.0).to_bits(), (-0.0f32).to_bits());
    }

    #[test]
    fn pica_multiply_keeps_f32_subnormal_intermediates() {
        let small_normalized_f32 = f32::from_bits(64 << 23);
        assert_eq!(pica_mul(small_normalized_f32, 1.0), small_normalized_f32);
        assert_eq!(
            pica_mul(small_normalized_f32, 2.0),
            f32::from_bits(65 << 23)
        );
    }

    #[test]
    fn pica_reciprocal_and_rsq_handle_signed_zero_infinity_and_negative_values() {
        assert_eq!(pica_rcp(0.0), f32::INFINITY);
        assert_eq!(pica_rcp(-0.0), f32::NEG_INFINITY);
        assert_eq!(pica_rcp(f32::NEG_INFINITY).to_bits(), (-0.0f32).to_bits());
        assert_eq!(pica_rcp(f32::INFINITY), 0.0);

        assert_eq!(pica_rsq(0.0), f32::INFINITY);
        assert_eq!(pica_rsq(-0.0), f32::NEG_INFINITY);
        assert_eq!(pica_rsq(f32::INFINITY), 0.0);
        assert!(pica_rsq(-2.0).is_nan());
        assert!(pica_rsq(f32::NEG_INFINITY).is_nan());
        assert!(pica_rsq(f32::NAN).is_nan());
    }

    #[test]
    fn pica_max_min_and_litp_preserve_measured_nan_operand_order() {
        assert!(pica_max(0.0, f32::NAN).is_nan());
        assert_eq!(pica_max(f32::NAN, 0.0), 0.0);
        assert!(pica_min(0.0, f32::NAN).is_nan());
        assert_eq!(pica_min(f32::NAN, 0.0), 0.0);

        let program = PicaVertexShaderProgram::from_words(
            &[format1_unary(0x07, O0, V0), END],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program
            .run(0, &inputs([f32::NAN, f32::NAN, 0.0, f32::NAN], [0.0; 4]))
            .unwrap();
        assert_eq!(result.outputs[0], [0.0, 127.996_09, 0.0, 0.0]);
        assert_eq!(result.comparison_flags, [false, false]);
    }

    #[test]
    fn call_stack_can_unwind_multiple_frames_at_one_pc() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format2(0x24, 1, 4, 0, false, false), // outer: [4, 5), return to 1
                format1_unary(0x13, O0, V0),
                END,
                NOP,
                format2(0x24, 1, 7, 0, false, false), // inner: [7, 8), return to 5
                NOP,
                NOP,
                NOP,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        let result = program.run(0, &inputs([12.0; 4], [0.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [12.0; 4]);
        assert_eq!(result.executed_instructions, 5);
    }

    #[test]
    fn loop_stack_completion_has_priority_over_a_same_instruction_jump() {
        let program = PicaVertexShaderProgram::from_words(
            &[
                format3(0x29, 0, 2, 0), // one iteration, body ends at pc 2
                NOP,
                format3(0x2D, 0, 4, 0),      // JMPU b0 -> pc 4
                format1_unary(0x13, O0, V0), // must execute: LOOP pop outranks JMP
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        )
        .with_special_registers(1, [[0; 4]; 4]);
        let result = program.run(0, &inputs([17.0; 4], [0.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [17.0; 4]);
    }

    #[test]
    fn bounded_control_stack_discards_the_oldest_entry() {
        let mut stack = vec![0, 1, 2, 3];
        push_bounded(&mut stack, 4, CALL_STACK_LIMIT);
        assert_eq!(stack, vec![1, 2, 3, 4]);
    }

    #[test]
    fn uploaded_program_runs_through_the_pica200_registers() {
        let mut gpu = Pica200::new();

        // Operand descriptor 0: identity swizzle, full mask.
        gpu.write_register(REG_VSH_OPDESCS_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_OPDESCS_DATA0, plain_descriptor(0b1111))
            .unwrap();

        // Float32 constant c0 = (2, 3, 4, 5); words arrive in w, z, y, x order.
        gpu.write_register(REG_VSH_FLOATUNIFORM_INDEX, 0x8000_0000)
            .unwrap();
        for value in [5.0f32, 4.0, 3.0, 2.0] {
            gpu.write_register(REG_VSH_FLOATUNIFORM_DATA0, value.to_bits())
                .unwrap();
        }

        // o0 = v0 * c0 + v1 ; END
        gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, mad(O0, V0, C0, V1))
            .unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, END).unwrap();

        let program = gpu.vertex_shader_program();
        let result = program
            .run(0, &inputs([1.0, 2.0, 3.0, 4.0], [2.0, 2.0, 2.0, 2.0]))
            .unwrap();
        // (1*2+2, 2*3+2, 3*4+2, 4*5+2)
        assert_eq!(result.outputs[0], [4.0, 8.0, 14.0, 22.0]);
        assert_eq!(result.executed_instructions, 2);
    }

    #[test]
    fn shader_snapshot_exposes_uploaded_words_and_constant_banks() {
        let program = PicaVertexShaderProgram::new(
            vec![Some(0x1234_5678), None],
            vec![Some(0x8765_4321), None],
            vec![[1.0, 2.0, 3.0, 4.0]],
        )
        .with_special_registers(
            0x8001,
            [
                [1, 2, 3, 4],
                [5, 6, 7, 8],
                [9, 10, 11, 12],
                [13, 14, 15, 16],
            ],
        );

        assert_eq!(program.code_words(), &[Some(0x1234_5678), None]);
        assert_eq!(
            program.operand_descriptor_words(),
            &[Some(0x8765_4321), None]
        );
        assert_eq!(program.vector_uniforms(), &[[1.0, 2.0, 3.0, 4.0]]);
        assert_eq!(program.boolean_uniforms_raw(), 0x8001);
        assert_eq!(
            program.integer_uniforms_raw(),
            &[
                [1, 2, 3, 4],
                [5, 6, 7, 8],
                [9, 10, 11, 12],
                [13, 14, 15, 16]
            ]
        );

        let other_constants = PicaVertexShaderProgram::new(
            vec![Some(0x1234_5678), None],
            vec![Some(0x8765_4321), None],
            vec![[9.0, 8.0, 7.0, 6.0]],
        )
        .with_special_registers(
            0x0002,
            [
                [16, 15, 14, 13],
                [12, 11, 10, 9],
                [8, 7, 6, 5],
                [4, 3, 2, 1],
            ],
        );
        assert_eq!(program.pipeline_key(), other_constants.pipeline_key());

        let changed_code = PicaVertexShaderProgram::new(
            vec![Some(0x1234_5679), None],
            vec![Some(0x8765_4321), None],
            vec![[1.0, 2.0, 3.0, 4.0]],
        );
        assert_ne!(program.pipeline_key(), changed_code.pipeline_key());

        let cloned = program.clone();
        assert_eq!(cloned.code_words(), program.code_words());
        assert_eq!(
            cloned.operand_descriptor_words(),
            program.operand_descriptor_words()
        );
        assert_eq!(cloned.vector_uniforms(), program.vector_uniforms());
    }

    #[test]
    fn cached_vertex_shader_reuses_decoding_but_refreshes_runtime_constants() {
        let mut gpu = Pica200::new();
        gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, END).unwrap();

        let first = gpu.vertex_shader_program();

        gpu.write_register(REG_VSH_FLOATUNIFORM_INDEX, 0).unwrap();
        for (offset, word) in [0x4100_0040, 0x0000_4000, 0x003F_0000]
            .into_iter()
            .enumerate()
        {
            gpu.write_register(REG_VSH_FLOATUNIFORM_DATA0 + offset as u16, word)
                .unwrap();
        }

        let updated = gpu.vertex_shader_program();
        assert!(std::sync::Arc::ptr_eq(&first.decoded, &updated.decoded));
        assert_eq!(first.pipeline_key(), updated.pipeline_key());
        assert_eq!(updated.vector_uniforms()[0], [1.0, 2.0, 2.0, 4.0]);

        gpu.write_register(REG_VSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_VSH_CODETRANSFER_DATA0, NOP).unwrap();
        let changed = gpu.vertex_shader_program();

        assert!(!std::sync::Arc::ptr_eq(&updated.decoded, &changed.decoded));
        assert_ne!(updated.pipeline_key(), changed.pipeline_key());
    }

    #[test]
    fn cached_geometry_shader_reuses_decoding_and_invalidates_on_code_change() {
        let mut gpu = Pica200::new();
        // Select the independent geometry shader upload bank.
        gpu.write_register(REG_USE_GEOMETRY_SHADER, 2).unwrap();
        gpu.write_register(REG_GSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_GSH_CODETRANSFER_DATA0, END).unwrap();

        let first = gpu.geometry_shader_program();
        let second = gpu.geometry_shader_program();
        assert!(std::sync::Arc::ptr_eq(
            &first.program.decoded,
            &second.program.decoded
        ));

        // Dynamic GSH constants are refreshed without rebuilding decoded instructions.
        gpu.write_register(REG_GSH_FLOATUNIFORM_INDEX, 0).unwrap();
        for (offset, word) in [0x4100_0040, 0x0000_4000, 0x003F_0000]
            .into_iter()
            .enumerate()
        {
            gpu.write_register(REG_GSH_FLOATUNIFORM_DATA0 + offset as u16, word)
                .unwrap();
        }
        let updated = gpu.geometry_shader_program();
        assert!(std::sync::Arc::ptr_eq(
            &second.program.decoded,
            &updated.program.decoded
        ));
        assert_eq!(updated.program.vector_uniforms()[0], [1.0, 2.0, 2.0, 4.0]);

        gpu.write_register(REG_GSH_CODETRANSFER_INDEX, 0).unwrap();
        gpu.write_register(REG_GSH_CODETRANSFER_DATA0, NOP).unwrap();
        let changed = gpu.geometry_shader_program();

        assert!(!std::sync::Arc::ptr_eq(
            &second.program.decoded,
            &changed.program.decoded
        ));
        assert_ne!(
            second.program.pipeline_key(),
            changed.program.pipeline_key()
        );
    }

    fn validate_generated_wgsl(source: &str) {
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|error| panic!("generated WGSL did not parse: {error}"));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("generated WGSL should pass Naga validation");
    }

    #[test]
    fn linear_vertex_shader_lowers_to_valid_wgsl() {
        let code = [
            format1(0x00, O0, V0, V1),   // ADD o0, v0, v1
            format1_unary(0x13, O1, V0), // MOV o1, v0
            mad(O2, V0, C0, V1),         // MAD o2, v0, c0, v1
            END,
        ];
        let descriptors = [plain_descriptor(0b1111); 3];
        let program = PicaVertexShaderProgram::from_words(&code, &descriptors, &[[0.0; 4]; 96]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert!(wgsl.contains("fn pica_vertex("));
        assert!(wgsl.contains("inputs[0]"));
        assert!(wgsl.contains("constants.values[0]"));
        assert!(wgsl.contains("outputs[0].x = pica_0_result.x;"));
        assert!(wgsl.contains("temporaries"));
    }

    #[test]
    fn cmp_lowers_both_comparison_flags_to_valid_wgsl() {
        let code = [format1_compare(V0, V1, 2, 5), END];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert!(
            wgsl.contains(
                "comparison_flags[0] = pica_compare(pica_0_cmp_a.x, pica_0_cmp_b.x, 2u);"
            )
        );
        assert!(
            wgsl.contains(
                "comparison_flags[1] = pica_compare(pica_0_cmp_a.y, pica_0_cmp_b.y, 5u);"
            )
        );
        assert!(wgsl.contains("return operation == 6u || operation == 7u;"));
    }

    #[test]
    fn ifu_lowers_boolean_uniform_and_both_structured_branches_to_valid_wgsl() {
        let code = [
            format3(0x27, 1, 4, 3), // IFU b3, else at pc 4, one else instruction
            format1_unary(0x13, O0, V0),
            NOP,
            NOP,
            format1_unary(0x13, O1, V1),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert!(wgsl.contains("if ((constants.boolean_uniforms & (1u << 3u)) != 0u)"));
        assert!(wgsl.contains("outputs[0].x = pica_1_result.x;"));
        assert!(wgsl.contains("outputs[1].x = pica_4_result.x;"));
        assert!(wgsl.contains("boolean_uniforms: u32"));
    }

    #[test]
    fn ifc_uses_cmp_flags_and_preserves_the_two_branch_ranges() {
        let code = [
            format1_compare(V0, V1, 2, 5),       // CMP x < x and y >= y
            format2(0x28, 1, 4, 2, true, false), // IFC on cmp.x, false branch at pc 4
            format1_unary(0x13, O0, V0),
            NOP,
            format1_unary(0x13, O1, V1),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert!(wgsl.contains(
            "pica_flow_condition(comparison_flags[0], comparison_flags[1], 2u, true, false)"
        ));
        assert!(wgsl.contains("comparison_flags[0] = pica_compare"));
        assert!(wgsl.contains("outputs[0].x = pica_2_result.x;"));
        assert!(wgsl.contains("outputs[1].x = pica_4_result.x;"));
    }

    #[test]
    fn call_expands_a_leaf_subroutine_and_preserves_return_order() {
        let code = [
            format2(0x24, 1, 4, 0, false, false), // CALL pc 4..5
            format1_unary(0x13, O1, V1),
            END,
            NOP,
            format1_unary(0x13, O0, V0),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("outputs[0].x = pica_4_result.x;"));
        assert!(wgsl.contains("outputs[1].x = pica_1_result.x;"));

        let result = program.run(0, &inputs([7.0; 4], [9.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [7.0; 4]);
        assert_eq!(result.outputs[1], [9.0; 4]);
    }

    #[test]
    fn callc_uses_comparison_flags_and_lowers_the_subroutine_conditionally() {
        let code = [
            format1_compare(V0, V1, 2, 2),
            format2(0x25, 1, 5, 1, true, true), // CALLC if both flags match true
            format1_unary(0x13, O1, V1),
            END,
            NOP,
            format1_unary(0x13, O0, V0),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains(
            "if (pica_flow_condition(comparison_flags[0], comparison_flags[1], 1u, true, true))"
        ));
        assert!(wgsl.contains("outputs[0].x = pica_5_result.x;"));
    }

    #[test]
    fn callu_uses_the_boolean_uniform_bank() {
        let code = [
            format3(0x26, 1, 4, 3), // CALLU b3 -> pc 4..5
            format1_unary(0x13, O1, V1),
            END,
            NOP,
            format1_unary(0x13, O0, V0),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("if (((constants.boolean_uniforms & (1u << 3u)) != 0u))"));
        assert!(wgsl.contains("outputs[0].x = pica_4_result.x;"));
    }

    #[test]
    fn jmpc_lowers_forward_taken_and_fallthrough_paths_to_valid_wgsl() {
        let code = [
            format1_compare(V0, V1, 2, 5),       // CMP x < x, y >= y
            format2(0x2C, 0, 4, 2, true, false), // JMPC on cmp.x to pc 4
            format1_unary(0x13, O0, V0),
            NOP,
            format1_unary(0x13, O1, V1),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains(
            "if (!(pica_flow_condition(comparison_flags[0], comparison_flags[1], 2u, true, false)))"
        ));

        let taken = program.run(0, &inputs([1.0; 4], [2.0; 4])).unwrap();
        assert_eq!(taken.outputs[0], [0.0; 4]);
        assert_eq!(taken.outputs[1], [2.0; 4]);

        let fallthrough = program.run(0, &inputs([3.0; 4], [2.0; 4])).unwrap();
        assert_eq!(fallthrough.outputs[0], [3.0; 4]);
        assert_eq!(fallthrough.outputs[1], [2.0; 4]);
    }

    #[test]
    fn jmpu_lowers_boolean_uniform_polarity_to_valid_wgsl() {
        let code = [
            format3(0x2D, 0, 4, 3), // JMPU b3 to pc 4
            format1_unary(0x13, O0, V0),
            NOP,
            NOP,
            format1_unary(0x13, O1, V1),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("if (!(((constants.boolean_uniforms & (1u << 3u)) != 0u)))"));

        let taken = program
            .clone()
            .with_runtime_state(vec![], 1 << 3, [[0; 4]; 4])
            .run(0, &inputs([4.0; 4], [8.0; 4]))
            .unwrap();
        assert_eq!(taken.outputs[0], [0.0; 4]);
        assert_eq!(taken.outputs[1], [8.0; 4]);

        let fallthrough = program
            .with_runtime_state(vec![], 0, [[0; 4]; 4])
            .run(0, &inputs([4.0; 4], [8.0; 4]))
            .unwrap();
        assert_eq!(fallthrough.outputs[0], [4.0; 4]);
        assert_eq!(fallthrough.outputs[1], [8.0; 4]);
    }

    #[test]
    fn jmpu_inverts_the_boolean_condition_when_instruction_count_is_odd() {
        let code = [
            format3(0x2D, 1, 4, 3), // odd instruction_count inverts b3
            format1_unary(0x13, O0, V0),
            NOP,
            NOP,
            format1_unary(0x13, O1, V1),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("if (!(!(((constants.boolean_uniforms & (1u << 3u)) != 0u))))"));

        let inverted_taken = program
            .clone()
            .with_runtime_state(vec![], 0, [[0; 4]; 4])
            .run(0, &inputs([4.0; 4], [8.0; 4]))
            .unwrap();
        assert_eq!(inverted_taken.outputs[0], [0.0; 4]);

        let inverted_fallthrough = program
            .with_runtime_state(vec![], 1 << 3, [[0; 4]; 4])
            .run(0, &inputs([4.0; 4], [8.0; 4]))
            .unwrap();
        assert_eq!(inverted_fallthrough.outputs[0], [4.0; 4]);
    }

    #[test]
    fn backward_and_self_jumps_are_rejected_by_static_wgsl_lowering() {
        let backward = PicaVertexShaderProgram::from_words(
            &[
                format1_unary(0x13, O0, V0),
                NOP,
                format2(0x2C, 0, 1, 2, true, false),
                END,
            ],
            &[plain_descriptor(0b1111)],
            &[],
        );
        assert_eq!(
            backward.to_wgsl(),
            Err(PicaShaderTranslationError::BackwardJumpUnsupported {
                index: 2,
                target: 1,
            })
        );

        let self_jump =
            PicaVertexShaderProgram::from_words(&[format3(0x2D, 0, 0, 0), END], &[], &[]);
        assert_eq!(
            self_jump.to_wgsl(),
            Err(PicaShaderTranslationError::BackwardJumpUnsupported {
                index: 0,
                target: 0,
            })
        );
    }

    #[test]
    fn forward_jump_cannot_escape_its_current_structured_range() {
        let code = [
            format3(0x27, 1, 4, 0),              // IFU then body pc 1..3
            format2(0x2C, 0, 5, 2, true, false), // would jump beyond IF range
            NOP,
            NOP,
            NOP,
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);
        assert_eq!(
            program.to_wgsl(),
            Err(PicaShaderTranslationError::InvalidFlowTarget {
                index: 1,
                target: 5,
            })
        );
    }

    #[test]
    fn forward_jump_cannot_land_on_the_boundary_of_its_structured_range() {
        let code = [
            format3(0x27, 1, 4, 0),              // IFU then body ends at pc 4
            format2(0x2C, 0, 4, 2, true, false), // would jump to the IF boundary
            NOP,
            NOP,
            NOP,
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);
        assert_eq!(
            program.to_wgsl(),
            Err(PicaShaderTranslationError::InvalidFlowTarget {
                index: 1,
                target: 4,
            })
        );
    }

    #[test]
    fn nested_non_recursive_calls_expand_within_the_pica_call_stack_limit() {
        let code = [
            format2(0x24, 3, 6, 0, false, false), // outer CALL pc 6..9
            format1_unary(0x13, 2, V1),
            END,
            NOP,
            NOP,
            NOP,
            format2(0x24, 1, 10, 0, false, false), // nested CALL pc 10
            format1_unary(0x13, O1, V1),
            NOP,
            NOP,
            format1_unary(0x13, O0, V0),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("outputs[0].x = pica_10_result.x;"));
        assert!(wgsl.contains("outputs[1].x = pica_7_result.x;"));
        assert!(wgsl.contains("outputs[2].x = pica_1_result.x;"));

        let result = program.run(0, &inputs([7.0; 4], [9.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [7.0; 4]);
        assert_eq!(result.outputs[1], [9.0; 4]);
        assert_eq!(result.outputs[2], [9.0; 4]);
    }

    #[test]
    fn four_nested_non_recursive_calls_preserve_all_return_boundaries() {
        // Every subroutine has a trailing NOP, so no two scopes close together
        // and each return lands on the instruction after its CALL.
        let code = [
            format2(0x24, 2, 4, 0, false, false), // 0: main -> subroutine 1 [4, 6)
            format1_unary(0x13, O1, V1),          // 1: runs after every return
            END,                                  // 2
            NOP,                                  // 3
            format2(0x24, 2, 7, 0, false, false), // 4: subroutine 1 -> 2 [7, 9)
            NOP,                                  // 5
            NOP,                                  // 6
            format2(0x24, 2, 10, 0, false, false), // 7: subroutine 2 -> 3 [10, 12)
            NOP,                                  // 8
            NOP,                                  // 9
            format2(0x24, 2, 13, 0, false, false), // 10: subroutine 3 -> 4 [13, 15)
            NOP,                                  // 11
            NOP,                                  // 12
            format1_unary(0x13, O0, V0),          // 13
            NOP,                                  // 14
            END,                                  // 15
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("outputs[0].x = pica_13_result.x;"));
        assert!(wgsl.contains("outputs[1].x = pica_1_result.x;"));

        let result = program.run(0, &inputs([7.0; 4], [9.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [7.0; 4]);
        assert_eq!(result.outputs[1], [9.0; 4]);
    }

    #[test]
    fn four_calls_closing_together_reproduce_the_fourth_pop_hardware_bug() {
        // Each CALL is the last instruction of its parent, so all four scopes
        // close at once. Azahar (shader_interpreter.cpp) documents that the
        // fourth pop does not apply its return address: execution resumes at
        // pc 5 instead of 1 and the main program's MOV o1, v1 never runs.
        let code = [
            format2(0x24, 1, 4, 0, false, false), // main -> subroutine 1
            format1_unary(0x13, O1, V1),
            END,
            NOP,
            format2(0x24, 1, 6, 0, false, false), // subroutine 1 -> 2
            NOP,
            format2(0x24, 1, 8, 0, false, false), // subroutine 2 -> 3
            NOP,
            format2(0x24, 1, 10, 0, false, false), // subroutine 3 -> 4
            NOP,
            format1_unary(0x13, O0, V0),
            NOP,
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let result = program.run(0, &inputs([7.0; 4], [9.0; 4])).unwrap();
        assert_eq!(result.outputs[0], [7.0; 4]);
        assert_eq!(result.outputs[1], [0.0; 4]);

        // WGSL expansion cannot model the lost return, so it must refuse.
        assert_eq!(
            program.to_wgsl(),
            Err(PicaShaderTranslationError::FourthReturnHardwareBug { index: 8 })
        );
    }

    #[test]
    fn recursive_calls_are_rejected_before_generating_recursive_wgsl() {
        let code = [
            format2(0x24, 1, 4, 0, false, false), // CALL pc 4
            END,
            NOP,
            NOP,
            format2(0x24, 1, 4, 0, false, false), // recursive CALL to pc 4
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[], &[]);
        assert_eq!(
            program.to_wgsl(),
            Err(PicaShaderTranslationError::RecursiveCallUnsupported {
                index: 4,
                target: 4,
            })
        );
    }

    #[test]
    fn static_call_expansion_rejects_depth_beyond_the_hardware_stack() {
        let code = [
            format2(0x24, 1, 4, 0, false, false), // main -> subroutine 1
            END,
            NOP,
            NOP,
            format2(0x24, 1, 6, 0, false, false), // subroutine 1 -> 2
            NOP,
            format2(0x24, 1, 8, 0, false, false), // subroutine 2 -> 3
            NOP,
            format2(0x24, 1, 10, 0, false, false), // subroutine 3 -> 4
            NOP,
            format2(0x24, 1, 12, 0, false, false), // subroutine 4 -> 5 (depth 5)
            NOP,
            NOP,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[], &[]);
        assert_eq!(
            program.to_wgsl(),
            Err(PicaShaderTranslationError::CallDepthExceeded {
                index: 10,
                depth: 5,
            })
        );
    }

    #[test]
    fn calls_reject_subroutine_ranges_outside_uploaded_program_memory() {
        let program = PicaVertexShaderProgram::from_words(
            &[format2(0x24, 2, 2, 0, false, false), END],
            &[],
            &[],
        );
        assert_eq!(
            program.to_wgsl(),
            Err(PicaShaderTranslationError::InvalidFlowTarget {
                index: 0,
                target: 4,
            })
        );
    }

    #[test]
    fn nested_ifu_blocks_lower_recursively_to_valid_wgsl() {
        let code = [
            format3(0x27, 1, 7, 0), // outer IFU b0; else at pc 7
            format3(0x27, 1, 4, 1), // inner IFU b1; else at pc 4
            format1_unary(0x13, O0, V0),
            NOP,
            format1_unary(0x13, O1, V1),
            format1_unary(0x13, O2, V0),
            NOP,
            format1_unary(0x13, 3, V1),
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert_eq!(wgsl.matches("if ((constants.boolean_uniforms").count(), 2);
        assert!(wgsl.contains("outputs[0].x = pica_2_result.x;"));
        assert!(wgsl.contains("outputs[1].x = pica_4_result.x;"));
        assert!(wgsl.contains("outputs[2].x = pica_5_result.x;"));
        assert!(wgsl.contains("outputs[3].x = pica_7_result.x;"));
    }

    #[test]
    fn ifu_uses_the_last_boolean_uniform_in_the_hardware_bank() {
        // Format 3 stores the uniform index in a four-bit field (b0..b15).
        let program =
            PicaVertexShaderProgram::from_words(&[format3(0x27, 0, 1, 15), END], &[], &[]);
        let wgsl = program.to_wgsl().unwrap();

        validate_generated_wgsl(&wgsl);
        assert!(wgsl.contains("constants.boolean_uniforms & (1u << 15u)"));
    }

    #[test]
    fn wgsl_translation_is_cached_across_runtime_snapshots() {
        let program = PicaVertexShaderProgram::from_words(
            &[format1_unary(0x13, O0, V0), END],
            &[plain_descriptor(0b1111)],
            &[[1.0; 4]; 96],
        );
        let first = program.to_wgsl_shared().unwrap();
        let runtime_snapshot =
            program
                .clone()
                .with_runtime_state(vec![[9.0; 4]; 96], 0x8001, [[1, 2, 3, 4]; 4]);
        let second = runtime_snapshot.to_wgsl_shared().unwrap();

        assert!(std::sync::Arc::ptr_eq(&first, &second));
        let copied_source = runtime_snapshot.to_wgsl().unwrap();
        assert_eq!(first.as_ref(), copied_source.as_str());
    }

    #[test]
    fn litp_lowers_to_valid_wgsl_with_reference_component_rules() {
        let code = [format1_unary(0x07, O0, V0), END]; // LITP o0, v0
        let program = PicaVertexShaderProgram::from_words(&code, &[plain_descriptor(0b1111)], &[]);

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert!(wgsl.contains("pica_max(pica_0_a.x, 0.0)"));
        assert!(wgsl.contains("pica_max(pica_min(pica_0_a.y, 127.99609), -127.99609)"));
        assert!(wgsl.contains("0.0, pica_max(pica_0_a.w, 0.0)"));
        assert!(wgsl.contains("fn pica_max(a: f32, b: f32)"));
        assert!(wgsl.contains("fn pica_min(a: f32, b: f32)"));
    }

    #[test]
    fn mova_and_relative_constants_lower_to_valid_wgsl() {
        let code = [
            format1_unary(0x12, 0, V0),              // MOVA a0.xy, v0
            format1_unary(0x13, O0, C0) | (1 << 19), // MOV o0, c0[a0.x]
            END,
        ];
        let program = PicaVertexShaderProgram::from_words(
            &code,
            &[plain_descriptor(0b1111)],
            &[[0.0; 4]; 96],
        );

        let wgsl = program.to_wgsl().unwrap();
        validate_generated_wgsl(&wgsl);

        assert!(wgsl.contains("address_registers[0] = pica_to_i32(pica_0_a.x);"));
        assert!(wgsl.contains("address_registers[1] = pica_to_i32(pica_0_a.y);"));
        assert!(wgsl.contains("pica_read_constant(constants, 0, address_registers[0])"));
        assert!(
            wgsl.contains(
                "let bounded_offset = select(0, offset, offset >= -128 && offset <= 127);"
            )
        );
    }

    #[test]
    fn wgsl_lowering_rejects_loop_and_relative_constants() {
        let flow = PicaVertexShaderProgram::from_words(&[format3(0x29, 0, 1, 0), END], &[], &[]);
        assert_eq!(
            flow.to_wgsl(),
            Err(PicaShaderTranslationError::UnsupportedOpcode {
                index: 0,
                opcode: PicaShaderOpcode::Loop,
            })
        );

        // aL is only valid when LOOP state has been lowered.
        let relative_constant = (0x00 << 26) | (O0 << 21) | (3 << 19) | (0x20 << 12) | (V1 << 7);
        let relative = PicaVertexShaderProgram::from_words(
            &[relative_constant, END],
            &[plain_descriptor(0b1111)],
            &[],
        );
        assert_eq!(
            relative.to_wgsl(),
            Err(PicaShaderTranslationError::RelativeAddressingUnsupported {
                index: 0,
                register: 0x20,
                address_index: 3,
            })
        );
    }

    #[test]
    fn wgsl_lowering_rejects_missing_descriptors_and_missing_end() {
        let missing_descriptor =
            PicaVertexShaderProgram::from_words(&[format1_unary(0x13, O0, V0), END], &[], &[]);
        assert_eq!(
            missing_descriptor.to_wgsl(),
            Err(PicaShaderTranslationError::DescriptorNotUploaded {
                index: 0,
                descriptor: 0,
            })
        );

        let missing_end = PicaVertexShaderProgram::from_words(
            &[format1_unary(0x13, O0, V0)],
            &[plain_descriptor(0b1111)],
            &[],
        );
        assert_eq!(
            missing_end.to_wgsl(),
            Err(PicaShaderTranslationError::MissingEndInstruction)
        );
    }

    #[test]
    fn snapshot_of_an_empty_gpu_reports_missing_code() {
        let program = Pica200::new().vertex_shader_program();
        assert_eq!(
            program.run(0, &inputs([0.0; 4], [0.0; 4])),
            Err(PicaShaderExecError::InstructionNotUploaded { index: 0 })
        );
    }
}

/// Snapshot of the separately uploaded PICA geometry shader and its input/output routing.
#[derive(Clone, Debug)]
pub struct PicaGeometryShaderProgram {
    program: PicaVertexShaderProgram,
    config: PicaGeometryShaderConfig,
}

impl PicaGeometryShaderProgram {
    /// Creates a geometry shader from uploaded words and an explicit hardware configuration.
    pub fn from_words(
        code: &[u32],
        descriptors: &[u32],
        uniforms: &[[f32; 4]],
        config: PicaGeometryShaderConfig,
    ) -> Self {
        Self {
            program: PicaVertexShaderProgram::from_words(code, descriptors, uniforms),
            config,
        }
    }

    pub const fn config(&self) -> PicaGeometryShaderConfig {
        self.config
    }

    /// Returns the immutable uploaded geometry-shader program snapshot.
    pub fn program(&self) -> &PicaVertexShaderProgram {
        &self.program
    }

    /// Runs a point-mode batch of guest output attributes through the geometry shader.
    pub fn run(
        &self,
        input_attributes: &[[f32; 4]],
    ) -> Result<PicaGeometryShaderOutput, PicaShaderExecError> {
        if !self.config.program_upload_complete {
            return Err(PicaShaderExecError::GeometryShaderProgramNotReady);
        }
        if !self.config.is_geometry_shader_mode() {
            return Err(PicaShaderExecError::GeometryShaderModeNotSelected {
                mode: self.config.shader_mode_raw,
            });
        }
        if self.config.input_to_uniform_raw != 0 {
            return Err(PicaShaderExecError::UnsupportedGeometryInputMode {
                input_to_uniform: self.config.input_to_uniform_raw,
            });
        }
        let expected = usize::from(self.config.input_attribute_count);
        if input_attributes.len() != expected {
            return Err(PicaShaderExecError::GeometryShaderInputCountMismatch {
                expected,
                actual: input_attributes.len(),
            });
        }

        let mut inputs = [[0.0; 4]; SHADER_INPUT_REGISTERS];
        for (attribute, value) in input_attributes.iter().copied().enumerate() {
            let register = self
                .config
                .input_register_for_attribute(attribute)
                .expect("validated geometry input attribute count");
            inputs[usize::from(register)] = value;
        }
        self.program.run_geometry(
            usize::from(self.config.entry_point),
            &inputs,
            self.config.output_register_mask,
        )
    }

    /// Runs fixed/variable geometry input buffered through the guest c0-c95 bank.
    pub fn run_with_uniforms(
        &self,
        uniforms: &[[f32; 4]],
    ) -> Result<PicaGeometryShaderOutput, PicaShaderExecError> {
        if !self.config.program_upload_complete {
            return Err(PicaShaderExecError::GeometryShaderProgramNotReady);
        }
        if !self.config.is_geometry_shader_mode() {
            return Err(PicaShaderExecError::GeometryShaderModeNotSelected {
                mode: self.config.shader_mode_raw,
            });
        }
        if self.config.input_to_uniform_raw != 1 {
            return Err(PicaShaderExecError::UnsupportedGeometryInputMode {
                input_to_uniform: self.config.input_to_uniform_raw,
            });
        }
        if uniforms.len() != GSH_FLOAT_UNIFORM_COUNT {
            return Err(PicaShaderExecError::GeometryUniformCountMismatch {
                expected: GSH_FLOAT_UNIFORM_COUNT,
                actual: uniforms.len(),
            });
        }

        self.program.run_geometry_with_uniforms(
            usize::from(self.config.entry_point),
            uniforms,
            self.config.output_register_mask,
        )
    }
}

impl Pica200 {
    /// Snapshots the independent geometry shader program, descriptors and uniforms.
    pub fn geometry_shader_program(&self) -> PicaGeometryShaderProgram {
        let shared = self.geometry_shader_uses_shared_configuration();
        let integer_register = if shared {
            REG_VSH_INTUNIFORM_I0
        } else {
            REG_GSH_INTUNIFORM_I0
        };
        let boolean_register = if shared {
            REG_VSH_BOOLUNIFORM
        } else {
            REG_GSH_BOOLUNIFORM
        };
        let integer_uniforms = std::array::from_fn(|index| {
            self.register(integer_register + index as u16)
                .unwrap_or(0)
                .to_le_bytes()
        });
        let static_program = {
            let mut cache = self.geometry_shader_program_cache.borrow_mut();
            if cache.is_none() {
                *cache = Some(PicaVertexShaderProgram::new(
                    (0..GSH_CODE_TRANSFER_WORDS)
                        .map(|index| self.geometry_shader_instruction(index))
                        .collect(),
                    (0..GSH_OPDESC_TRANSFER_WORDS)
                        .map(|index| self.geometry_shader_operand_descriptor(index))
                        .collect(),
                    vec![[0.0; 4]; GSH_FLOAT_UNIFORM_COUNT],
                ));
            }
            cache
                .as_ref()
                .expect("the geometry shader cache was initialized above")
                .clone()
        };
        let uniforms = (0..GSH_FLOAT_UNIFORM_COUNT)
            .map(|index| self.geometry_shader_uniform(index).unwrap_or([0.0; 4]))
            .collect();
        let program = static_program.with_runtime_state(
            uniforms,
            self.register(boolean_register).unwrap_or(0) as u16,
            integer_uniforms,
        );
        PicaGeometryShaderProgram {
            program,
            config: self.geometry_shader_config(),
        }
    }
}
