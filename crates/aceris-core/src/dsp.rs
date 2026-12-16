//! High-level emulation of the 3DS audio DSP (`dsp::DSP`).
//!
//! This module combines an HLE audio engine with the guest-visible DSP RAM
//! contract. The DSP service's `LoadComponent` path validates a caller-provided
//! DSP1 segment table and its SHA-256 digests. Like Azahar's HLE, Aceris does not
//! authenticate the RSA signature, execute the DSP program, or copy its segments
//! into the mapped 0x80000-byte DSP RAM at `0x1FF00000`.
//! Audio is modelled through the shared memory protocol used by `ndsp`. Each DSP frame (160 stereo samples at about
//! 32728 Hz) the HLE engine picks the bank with the newer frame counter, applies
//! the dirty configuration, mixes up to 24 voices (PCM8, PCM16, DSP-ADPCM mono)
//! with selectable polyphase/linear/zero-order interpolation, per-voice simple/biquad filters, three mixers
//! (front/rear gains with per-frame gain ramps, auxiliary returns and delay
//! feedback, mono/stereo output), writes voice status and final samples back,
//! and queues the output for the frontend.
//!
//! All layouts come from public documentation and open-source emulators
//! (Azahar's `shared_memory.h`, libctru's `ndsp`). NOTHING here is verified on
//! hardware or against retail games. Not modelled: exact cross-buffer interpolation
//! carry semantics, reverb, surround, the compressor, stereo
//! ADPCM and the capture path. AAC decoding is handled by `dsp_aac` over the
//! binary pipe.

use std::collections::VecDeque;

mod polyphase;

use crate::gpu::GpuPhysicalMemory;
use crate::loader::ncsd::process::SharedMemoryBacking;

/// Size of the DSP RAM block.
pub const DSP_RAM_SIZE: usize = 0x80000;
/// Guest address where the kernel maps DSP RAM.
pub const DSP_RAM_GUEST_BASE: u32 = 0x1FF0_0000;
/// Stereo samples produced per DSP frame.
pub const SAMPLES_PER_FRAME: usize = 160;
/// Number of mixer voices.
pub const SOURCE_COUNT: usize = 24;
/// Nominal output rate in Hz.
pub const SAMPLE_RATE_HZ: f64 = 32_728.498_046_875;
/// Duration of one DSP frame in nanoseconds (160 / 32728.498 Hz).
pub const FRAME_PERIOD_NS: u64 = 4_888_706;
/// Pipe-interrupt type and pipe number libctru registers an event for.
pub const INTERRUPT_PIPE: u32 = 2;
/// Audio pipe index.
pub const AUDIO_PIPE: u32 = 2;
/// Pipe carrying AAC decode requests and replies.
pub const BINARY_PIPE: u32 = 3;
/// DSP interrupt types used by RegisterInterruptEvents.
pub const INTERRUPT_ZERO: u32 = 0;

/// DSP1 component validation rules used by the DSP service HLE.
const DSP_FIRMWARE_HEADER_SIZE: usize = 0x300;
const DSP_FIRMWARE_SEGMENT_TABLE_OFFSET: usize = 0x120;
const DSP_FIRMWARE_SEGMENT_RECORD_SIZE: usize = 0x30;
const DSP_FIRMWARE_MAX_SEGMENTS: usize = 10;
const DSP_FIRMWARE_MAX_SIZE: usize = 0x10_0000;

/// A DSP1 component that fails the public DSP service's structural/hash checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DspFirmwareError {
    Truncated,
    InvalidMagic,
    InvalidDeclaredSize,
    InvalidSegmentCount,
    InvalidSegmentSourceRange { index: u8 },
    InvalidSegmentDestination { index: u8 },
    InvalidSegmentType(u8),
    SegmentHashMismatch { index: u8 },
}

impl std::fmt::Display for DspFirmwareError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => {
                formatter.write_str("DSP1 component is shorter than its fixed header")
            }
            Self::InvalidMagic => formatter.write_str("DSP1 component has an invalid magic"),
            Self::InvalidDeclaredSize => formatter.write_str("DSP1 component size is invalid"),
            Self::InvalidSegmentCount => {
                formatter.write_str("DSP1 segment count is outside 1..=10")
            }
            Self::InvalidSegmentSourceRange { index } => {
                write!(formatter, "DSP1 segment {index} exceeds the component")
            }
            Self::InvalidSegmentDestination { index } => write!(
                formatter,
                "DSP1 segment {index} has an invalid DSP word address"
            ),
            Self::InvalidSegmentType(kind) => {
                write!(formatter, "DSP1 segment has unsupported memory type {kind}")
            }
            Self::SegmentHashMismatch { index } => {
                write!(formatter, "DSP1 segment {index} SHA-256 mismatch")
            }
        }
    }
}

impl std::error::Error for DspFirmwareError {}

fn dsp_firmware_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Applies the DSP service's DSP1 structural and segment-digest checks.
///
/// The HLE does not authenticate the RSA signature and does not execute or
/// copy firmware segments into the guest DSP RAM.
fn validate_dsp_firmware_component(bytes: &[u8]) -> Result<(), DspFirmwareError> {
    if bytes.len() < DSP_FIRMWARE_HEADER_SIZE {
        return Err(DspFirmwareError::Truncated);
    }
    if bytes.get(0x100..0x104) != Some(&b"DSP1"[..]) {
        return Err(DspFirmwareError::InvalidMagic);
    }
    let declared_size = usize::try_from(dsp_firmware_u32(bytes, 0x104))
        .map_err(|_| DspFirmwareError::InvalidDeclaredSize)?;
    if declared_size != bytes.len() || declared_size >= DSP_FIRMWARE_MAX_SIZE {
        return Err(DspFirmwareError::InvalidDeclaredSize);
    }
    let segment_count = usize::from(bytes[0x10E]);
    if !(1..=DSP_FIRMWARE_MAX_SEGMENTS).contains(&segment_count) {
        return Err(DspFirmwareError::InvalidSegmentCount);
    }
    for index in 0..segment_count {
        let record = DSP_FIRMWARE_SEGMENT_TABLE_OFFSET + index * DSP_FIRMWARE_SEGMENT_RECORD_SIZE;
        let file_offset = u64::from(dsp_firmware_u32(bytes, record));
        let address_words = dsp_firmware_u32(bytes, record + 4);
        let size_bytes = u64::from(dsp_firmware_u32(bytes, record + 8));
        let memory_type = bytes[record + 15];
        if file_offset.saturating_add(size_bytes) > bytes.len() as u64 {
            return Err(DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 });
        }
        if memory_type > 3 {
            return Err(DspFirmwareError::InvalidSegmentType(memory_type));
        }
        let address_limit = if memory_type == 0 {
            0x20_000u64
        } else {
            0x10_000u64
        };
        let end_words = u64::from(address_words).saturating_add(size_bytes / 2);
        if u64::from(address_words) >= address_limit || end_words > address_limit {
            return Err(DspFirmwareError::InvalidSegmentDestination { index: index as u8 });
        }
        let start = usize::try_from(file_offset)
            .map_err(|_| DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
        let end = usize::try_from(file_offset + size_bytes)
            .map_err(|_| DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
        let actual_hash =
            crate::loader::ncsd::ncch::romfs::sha256::Sha256::digest(&bytes[start..end])
                .map_err(|_| DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
        if &bytes[record + 16..record + 48] != actual_hash.as_slice() {
            return Err(DspFirmwareError::SegmentHashMismatch { index: index as u8 });
        }
    }
    Ok(())
}

const REGION_OFFSETS: [usize; 2] = [0x50000, 0x70000];
const REGION_SIZE: usize = 0x8000;

const OFF_DSP_STATUS: usize = 0x0800;
const OFF_FINAL_SAMPLES: usize = 0x0A80;
const OFF_SOURCE_STATUSES: usize = 0x0D00;
const OFF_DSP_CONFIGURATION: usize = 0x2860;
const OFF_INTERMEDIATE_MIX_SAMPLES: usize = 0x2924;
const OFF_SOURCE_CONFIGURATIONS: usize = 0x3D24;
const OFF_ADPCM_COEFFICIENTS: usize = 0x4F24;
const OFF_FRAME_COUNTER: usize = 0x7FFE;

/// Region offsets reported through pipe 2, in libctru's `ndspVars` order.
const PIPE_STRUCT_OFFSETS: [usize; 15] = [
    OFF_FRAME_COUNTER,
    OFF_SOURCE_CONFIGURATIONS,
    OFF_SOURCE_STATUSES,
    OFF_ADPCM_COEFFICIENTS,
    OFF_DSP_CONFIGURATION,
    OFF_DSP_STATUS,
    OFF_FINAL_SAMPLES,
    0x2924, // intermediate_mix_samples
    0x0E20, // compressor
    0x0820, // dsp_debug
    0x5224,
    0x5424,
    0x55A4,
    0x58A4,
    0x58B8,
];

const SOURCE_CONFIG_SIZE: usize = 192;
const SOURCE_STATUS_SIZE: usize = 12;
const MAX_BUFFER_SAMPLES: u32 = 0x0010_0000;
const MAX_QUEUED_OUTPUT_FRAMES: usize = 16_384;

/// Converts a DSP word address to the guest address of the same byte.
pub const fn convert_dsp_address(dsp_address: u32) -> u32 {
    dsp_address
        .wrapping_mul(2)
        .wrapping_add(DSP_RAM_GUEST_BASE + 0x40000)
}

/// Encodes a value in the DSP's swapped-halves 32-bit format.
pub const fn encode_u32_dsp(value: u32) -> u32 {
    value.rotate_left(16)
}

/// Decodes the DSP's swapped-halves 32-bit format.
pub const fn decode_u32_dsp(raw: u32) -> u32 {
    raw.rotate_left(16)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Format {
    #[default]
    Pcm8,
    Pcm16,
    Adpcm,
}

#[derive(Clone, Debug)]
struct QueuedBuffer {
    physical_address: u32,
    length: u32,
    adpcm_yn: [i16; 2],
    adpcm_dirty: bool,
    looping: bool,
    /// True for one of the four queued slots; false for the embedded buffer.
    from_queue: bool,
    /// An optional guest play position attached to an embedded buffer update.
    play_position: Option<u32>,
    id: u16,
    format: Format,
    stereo: bool,
}

#[derive(Clone, Debug)]
struct BufferQueue {
    slots: [Option<QueuedBuffer>; 4],
    next: usize,
}

impl Default for BufferQueue {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            next: 0,
        }
    }
}

impl BufferQueue {
    fn clear(&mut self) {
        self.slots.fill(None);
        self.next = 0;
    }

    /// Clears queued entries without changing the next ring slot.
    fn clear_slots(&mut self) {
        self.slots.fill(None);
    }

    fn set_slot(&mut self, slot: usize, buffer: QueuedBuffer) {
        if let Some(entry) = self.slots.get_mut(slot) {
            *entry = Some(buffer);
        }
    }

    fn has_next(&self) -> bool {
        self.slots[self.next].is_some()
    }

    fn take_next(&mut self) -> Option<QueuedBuffer> {
        let buffer = self.slots[self.next].take()?;
        self.next = (self.next + 1) % self.slots.len();
        Some(buffer)
    }

    fn len(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }
}

#[derive(Clone, Debug)]
struct Playing {
    frames: Vec<[i16; 2]>,
    /// Guest-visible logical length; never exceeds the samples decoded at queue time.
    logical_length: usize,
    looping: bool,
    /// Source position in unsigned 8.24 fixed point, as in the DSP interpolator.
    position: u64,
    /// Three samples present before this buffer began, oldest to newest.
    interpolation_history: [[i16; 2]; 3],
    /// Number of decoded samples already moved into the source's rolling history.
    history_cursor: usize,
}

/// Per-voice IIR filters applied to each interpolated sample, simple filter
/// first and biquad second. Coefficients are signed fixed point: 15 fractional
/// bits for the simple filter, 14 for the biquad; feedback terms are stored
/// pre-negated, so both recurrences add them. State is kept per channel.
#[derive(Clone, Copy, Debug)]
struct SourceFilters {
    simple_enabled: bool,
    biquad_enabled: bool,
    simple_b0: i32,
    simple_a1: i32,
    simple_y1: [i32; 2],
    biquad: [i32; 5], // b0, b1, b2, a1, a2
    biquad_x: [[i32; 2]; 2],
    biquad_y: [[i32; 2]; 2],
}

impl Default for SourceFilters {
    fn default() -> Self {
        Self {
            simple_enabled: false,
            biquad_enabled: false,
            simple_b0: 1 << 15,
            simple_a1: 0,
            simple_y1: [0; 2],
            biquad: [1 << 14, 0, 0, 0, 0],
            biquad_x: [[0; 2]; 2],
            biquad_y: [[0; 2]; 2],
        }
    }
}

impl SourceFilters {
    /// Turning a filter off also clears its history and restores passthrough.
    fn enable(&mut self, simple: bool, biquad: bool) {
        let keep = (self.simple_b0, self.simple_a1, self.biquad);
        if !simple {
            self.simple_y1 = [0; 2];
            self.simple_b0 = 1 << 15;
            self.simple_a1 = 0;
        }
        if !biquad {
            self.biquad_x = [[0; 2]; 2];
            self.biquad_y = [[0; 2]; 2];
            self.biquad = [1 << 14, 0, 0, 0, 0];
        }
        let _ = keep;
        self.simple_enabled = simple;
        self.biquad_enabled = biquad;
    }

    fn active(&self) -> bool {
        self.simple_enabled || self.biquad_enabled
    }

    fn process(&mut self, input: [i16; 2]) -> [i16; 2] {
        let mut sample = input;
        if self.simple_enabled {
            for (channel, value) in sample.iter_mut().enumerate() {
                let out = (self.simple_b0 * i32::from(*value)
                    + self.simple_a1 * self.simple_y1[channel])
                    >> 15;
                let out = out.clamp(-32768, 32767);
                self.simple_y1[channel] = out;
                *value = out as i16;
            }
        }
        if self.biquad_enabled {
            let [b0, b1, b2, a1, a2] = self.biquad;
            for (channel, value) in sample.iter_mut().enumerate() {
                let x0 = i32::from(*value);
                let out = (b0 * x0
                    + b1 * self.biquad_x[0][channel]
                    + b2 * self.biquad_x[1][channel]
                    + a1 * self.biquad_y[0][channel]
                    + a2 * self.biquad_y[1][channel])
                    >> 14;
                let out = out.clamp(-32768, 32767);
                self.biquad_x[1][channel] = self.biquad_x[0][channel];
                self.biquad_x[0][channel] = x0;
                self.biquad_y[1][channel] = self.biquad_y[0][channel];
                self.biquad_y[0][channel] = out;
                *value = out as i16;
            }
        }
        sample
    }
}

#[derive(Clone)]
struct Source {
    enabled: bool,
    format: Format,
    stereo: bool,
    /// DSP input-samples-per-output-sample step in unsigned 8.24 fixed point.
    rate_step: u32,
    /// DSP interpolation mode: 0 polyphase, 1 linear, 2 zero-order hold.
    interpolation_mode: u8,
    /// One of the three DSP firmware polyphase coefficient tables (0..=2).
    polyphase_table: u8,
    /// Three historical stereo samples ordered oldest to newest (x[n-3]..x[n-1]).
    interpolation_history: [[i16; 2]; 3],
    /// Target gains per mixer: front-left, front-right, rear-left, rear-right.
    gain: [[f32; 4]; 3],
    /// Previous gains used as the start of the current frame's linear ramp.
    gain_ramp_start: [[f32; 4]; 3],
    /// A gain update ramps from its previous value over one complete DSP frame.
    gain_ramp_active: [bool; 3],
    filters: SourceFilters,
    coefficients: [i16; 16],
    queue: BufferQueue,
    /// Embedded buffers preempt the current buffer and are consumed before queued slots.
    embedded_buffer_pending: Option<QueuedBuffer>,
    playing: Option<Playing>,
    adpcm_yn: [i16; 2],
    sync_count: u16,
    current_buffer_id: u16,
    last_buffer_id: u16,
    buffer_id_dirty: bool,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            enabled: false,
            format: Format::Pcm8,
            stereo: false,
            rate_step: 1 << 24,
            interpolation_mode: 0,
            polyphase_table: 0,
            interpolation_history: [[0; 2]; 3],
            gain: [[0.0; 4]; 3],
            gain_ramp_start: [[0.0; 4]; 3],
            gain_ramp_active: [false; 3],
            filters: SourceFilters::default(),
            coefficients: [0; 16],
            queue: BufferQueue::default(),
            embedded_buffer_pending: None,
            playing: None,
            adpcm_yn: [0; 2],
            sync_count: 0,
            current_buffer_id: 0,
            last_buffer_id: 0,
            buffer_id_dirty: false,
        }
    }
}

#[derive(Clone, Debug)]
struct DspSleepSnapshot {
    ram: Vec<u8>,
    sources: Vec<Source>,
    master_volume: f32,
    aux_return_volume: [f32; 2],
    aux_bus_enable: [bool; 2],
    delay_effects: [DelayEffect; 2],
    output_format: u16,
}

/// One DSP HLE delay line. The application-provided work-buffer address is
/// not needed by HLE; state is maintained in this bounded host-side buffer.
#[derive(Clone, Debug, Default)]
struct DelayEffect {
    enabled: bool,
    delay_output: Vec<[f32; 4]>,
    delay_position: usize,
    last_output: [f32; 4],
    g: f32,
    a: f32,
    b: f32,
}

impl DelayEffect {
    const MAX_DELAY_SAMPLES: usize = 4 * SAMPLE_RATE_HZ as usize;

    fn reset(&mut self) {
        self.enabled = false;
        self.delay_output.clear();
        self.delay_position = 0;
        self.last_output = [0.0; 4];
        self.g = 0.0;
        self.a = 0.0;
        self.b = 0.0;
    }

    /// Parses one 20-byte DSP delay-effect record when its dirty word is set.
    fn parse_config(&mut self, bank: &[u8], offset: usize) {
        if read_u16(bank, offset) == 0 {
            return;
        }
        if read_u16(bank, offset + 2) == 0 {
            self.reset();
            return;
        }

        let requested = usize::from(read_u16(bank, offset + 12)).saturating_mul(SAMPLES_PER_FRAME);
        if requested == 0 {
            self.reset();
            return;
        }
        let samples = requested.min(Self::MAX_DELAY_SAMPLES);
        if samples != self.delay_output.len() {
            let mut buffer = Vec::new();
            if buffer.try_reserve_exact(samples).is_err() {
                self.reset();
                return;
            }
            buffer.resize(samples, [0.0; 4]);
            self.delay_output = buffer;
            self.delay_position = 0;
            self.last_output = [0.0; 4];
        }

        const Q7_SCALE: f32 = 1.0 / 128.0;
        self.g = (read_u16(bank, offset + 14) as i16) as f32 * Q7_SCALE;
        self.a = (read_u16(bank, offset + 16) as i16) as f32 * Q7_SCALE;
        self.b = (read_u16(bank, offset + 18) as i16) as f32 * Q7_SCALE;
        self.enabled = true;
    }

    fn process_frame(&mut self, frame: &mut [[f32; 4]; SAMPLES_PER_FRAME]) {
        if !self.enabled || self.delay_output.is_empty() {
            return;
        }
        let samples = self.delay_output.len();
        for (sample_index, channels) in frame.iter_mut().enumerate() {
            let position = (self.delay_position + sample_index) % samples;
            for channel in 0..4 {
                let input = channels[channel];
                let delayed = self.delay_output[position][channel];
                let output = self.b * self.last_output[channel] + self.a * delayed;
                self.delay_output[position][channel] = input - self.g * output;
                self.last_output[channel] = output;
                channels[channel] = output.clamp(i32::MIN as f32, i32::MAX as f32) as i32 as f32;
            }
        }
        self.delay_position = (self.delay_position + SAMPLES_PER_FRAME) % samples;
    }
}

/// Events produced by one virtual DSP audio-frame tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DspFrameEvents {
    /// The DSP has updated the audio pipe's shared-memory addresses or frame.
    pub audio_pipe: bool,
    /// The delayed sleep-completion event (interrupt type Zero).
    pub zero: bool,
}

/// HLE DSP: shared RAM, pipes, voices and the output sample queue.
#[derive(Debug)]
pub struct Dsp {
    ram: SharedMemoryBacking,
    pipe2: VecDeque<u8>,
    /// Replies to binary-pipe (AAC) requests.
    pipe3: VecDeque<u8>,
    aac: super::dsp_aac::SymphoniaBackend,
    running: bool,
    /// DSP1 LLE startup flag; HLE does not execute firmware and ignores it.
    sleep_pending: bool,
    sleep_reply_frames: u8,
    sleep_backup: Option<DspSleepSnapshot>,
    sources: Vec<Source>,
    master_volume: f32,
    /// Return volumes for the two auxiliary mixers.
    aux_return_volume: [f32; 2],
    /// Whether AUX return samples are read from the shared intermediate buffers.
    aux_bus_enable: [bool; 2],
    delay_effects: [DelayEffect; 2],
    /// 0 mono, 1 stereo, 2 surround (downmixed like stereo).
    output_format: u16,
    output: VecDeque<i16>,
    frame_accumulator_ns: u64,
    frames_mixed: u64,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("enabled", &self.enabled)
            .field("queued", &self.queue.len())
            .finish()
    }
}

impl Dsp {
    /// Allocates DSP RAM and resets all state.
    pub fn new() -> std::result::Result<Self, String> {
        Ok(Self {
            ram: SharedMemoryBacking::zeroed(DSP_RAM_SIZE)?,
            pipe2: VecDeque::new(),
            pipe3: VecDeque::new(),
            aac: super::dsp_aac::SymphoniaBackend::default(),
            running: false,
            sleep_pending: false,
            sleep_reply_frames: 0,
            sleep_backup: None,
            sources: vec![Source::default(); SOURCE_COUNT],
            master_volume: 1.0,
            aux_return_volume: [0.0; 2],
            aux_bus_enable: [false; 2],
            delay_effects: [DelayEffect::default(), DelayEffect::default()],
            output_format: 1,
            output: VecDeque::new(),
            frame_accumulator_ns: 0,
            frames_mixed: 0,
        })
    }

    /// The DSP RAM backing (map it at [`DSP_RAM_GUEST_BASE`]).
    pub fn ram(&self) -> &SharedMemoryBacking {
        &self.ram
    }

    /// Validates a DSP1 component at the HLE service boundary.
    ///
    /// Azahar's DSP HLE accepts a valid component but does not execute its
    /// program or copy its segments into DSP RAM. Program/data masks are for
    /// the hardware firmware loader and have no effect in this HLE.
    pub fn load_component(
        &mut self,
        firmware: &[u8],
        _program_mask: u16,
        _data_mask: u16,
    ) -> Result<(), DspFirmwareError> {
        validate_dsp_firmware_component(firmware)
    }

    /// Returns the guest-visible DSP data-register value for the HLE contract.
    ///
    /// Azahar's HLE exposes register 0 as the DSP power/sleep status. The
    /// DSP1 recv_data_on_start flag belongs to the LLE firmware-startup
    /// handshake, where actual DSP instructions are executed; it must not be
    /// faked by returning 1 from all three HLE registers.
    pub fn recv_data(&self, register_number: u32) -> Option<u16> {
        if register_number != 0 {
            return None;
        }
        Some(u16::from(
            !self.running || self.sleep_pending || self.sleep_reply_frames != 0,
        ))
    }

    /// Returns whether HLE RecvData(0) can complete without waiting for sleep.
    pub fn recv_data_is_ready(&self, register_number: u32) -> Option<bool> {
        if register_number != 0 {
            return None;
        }
        Some(!self.sleep_pending && self.sleep_reply_frames == 0)
    }

    /// HLE does not execute DSP firmware, so UnloadComponent is a no-op.
    pub fn unload_component(&mut self) {}

    /// Whether a DSP audio tick must be scheduled, including deferred sleep.
    pub fn needs_frame_tick(&self) -> bool {
        self.running || self.sleep_pending || self.sleep_reply_frames != 0
    }

    fn reset_pipes(&mut self) {
        self.pipe2.clear();
        self.pipe3.clear();
    }

    fn write_audio_struct_addresses(&mut self) {
        self.pipe2.clear();
        self.pipe2
            .extend((PIPE_STRUCT_OFFSETS.len() as u16).to_le_bytes());
        for offset in PIPE_STRUCT_OFFSETS {
            let address = 0x8000 + (offset as u16) / 2;
            self.pipe2.extend(address.to_le_bytes());
        }
    }

    fn reset_for_initialize(&mut self) {
        // Clear RAM in small chunks to avoid a 512 KiB temporary on the stack.
        const ZERO_CHUNK: [u8; 4096] = [0; 4096];
        for offset in (0..DSP_RAM_SIZE).step_by(ZERO_CHUNK.len()) {
            let _ = self.ram.write_bytes(offset, &ZERO_CHUNK);
        }
        for source in &mut self.sources {
            *source = Source::default();
        }
        self.master_volume = 1.0;
        self.aux_return_volume = [0.0; 2];
        self.aux_bus_enable = [false; 2];
        self.delay_effects = [DelayEffect::default(), DelayEffect::default()];
        self.output_format = 1;
        self.output.clear();
        self.frame_accumulator_ns = 0;
        self.frames_mixed = 0;
        self.sleep_pending = false;
        self.sleep_reply_frames = 0;
        self.sleep_backup = None;
        self.reset_pipes();
        self.aac = super::dsp_aac::SymphoniaBackend::default();
    }

    fn save_sleep_state(&mut self) {
        let mut ram = vec![0u8; DSP_RAM_SIZE];
        let _ = self.ram.read_bytes(0, &mut ram);
        self.sleep_backup = Some(DspSleepSnapshot {
            ram,
            sources: self.sources.clone(),
            master_volume: self.master_volume,
            aux_return_volume: self.aux_return_volume,
            aux_bus_enable: self.aux_bus_enable,
            delay_effects: self.delay_effects.clone(),
            output_format: self.output_format,
        });
    }

    fn finish_pending_sleep(&mut self) -> bool {
        if !self.sleep_pending {
            return false;
        }
        self.sleep_pending = false;
        self.save_sleep_state();
        self.running = false;
        self.write_audio_struct_addresses();
        true
    }

    fn restore_sleep_state(&mut self) {
        if let Some(snapshot) = self.sleep_backup.take() {
            let _ = self.ram.write_bytes(0, &snapshot.ram);
            self.sources = snapshot.sources;
            self.master_volume = snapshot.master_volume;
            self.aux_return_volume = snapshot.aux_return_volume;
            self.output_format = snapshot.output_format;
            self.aux_bus_enable = snapshot.aux_bus_enable;
            self.delay_effects = snapshot.delay_effects;
        }
        self.reset_pipes();
        self.aac = super::dsp_aac::SymphoniaBackend::default();
        self.output.clear();
        self.frame_accumulator_ns = 0;
    }

    /// Advances one emulated DSP audio tick. Sleep is deferred to the next
    /// tick; completion is reported after two further ticks.
    pub fn process_frame(&mut self, physical: &GpuPhysicalMemory) -> DspFrameEvents {
        let mut events = DspFrameEvents::default();
        if self.sleep_pending {
            events.audio_pipe = self.finish_pending_sleep();
            self.sleep_reply_frames = 2;
        } else if self.sleep_reply_frames != 0 {
            self.sleep_reply_frames -= 1;
            if self.sleep_reply_frames == 0 {
                events.zero = true;
            }
        }

        if self.running {
            self.mix_frame(physical);
            events.audio_pipe = true;
        }
        events
    }

    /// Whether the audio pipe has started the DSP (command 0 or 2, not yet 1 or 3).
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Number of DSP frames mixed so far.
    pub fn frames_mixed(&self) -> u64 {
        self.frames_mixed
    }

    /// Handles the four-byte DSP audio-pipe state-change message.
    /// Returns true when pipe 2 must signal an interrupt.
    pub fn write_pipe(&mut self, pipe: u32, data: &[u8]) -> bool {
        if pipe != AUDIO_PIPE || data.len() != 4 {
            return false;
        }

        // Finish an older pending sleep before processing a new state command.
        let mut signal_audio_pipe = self.finish_pending_sleep();
        self.sleep_reply_frames = 0;
        match data[0] {
            0 => {
                self.reset_for_initialize();
                self.running = true;
                self.write_audio_struct_addresses();
                signal_audio_pipe = true;
            }
            1 => {
                self.running = false;
            }
            2 => {
                self.restore_sleep_state();
                self.running = true;
                self.write_audio_struct_addresses();
                signal_audio_pipe = true;
            }
            3 => {
                // Hardware enters sleep on its next audio tick, not now.
                self.sleep_pending = true;
            }
            _ => {}
        }
        signal_audio_pipe
    }

    /// Bytes currently readable from a pipe.
    pub fn pipe_readable(&self, pipe: u32) -> usize {
        match pipe {
            AUDIO_PIPE => self.pipe2.len(),
            BINARY_PIPE => self.pipe3.len(),
            _ => 0,
        }
    }

    /// Handles a binary-pipe (AAC) request; the reply becomes readable on pipe
    /// 3. Returns whether the guest should be signalled.
    pub fn write_binary_pipe(&mut self, data: &[u8], memory: &mut GpuPhysicalMemory) -> bool {
        let Some(request) = super::dsp_aac::BinaryMessage::parse(data) else {
            return false;
        };
        let reply = super::dsp_aac::handle_request(request, &mut self.aac, memory);
        self.pipe3.clear();
        self.pipe3.extend(reply.to_bytes());
        true
    }

    /// Returns up to `max` bytes from a pipe without consuming them.
    ///
    /// Services can validate and write the guest destination before committing
    /// the read, so a bad guest pointer cannot silently discard pipe data.
    pub fn peek_pipe(&self, pipe: u32, max: usize) -> Vec<u8> {
        let queue = match pipe {
            AUDIO_PIPE => &self.pipe2,
            BINARY_PIPE => &self.pipe3,
            _ => return Vec::new(),
        };
        queue.iter().take(max).copied().collect()
    }

    /// Removes up to `count` bytes from a pipe after the caller commits them.
    pub fn consume_pipe(&mut self, pipe: u32, count: usize) {
        let queue = match pipe {
            AUDIO_PIPE => &mut self.pipe2,
            BINARY_PIPE => &mut self.pipe3,
            _ => return,
        };
        let count = count.min(queue.len());
        let _ = queue.drain(..count);
    }

    /// Reads up to `max` bytes from a pipe.
    pub fn read_pipe(&mut self, pipe: u32, max: usize) -> Vec<u8> {
        let data = self.peek_pipe(pipe, max);
        self.consume_pipe(pipe, data.len());
        data
    }

    /// Advances virtual time and returns due DSP ticks. Ticks continue while
    /// a deferred sleep or its two-frame completion response is pending.
    pub fn frames_due(&mut self, elapsed_ns: u64) -> u32 {
        if !self.needs_frame_tick() {
            return 0;
        }
        self.frame_accumulator_ns = self.frame_accumulator_ns.saturating_add(elapsed_ns);
        let frames = self.frame_accumulator_ns / FRAME_PERIOD_NS;
        self.frame_accumulator_ns %= FRAME_PERIOD_NS;
        u32::try_from(frames).unwrap_or(u32::MAX)
    }

    /// Moves queued interleaved stereo samples into `out`.
    pub fn take_samples(&mut self, out: &mut Vec<i16>) {
        out.extend(self.output.drain(..));
    }

    /// Number of queued interleaved samples.
    pub fn queued_samples(&self) -> usize {
        self.output.len()
    }

    fn read_region(&self, region: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; REGION_SIZE];
        let _ = self.ram.read_bytes(REGION_OFFSETS[region], &mut bytes);
        bytes
    }

    fn frame_counter(&self, region: usize) -> u16 {
        let mut bytes = [0u8; 2];
        let _ = self
            .ram
            .read_bytes(REGION_OFFSETS[region] + OFF_FRAME_COUNTER, &mut bytes);
        u16::from_le_bytes(bytes)
    }

    /// Picks the bank with the newer frame counter (including the 16-bit wrap).
    fn current_region(&self) -> usize {
        let (c0, c1) = (self.frame_counter(0), self.frame_counter(1));
        if c0 == 0xFFFF && c1 != 0xFFFE {
            return 1;
        }
        if c1 == 0xFFFF && c0 != 0xFFFE {
            return 0;
        }
        usize::from(c0 <= c1)
    }

    /// Mixes one frame from the newest application bank and publishes DSP
    /// results into the opposite bank. Returns the output bank index.
    pub fn mix_frame(&mut self, physical: &GpuPhysicalMemory) -> usize {
        let read_region = self.current_region();
        let write_region = read_region ^ 1;
        let read_base = REGION_OFFSETS[read_region];
        let write_base = REGION_OFFSETS[write_region];
        let mut read_bank = self.read_region(read_region);
        let mut write_bank = self.read_region(write_region);

        // Global DSP configuration is guest-authored in the current bank.
        let config = OFF_DSP_CONFIGURATION;
        let dirty = read_u32(&read_bank, config);
        if dirty & (1 << 16) != 0 {
            self.master_volume = read_f32(&read_bank, config + 4);
        }
        if dirty & (1 << 24) != 0 {
            self.aux_return_volume[0] = read_f32(&read_bank, config + 8);
        }
        if dirty & (1 << 25) != 0 {
            self.aux_return_volume[1] = read_f32(&read_bank, config + 12);
        }
        if dirty & (1 << 26) != 0 {
            self.output_format = read_u16(&read_bank, config + 0x16);
        }
        if dirty & (1 << 8) != 0 {
            self.aux_bus_enable[0] = read_u16(&read_bank, config + 0x28) != 0;
        }
        if dirty & (1 << 9) != 0 {
            self.aux_bus_enable[1] = read_u16(&read_bank, config + 0x2A) != 0;
        }
        for effect in 0..2 {
            if dirty & (1 << (10 + effect)) != 0 {
                let offset = config + 0x2C + effect * 20;
                self.delay_effects[effect].parse_config(&read_bank, offset);
                write_u16(&mut read_bank, offset, 0);
            }
        }
        write_u32(&mut read_bank, config, 0);

        // Source::Tick consumes dirty flags in the application input bank.
        for index in 0..SOURCE_COUNT {
            let offset = OFF_SOURCE_CONFIGURATIONS + index * SOURCE_CONFIG_SIZE;
            self.apply_source_config(index, &mut read_bank, offset);
        }

        // Keep the generated source buses separate from the AUX return data.
        let mut source_buses = [[[0f32; 4]; SAMPLES_PER_FRAME]; 3];
        for source in &mut self.sources {
            mix_source(source, physical, &mut source_buses);
        }
        let mut buses = source_buses;
        // DERIVED FROM AZAHAR (adapted): AUX returns are volume-scaled in Q15
        // after effects, while the master volume is applied to the final mix.
        let aux_volume_q15 = [
            volume_to_q15(self.aux_return_volume[0]),
            volume_to_q15(self.aux_return_volume[1]),
        ];
        // When an AUX bus is enabled, return the application's possibly
        // modified PCM32 buffer from the input bank instead of mixing the
        // newly generated source bus directly. The source bus is sent to the
        // output bank for the application's next processing pass.
        for mix in 0..2 {
            if self.aux_bus_enable[mix] {
                for channel in 0..4 {
                    for sample in 0..SAMPLES_PER_FRAME {
                        let offset = OFF_INTERMEDIATE_MIX_SAMPLES
                            + (mix * 4 * SAMPLES_PER_FRAME + channel * SAMPLES_PER_FRAME + sample)
                                * 4;
                        buses[mix + 1][sample][channel] =
                            read_u32(&read_bank, offset) as i32 as f32;
                    }
                }
            }
            self.delay_effects[mix].process_frame(&mut buses[mix + 1]);
            for sample in 0..SAMPLES_PER_FRAME {
                for channel in 0..4 {
                    let value = buses[mix + 1][sample][channel] as i32;
                    buses[mix + 1][sample][channel] =
                        mul_q15(i64::from(value), i64::from(aux_volume_q15[mix])) as i32 as f32;
                }
            }
        }
        let master_volume_q15 = volume_to_q15(self.master_volume);
        let aux_active = [
            self.aux_bus_enable[0] || self.delay_effects[0].enabled,
            self.aux_bus_enable[1] || self.delay_effects[1].enabled,
        ];
        let mut samples = [0i16; SAMPLES_PER_FRAME * 2];
        for sample in 0..SAMPLES_PER_FRAME {
            // The Azahar mixer accumulates the four channels in wrapping 32-bit
            // sums before folding rear channels into the front stereo pair.
            let mut sum = [0u32; 4];
            for channel in 0..4 {
                sum[channel] = (buses[0][sample][channel] as i32) as u32;
                for mix in 0..2 {
                    if aux_active[mix] && aux_volume_q15[mix] != 0 {
                        sum[channel] = sum[channel]
                            .wrapping_add((buses[mix + 1][sample][channel] as i32) as u32);
                    }
                }
            }
            let left = sum[0].wrapping_add(sum[2]);
            let right = sum[1].wrapping_add(sum[3]);
            if self.output_format == 0 {
                let mono = left.wrapping_add(right) >> 1;
                let value = final_mix_sample(mono, master_volume_q15);
                samples[sample * 2] = value;
                samples[sample * 2 + 1] = value;
            } else {
                samples[sample * 2] = final_mix_sample(left, master_volume_q15);
                samples[sample * 2 + 1] = final_mix_sample(right, master_volume_q15);
            }
        }

        // Publish DSP-owned data to the output bank. Intermediate mix buses
        // use PCM32 (four channels x 160 samples for each auxiliary mixer).
        for mix in 0..2 {
            if !self.aux_bus_enable[mix] {
                continue;
            }
            for channel in 0..4 {
                for sample in 0..SAMPLES_PER_FRAME {
                    let offset = OFF_INTERMEDIATE_MIX_SAMPLES
                        + (mix * 4 * SAMPLES_PER_FRAME + channel * SAMPLES_PER_FRAME + sample) * 4;
                    let value = source_buses[mix + 1][sample][channel]
                        .clamp(i32::MIN as f32, i32::MAX as f32)
                        as i32;
                    write_u32(&mut write_bank, offset, value as u32);
                }
            }
        }
        for (i, sample) in samples.iter().enumerate() {
            write_bank[OFF_FINAL_SAMPLES + i * 2..OFF_FINAL_SAMPLES + i * 2 + 2]
                .copy_from_slice(&sample.to_le_bytes());
        }
        for (index, source) in self.sources.iter_mut().enumerate() {
            let status = OFF_SOURCE_STATUSES + index * SOURCE_STATUS_SIZE;
            // SourceStatus::buffer_position is a whole-sample count; the internal
            // interpolator stores the same position as unsigned 8.24 fixed point.
            let position = source
                .playing
                .as_ref()
                .map_or(0, |playing| (playing.position >> 24) as u32);
            write_bank[status] = u8::from(source.enabled);
            write_bank[status + 1] = u8::from(source.buffer_id_dirty);
            write_bank[status + 2..status + 4].copy_from_slice(&source.sync_count.to_le_bytes());
            write_u32(&mut write_bank, status + 4, encode_u32_dsp(position));
            write_bank[status + 8..status + 10]
                .copy_from_slice(&source.current_buffer_id.to_le_bytes());
            write_bank[status + 10..status + 12]
                .copy_from_slice(&source.last_buffer_id.to_le_bytes());
            source.buffer_id_dirty = false;
        }
        write_bank[OFF_DSP_STATUS + 2..OFF_DSP_STATUS + 4].copy_from_slice(&0u16.to_le_bytes());

        let _ = self.ram.write_bytes(read_base, &read_bank);
        let _ = self.ram.write_bytes(write_base, &write_bank);

        for pair in samples {
            if self.output.len() >= MAX_QUEUED_OUTPUT_FRAMES * 2 {
                self.output.pop_front();
            }
            self.output.push_back(pair);
        }
        self.frames_mixed += 1;
        write_region
    }

    fn apply_source_config(&mut self, index: usize, bank: &mut [u8], offset: usize) {
        let dirty = read_u32(bank, offset);
        let source = &mut self.sources[index];
        if dirty == 0 {
            return;
        }
        let bit = |n: u32| dirty & (1 << n) != 0;
        let flags1 = read_u16(bank, offset + 0xB4);

        if bit(29) {
            // DSP reset disables the voice and clears queue/IDs/history, but
            // preserves the current buffer, playback position and parameters.
            source.enabled = false;
            source.interpolation_history = [[0; 2]; 3];
            if let Some(playing) = source.playing.as_mut() {
                playing.interpolation_history = [[0; 2]; 3];
            }
            source.current_buffer_id = 0;
            source.last_buffer_id = 0;
            source.queue.clear();
        }
        if bit(4) {
            // Partial reset only discards queued slots; current playback survives.
            source.queue.clear();
        }
        if bit(0) || bit(30) {
            source.format = match (flags1 >> 2) & 3 {
                1 => Format::Pcm16,
                2 => Format::Adpcm,
                _ => Format::Pcm8,
            };
        }
        if bit(1) || bit(30) {
            match flags1 & 3 {
                1 => source.stereo = false,
                2 => source.stereo = true,
                _ => {}
            }
        }
        if bit(2) {
            let start = OFF_ADPCM_COEFFICIENTS + index * 32;
            for (i, coefficient) in source.coefficients.iter_mut().enumerate() {
                *coefficient = read_u16(bank, start + i * 2) as i16;
            }
        }
        if bit(17) {
            source.interpolation_mode = bank[offset + 0x38];
            // The upper bit is ignored by the DSP firmware.
            source.polyphase_table = bank[offset + 0x39] & 0x7F;
        }
        if bit(3) {
            apply_partial_embedded_buffer_update(
                source,
                decode_u32_dsp(read_u32(bank, offset + 0xB0)),
                read_u16(bank, offset + 0xBC) & 2 != 0,
                read_u16(bank, offset + 0xBE),
            );
        }
        if bit(18) {
            source.rate_step = rate_to_step(read_f32(bank, offset + 0x34));
        }
        for bus in 0..3 {
            if bit(25 + bus as u32) {
                source.gain_ramp_start[bus] = source.gain[bus];
                source.gain_ramp_active[bus] = true;
                for channel in 0..4 {
                    source.gain[bus][channel] =
                        read_f32(bank, offset + 0x04 + bus * 16 + channel * 4);
                }
            }
        }
        if bit(22) {
            let enabled = read_u16(bank, offset + 0x3A);
            source.filters.enable(enabled & 1 != 0, enabled & 2 != 0);
        }
        if bit(23) {
            source.filters.simple_b0 = i32::from(read_u16(bank, offset + 0x3C) as i16);
            source.filters.simple_a1 = i32::from(read_u16(bank, offset + 0x3E) as i16);
        }
        if bit(24) {
            // Stored a2, a1, b2, b1, b0.
            let word = |at: usize| i32::from(read_u16(bank, offset + 0x40 + at) as i16);
            source.filters.biquad = [word(8), word(6), word(4), word(2), word(0)];
        }
        if bit(28) {
            source.sync_count = read_u16(bank, offset + 0xA2);
        }
        let play_position = bit(21).then(|| decode_u32_dsp(read_u32(bank, offset + 0xA4)));

        if bit(30) {
            let length = decode_u32_dsp(read_u32(bank, offset + 0xB0));
            // Invalid signed lengths are ignored without disturbing the live voice or queue.
            if length & 0x8000_0000 == 0 {
                // A valid embedded buffer replaces the current buffer and empties
                // the queue. Queue slots dirtied in this same config are appended below.
                source.queue.clear_slots();
                let flags2 = read_u16(bank, offset + 0xBC);
                source.embedded_buffer_pending = Some(QueuedBuffer {
                    physical_address: decode_u32_dsp(read_u32(bank, offset + 0xAC)),
                    length,
                    adpcm_yn: [
                        read_u16(bank, offset + 0xB8) as i16,
                        read_u16(bank, offset + 0xBA) as i16,
                    ],
                    adpcm_dirty: flags2 & 1 != 0,
                    looping: flags2 & 2 != 0,
                    from_queue: false,
                    play_position,
                    id: read_u16(bank, offset + 0xBE),
                    format: source.format,
                    stereo: source.stereo,
                });
            }
        }
        if bit(19) {
            let queue_dirty = read_u16(bank, offset + 0x4A);
            for slot in 0..4 {
                if queue_dirty & (1 << slot) == 0 {
                    continue;
                }
                let buffer = offset + 0x4C + slot * 20;
                let flags = bank[buffer + 0xE];
                let looping = bank[buffer + 0xF] != 0;
                let length = decode_u32_dsp(read_u32(bank, buffer + 4));
                // Match the firmware parser: negative signed lengths never occupy a queue slot.
                if length & 0x8000_0000 == 0 {
                    let queued = QueuedBuffer {
                        physical_address: decode_u32_dsp(read_u32(bank, buffer)),
                        length,
                        adpcm_yn: [
                            read_u16(bank, buffer + 0xA) as i16,
                            read_u16(bank, buffer + 0xC) as i16,
                        ],
                        adpcm_dirty: flags != 0,
                        looping,
                        from_queue: true,
                        play_position: None,
                        id: read_u16(bank, buffer + 0x10),
                        format: source.format,
                        stereo: source.stereo,
                    };
                    source.queue.set_slot(slot, queued);
                }
            }
            write_u16(bank, offset + 0x4A, 0);
        }
        if bit(16) {
            source.enabled = bank[offset + 0xA0] != 0;
        }
        write_u32(bank, offset, 0);
    }
}

type QuadFrame = [[f32; 4]; SAMPLES_PER_FRAME];

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/56bf53da3cc991018243fbb22be0dc356333c708/src/audio_core/hle/source.cpp
// Upstream commit: 56bf53da3cc991018243fbb22be0dc356333c708
// Upstream file license: GPL-2.0-or-later
// Ported on: 2026-12-09
// Aceris changes: re-express per-mixer gain interpolation using Rust-owned voice state.
// See docs/AZAHAR_PROVENANCE.md for details.
fn reset_gain_ramps(source: &mut Source) {
    for bus in 0..3 {
        source.gain_ramp_start[bus] = source.gain[bus];
        source.gain_ramp_active[bus] = false;
    }
}

/// Converts the guest rate multiplier exactly as the DSP firmware does.
/// The result is an unsigned 8.24 input-sample step per output sample.
fn rate_to_step(rate: f32) -> u32 {
    const SCALE_FACTOR: u64 = 1 << 24;
    const MIN_STEP: u32 = (SCALE_FACTOR / SAMPLES_PER_FRAME as u64) as u32;

    let bits = rate.to_bits();
    if bits == 0 {
        // Only positive zero stalls playback; negative zero follows the invalid-rate path.
        return 0;
    }

    let exponent = (bits >> 23) & 0xFF;
    let mut step = 0u64;
    if bits >> 31 == 0 && exponent != 0 && exponent != 0xFF {
        let mantissa = u64::from((bits & 0x7F_FFFF) | 0x80_0000);
        let shift = exponent as i32 - 126;
        if shift < 0 {
            if shift > -32 {
                step = mantissa >> (-shift as u32);
            }
        } else if shift < 32 {
            step = (mantissa << shift as u32) & 0xFFFF_FFFF;
        }
    }
    (step as u32).max(MIN_STEP)
}

/// Applies one of the three interpolation modes used by the DSP firmware.
/// The four taps are ordered oldest to newest; linear and zero-order modes
/// retain the firmware's two-sample predelay.
fn interpolate_source_sample(
    mode: u8,
    table: u8,
    fraction24: u32,
    samples: [[i16; 2]; 4],
) -> [i16; 2] {
    match mode {
        0 => polyphase::interpolate(table, fraction24, samples),
        1 => {
            // The firmware uses the top 16 fraction bits and saturates the
            // signed delta before multiplying.
            let fraction16 = (fraction24 >> 8) as i32;
            let mut output = [0; 2];
            for channel in 0..2 {
                let x0 = i32::from(samples[1][channel]);
                let delta = (i32::from(samples[2][channel]) - x0).clamp(-32768, 32767);
                output[channel] = (x0 + ((fraction16 * delta) >> 16)).clamp(-32768, 32767) as i16;
            }
            output
        }
        // "None" is a zero-order hold. Unknown values follow Azahar's fallback.
        _ => samples[1],
    }
}

/// Applies the DSP's partial embedded-buffer update (dirty bit 3). The
/// current voice must match the guest buffer id. The emulator has already
/// decoded the original buffer, so an update can shorten it or change its loop
/// flag but cannot safely extend it beyond the decoded sample data.
fn apply_partial_embedded_buffer_update(
    source: &mut Source,
    requested_length: u32,
    looping: bool,
    buffer_id: u16,
) {
    if source.current_buffer_id != buffer_id {
        return;
    }

    // The guest ABI treats the length as a signed 32-bit value. Negative
    // lengths are malformed and must not become a huge positive request.
    if requested_length & 0x8000_0000 != 0 {
        return;
    }
    let Some(playing) = source.playing.as_mut() else {
        return;
    };
    let logical_length = (requested_length as usize).min(playing.frames.len());
    playing.logical_length = logical_length;
    playing.looping = looping;

    if logical_length == 0 {
        // Generation handles the finished state before sampling, while keeping
        // the guest-visible ID transition in the normal buffer-advance path.
        return;
    }

    let buffer_end = (logical_length as u64) << 24;
    if looping && playing.position >= buffer_end {
        let history = history_tail(&playing.frames, logical_length, true);
        source.interpolation_history = history;
        playing.position %= buffer_end;
        playing.interpolation_history = history;
        playing.history_cursor = 0;
    }
}

/// Returns the last three samples in a history-compatible form.
fn history_tail(frames: &[[i16; 2]], length: usize, looping: bool) -> [[i16; 2]; 3] {
    let mut history = [[0; 2]; 3];
    if length == 0 {
        return history;
    }
    if looping {
        // A loop shorter than three samples repeats cyclically into the history.
        for index in 0..3 {
            let source_index =
                (length as isize - 3 + index as isize).rem_euclid(length as isize) as usize;
            history[index] = frames[source_index];
        }
    } else {
        let count = length.min(3);
        let source_start = length - count;
        let history_start = 3 - count;
        for index in 0..count {
            history[history_start + index] = frames[source_start + index];
        }
    }
    history
}

fn mix_source(source: &mut Source, physical: &GpuPhysicalMemory, out: &mut [QuadFrame; 3]) {
    // Advance embedded-buffer updates before generating samples, even when the
    // voice is disabled or its current playback rate is zero.
    if let Some(buffer) = source.embedded_buffer_pending.take() {
        let previous_position = source.playing.take().map_or(0, |playing| playing.position);
        let _ = start_buffer(source, buffer, physical, previous_position);
    }

    if !source.enabled {
        reset_gain_ramps(source);
        return;
    }

    let step = source.rate_step;
    if step == 0 {
        // A guest rate of +0.0 holds the playback position and produces silence.
        reset_gain_ramps(source);
        return;
    }
    let ramp_scale = 1.0 / (SAMPLES_PER_FRAME - 1) as f32;
    for sample in 0..SAMPLES_PER_FRAME {
        let current_is_finished = source.playing.as_ref().is_some_and(|playing| {
            playing.logical_length == 0
                || (!playing.looping && playing.position >= ((playing.logical_length as u64) << 24))
        });
        if current_is_finished {
            source.playing = None;
        }

        if source.playing.is_none() && !start_next_buffer(source, physical) {
            // The guest sees the ID transition only when the whole stream ends.
            if source.current_buffer_id != 0 {
                source.last_buffer_id = source.current_buffer_id;
                source.current_buffer_id = 0;
                source.buffer_id_dirty = true;
            }
            source.enabled = false;
            break;
        }
        let Some(playing) = source.playing.as_mut() else {
            source.enabled = false;
            break;
        };
        if step & 0x8000_0000 != 0 && !playing.looping {
            // The DSP firmware ends a non-looping buffer immediately when the
            // 8.24 step has its high bit set. Stream-end ID updates are handled
            // by the normal queue-advance path on the next iteration.
            source.playing = None;
            continue;
        }
        let length = playing.logical_length;
        let source_position = (playing.position >> 24) as usize;
        let index = source_position.min(length - 1);
        let fraction24 = (playing.position & 0x00FF_FFFF) as u32;
        // Azahar prepends three historical samples to the current buffer.
        // At source position n, the four filter taps are the combined stream
        // samples n..n+3 (history first, then decoded PCM).
        let sample_at = |position: usize| -> [i16; 2] {
            if position < 3 {
                playing.interpolation_history[position]
            } else {
                let mut frame_index = position - 3;
                if playing.looping {
                    frame_index %= length;
                }
                playing.frames.get(frame_index).copied().unwrap_or([0; 2])
            }
        };
        let samples = [
            sample_at(index),
            sample_at(index + 1),
            sample_at(index + 2),
            sample_at(index + 3),
        ];
        let value_i16 = interpolate_source_sample(
            source.interpolation_mode,
            source.polyphase_table,
            fraction24,
            samples,
        );
        let value = [f32::from(value_i16[0]), f32::from(value_i16[1])];
        let value = if source.filters.active() {
            let filtered = source.filters.process([
                value[0].round().clamp(-32768.0, 32767.0) as i16,
                value[1].round().clamp(-32768.0, 32767.0) as i16,
            ]);
            [f32::from(filtered[0]), f32::from(filtered[1])]
        } else {
            value
        };

        // Gain changes are spread from the previous value across this entire
        // frame; the first sample uses the old gain and the final sample uses
        // the requested target gain.
        let progress = sample as f32 * ramp_scale;
        for (bus, frame) in out.iter_mut().enumerate() {
            let mut gain = source.gain[bus];
            if source.gain_ramp_active[bus] && sample + 1 != SAMPLES_PER_FRAME {
                for channel in 0..4 {
                    let start = source.gain_ramp_start[bus][channel];
                    gain[channel] += (start - gain[channel]) * (1.0 - progress);
                }
            }
            frame[sample][0] += value[0] * gain[0];
            frame[sample][1] += value[1] * gain[1];
            frame[sample][2] += value[0] * gain[2];
            frame[sample][3] += value[1] * gain[3];
        }

        let next_position = playing.position + u64::from(step);
        let consumed_until = ((next_position >> 24) as usize).min(length);
        while playing.history_cursor < consumed_until {
            let consumed = playing.frames[playing.history_cursor];
            source.interpolation_history[0] = source.interpolation_history[1];
            source.interpolation_history[1] = source.interpolation_history[2];
            source.interpolation_history[2] = consumed;
            playing.history_cursor += 1;
        }
        playing.position = next_position;
        let buffer_end = (length as u64) << 24;
        if playing.position >= buffer_end {
            if playing.looping {
                playing.position %= buffer_end;
                // On a loop, the last samples of the previous pass are the
                // interpolation history for the first samples of the next pass.
                source.interpolation_history = history_tail(&playing.frames, length, true);
                playing.interpolation_history = source.interpolation_history;
                playing.history_cursor = 0;
            } else {
                // Keep the current ID until the next queue slot starts, or until
                // the complete stream ends and the ID transitions to zero.
                source.playing = None;
                if !source.queue.has_next() {
                    source.last_buffer_id = source.current_buffer_id;
                    source.current_buffer_id = 0;
                    source.buffer_id_dirty = true;
                    source.enabled = false;
                    break;
                }
            }
        }
    }

    // A ramp is one DSP-frame operation. The next update starts from the
    // current target, including when the voice stopped during this frame.
    reset_gain_ramps(source);
}

/// Moves the next queued buffer into playback. Returns false when none is left.
fn start_buffer(
    source: &mut Source,
    buffer: QueuedBuffer,
    physical: &GpuPhysicalMemory,
    previous_position: u64,
) -> bool {
    if buffer.adpcm_dirty {
        source.adpcm_yn = buffer.adpcm_yn;
    }

    let from_queue = buffer.from_queue;
    source.current_buffer_id = buffer.id;
    source.buffer_id_dirty |= from_queue;

    let position = if let Some(play_position) = buffer.play_position {
        source.interpolation_history = [[0; 2]; 3];
        u64::from(play_position) << 24
    } else if from_queue {
        0
    } else {
        // An embedded buffer without play_position continues at the current
        // whole-sample cursor after clearing the interpolator's history.
        source.interpolation_history = [[0; 2]; 3];
        (previous_position >> 24) << 24
    };

    let Some(frames) = decode_buffer(source, &buffer, physical) else {
        return false;
    };
    if frames.is_empty() {
        return false;
    }

    source.playing = Some(Playing {
        logical_length: frames.len(),
        frames,
        looping: buffer.looping,
        position,
        interpolation_history: source.interpolation_history,
        history_cursor: 0,
    });
    true
}

fn start_next_buffer(source: &mut Source, physical: &GpuPhysicalMemory) -> bool {
    while let Some(buffer) = source.queue.take_next() {
        if start_buffer(source, buffer, physical, 0) {
            return true;
        }
    }
    false
}

fn decode_buffer(
    source: &mut Source,
    buffer: &QueuedBuffer,
    physical: &GpuPhysicalMemory,
) -> Option<Vec<[i16; 2]>> {
    // Azahar ignores buffers whose signed guest length is negative.
    if buffer.length & 0x8000_0000 != 0 {
        return None;
    }
    let length = buffer.length.min(MAX_BUFFER_SAMPLES) as usize;
    if length == 0 {
        return None;
    }
    let channels = if buffer.stereo { 2 } else { 1 };
    let byte_len = match buffer.format {
        Format::Pcm8 => length * channels,
        Format::Pcm16 => length * 2 * channels,
        Format::Adpcm => length.div_ceil(14) * 8,
    };
    let mut bytes = vec![0u8; byte_len];
    physical.read(buffer.physical_address, &mut bytes).ok()?;
    let mut frames = Vec::with_capacity(length);
    match buffer.format {
        Format::Pcm8 => {
            for i in 0..length {
                let left = i16::from(bytes[i * channels] as i8) << 8;
                let right = if channels == 2 {
                    i16::from(bytes[i * 2 + 1] as i8) << 8
                } else {
                    left
                };
                frames.push([left, right]);
            }
        }
        Format::Pcm16 => {
            for i in 0..length {
                let at = i * 2 * channels;
                let left = i16::from_le_bytes([bytes[at], bytes[at + 1]]);
                let right = if channels == 2 {
                    i16::from_le_bytes([bytes[at + 2], bytes[at + 3]])
                } else {
                    left
                };
                frames.push([left, right]);
            }
        }
        Format::Adpcm => {
            let [mut y1, mut y2] = [i32::from(source.adpcm_yn[0]), i32::from(source.adpcm_yn[1])];
            'frames: for frame in bytes.chunks_exact(8) {
                let scale = u32::from(frame[0] & 0xF);
                let predictor = usize::from((frame[0] >> 4) & 7);
                let c0 = i32::from(source.coefficients[predictor * 2]);
                let c1 = i32::from(source.coefficients[predictor * 2 + 1]);
                for byte in &frame[1..] {
                    for nibble in [byte >> 4, byte & 0xF] {
                        if frames.len() >= length {
                            break 'frames;
                        }
                        let signed = i32::from(((nibble << 4) as i8) >> 4);
                        let value = (((signed << scale) << 11) + 0x400 + c0 * y1 + c1 * y2) >> 11;
                        let value = value.clamp(-32768, 32767);
                        y2 = y1;
                        y1 = value;
                        frames.push([value as i16, value as i16]);
                    }
                }
            }
            source.adpcm_yn = [y1 as i16, y2 as i16];
        }
    }
    Some(frames)
}

/// Linear-interpolation resampler for interleaved stereo audio.
pub struct Resampler {
    step: f64,
    position: f64,
    pending: Vec<[i16; 2]>,
}

impl Resampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Self {
        Self {
            step: f64::from(input_rate) / f64::from(output_rate),
            position: 0.0,
            pending: Vec::new(),
        }
    }

    /// Resamples `input` (interleaved stereo) and appends the result to `output`.
    pub fn process(&mut self, input: &[i16], output: &mut Vec<i16>) {
        self.pending
            .extend(input.chunks_exact(2).map(|pair| [pair[0], pair[1]]));
        while self.position + 1.0 < self.pending.len() as f64 {
            let index = self.position as usize;
            let fraction = (self.position - index as f64) as f32;
            let (a, b) = (self.pending[index], self.pending[index + 1]);
            for channel in 0..2 {
                let value = f32::from(a[channel])
                    + (f32::from(b[channel]) - f32::from(a[channel])) * fraction;
                output.push(value as i16);
            }
            self.position += self.step;
        }
        let consumed = (self.position as usize).min(self.pending.len());
        self.pending.drain(..consumed);
        self.position -= consumed as f64;
    }
}

// DERIVED FROM AZAHAR
// Upstream: https://github.com/azahar-emu/azahar/blob/4d6b45fe2417ea96309802938b732607e2798296/src/audio_core/hle/common.h
// Upstream commit: 4d6b45fe2417ea96309802938b732607e2798296
// Upstream file license: GPL-3.0-or-later
// Ported on: 2026-12-11
// Aceris changes: Rust adaptation of float-to-fixed conversion, Q15 multiplication,
// 24-bit wrapping and final sample saturation for the existing three-bus mixer.
// END DERIVED FROM AZAHAR

fn float_to_fixed(value: f32, fraction_bits: u32) -> u32 {
    let bits = value.to_bits();
    let exponent = (bits >> 23) & 0xFF;
    if bits >> 31 != 0 || exponent == 0 || exponent == 0xFF {
        return 0;
    }
    let mantissa = u64::from((bits & 0x7F_FFFF) | 0x80_0000);
    let shift = exponent as i32 - 150 + fraction_bits as i32;
    if shift <= -32 || shift >= 32 {
        return 0;
    }
    if shift < 0 {
        (mantissa >> (-shift as u32)) as u32
    } else {
        (mantissa << shift as u32) as u32
    }
}

fn volume_to_q15(volume: f32) -> u16 {
    float_to_fixed(volume, 15).min(0x7FFF) as u16
}

fn mul_q15(value: i64, q15: i64) -> i64 {
    value.wrapping_mul(q15) >> 15
}

fn wrap24(value: i64) -> i32 {
    ((value as u32).wrapping_shl(8) as i32) >> 8
}

fn final_mix_sample(sample: u32, master_volume: u16) -> i16 {
    let signed_sample = i64::from(sample as i32);
    let scaled = mul_q15(signed_sample, i64::from(master_volume));
    wrap24(scaled).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("4 bytes"))
}

fn read_f32(bytes: &[u8], offset: usize) -> f32 {
    f32::from_bits(read_u32(bytes, offset))
}

fn write_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGION_BASE: [usize; 2] = REGION_OFFSETS;

    fn write_f32(bytes: &mut [u8], offset: usize, value: f32) {
        write_u32(bytes, offset, value.to_bits());
    }

    fn put(dsp: &Dsp, region: usize, offset: usize, bytes: &[u8]) {
        assert!(dsp.ram.write_bytes(REGION_BASE[region] + offset, bytes));
    }

    fn put_u32(dsp: &Dsp, region: usize, offset: usize, value: u32) {
        put(dsp, region, offset, &value.to_le_bytes());
    }

    fn put_u16(dsp: &Dsp, region: usize, offset: usize, value: u16) {
        put(dsp, region, offset, &value.to_le_bytes());
    }

    fn put_f32(dsp: &Dsp, region: usize, offset: usize, value: f32) {
        put(dsp, region, offset, &value.to_bits().to_le_bytes());
    }

    fn get(dsp: &Dsp, region: usize, offset: usize, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        assert!(dsp.ram.read_bytes(REGION_BASE[region] + offset, &mut out));
        out
    }

    fn final_samples(dsp: &Dsp, region: usize) -> Vec<i16> {
        get(dsp, region, OFF_FINAL_SAMPLES, 640)
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    fn physical_with(bytes: &[u8]) -> (GpuPhysicalMemory, u32) {
        let mut memory = GpuPhysicalMemory::new();
        let address = memory.allocate_linear_fcram(0x1000).expect("fcram");
        memory.write(address, bytes).expect("write");
        (memory, address)
    }

    /// Configures voice `index` in `region` to play one embedded PCM16 mono buffer.
    fn start_pcm16_voice(
        dsp: &mut Dsp,
        region: usize,
        index: usize,
        address: u32,
        length: u32,
        gain: f32,
    ) {
        let source = &mut dsp.sources[index];
        // Most mixer tests exercise PCM/gain behavior, not interpolation.
        // Select zero-order hold explicitly instead of relying on the hardware default.
        source.interpolation_mode = 2;
        source.gain[0] = [gain, gain, 0.0, 0.0];
        reset_gain_ramps(source);

        let base = OFF_SOURCE_CONFIGURATIONS + index * SOURCE_CONFIG_SIZE;
        let dirty: u32 = (1 << 0) | (1 << 1) | (1 << 16) | (1 << 25) | (1 << 30);
        put_u32(dsp, region, base, dirty);
        put_f32(dsp, region, base + 0x04, gain);
        put_f32(dsp, region, base + 0x08, gain);
        put(dsp, region, base + 0xA0, &[1]);
        put_u32(dsp, region, base + 0xAC, encode_u32_dsp(address));
        put_u32(dsp, region, base + 0xB0, encode_u32_dsp(length));
        // mono (1) | PCM16 (1 << 2)
        put_u16(dsp, region, base + 0xB4, 1 | (1 << 2));
        put_u16(dsp, region, base + 0xBE, 7);
    }

    fn flat_voice(dsp: &mut Dsp, region: usize, address: u32, extra_dirty: u32) -> usize {
        start_pcm16_voice(dsp, region, 0, address, 160, 1.0);
        let base = OFF_SOURCE_CONFIGURATIONS;
        put_u32(
            dsp,
            region,
            base,
            (1 << 0) | (1 << 1) | (1 << 16) | (1 << 25) | (1 << 30) | extra_dirty,
        );
        base
    }

    fn constant_samples(value: i16) -> Vec<u8> {
        std::iter::repeat_n(value, 160)
            .flat_map(i16::to_le_bytes)
            .collect()
    }

    #[test]
    fn source_gain_updates_are_ramped_across_one_frame() {
        let mut source = Source {
            enabled: true,
            interpolation_mode: 2,
            gain: [[1.0; 4]; 3],
            gain_ramp_start: [[0.0; 4]; 3],
            gain_ramp_active: [true; 3],
            playing: Some(Playing {
                frames: vec![[1000, 1000]; SAMPLES_PER_FRAME],
                logical_length: SAMPLES_PER_FRAME,
                looping: false,
                position: 0,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 0,
            }),
            ..Source::default()
        };
        let physical = GpuPhysicalMemory::new();
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];

        mix_source(&mut source, &physical, &mut buses);

        assert_eq!(buses[0][0][0], 0.0);
        assert!((buses[0][80][0] - 503.14465).abs() < 0.01);
        assert_eq!(buses[0][SAMPLES_PER_FRAME - 1][0], 1000.0);
        assert!(!source.gain_ramp_active.iter().any(|active| *active));
        assert_eq!(source.gain_ramp_start, source.gain);
    }

    #[test]
    fn source_config_selects_polyphase_mode_and_filter_table() {
        let mut dsp = Dsp::new().unwrap();
        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, 1 << 17);
        bank[0x38] = 0;
        bank[0x39] = 0x82;

        dsp.apply_source_config(0, &mut bank, 0);

        assert_eq!(dsp.sources[0].interpolation_mode, 0);
        assert_eq!(dsp.sources[0].polyphase_table, 2);
        assert_eq!(read_u32(&bank, 0), 0, "the dirty word is consumed");
    }

    #[test]
    fn partial_buffer_dirty_flag_updates_current_voice_from_guest_shared_memory() {
        let mut dsp = Dsp::new().unwrap();
        dsp.sources[0].enabled = true;
        dsp.sources[0].current_buffer_id = 7;
        dsp.sources[0].playing = Some(Playing {
            frames: vec![[1000, 1000]; 160],
            logical_length: 160,
            looping: false,
            position: 20 << 24,
            interpolation_history: [[0; 2]; 3],
            history_cursor: 20,
        });

        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, 1 << 3);
        write_u32(&mut bank, 0xB0, encode_u32_dsp(32));
        write_u16(&mut bank, 0xBC, 2);
        write_u16(&mut bank, 0xBE, 7);

        dsp.apply_source_config(0, &mut bank, 0);

        let playing = dsp.sources[0].playing.as_ref().unwrap();
        assert_eq!(playing.logical_length, 32);
        assert!(playing.looping);
        assert_eq!(playing.position, 20 << 24);
        assert_eq!(read_u32(&bank, 0), 0, "guest dirty flag is consumed");
    }

    #[test]
    fn partial_buffer_update_changes_length_and_loop_for_matching_id() {
        let mut source = Source {
            enabled: true,
            current_buffer_id: 7,
            playing: Some(Playing {
                frames: vec![[1000, 1000]; 160],
                logical_length: 160,
                looping: false,
                position: 20 << 24,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 20,
            }),
            ..Source::default()
        };

        apply_partial_embedded_buffer_update(&mut source, 32, true, 7);

        let playing = source.playing.as_ref().unwrap();
        assert_eq!(playing.logical_length, 32);
        assert!(playing.looping);
        assert_eq!(playing.position, 20 << 24);
    }

    #[test]
    fn partial_buffer_update_ignores_non_current_buffer_id() {
        let mut source = Source {
            enabled: true,
            current_buffer_id: 7,
            playing: Some(Playing {
                frames: vec![[1000, 1000]; 160],
                logical_length: 160,
                looping: false,
                position: 20 << 24,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 20,
            }),
            ..Source::default()
        };

        apply_partial_embedded_buffer_update(&mut source, 32, true, 8);

        let playing = source.playing.as_ref().unwrap();
        assert_eq!(playing.logical_length, 160);
        assert!(!playing.looping);
        assert_eq!(playing.position, 20 << 24);
    }

    #[test]
    fn partial_buffer_update_ends_a_voice_shrunk_past_its_position() {
        let mut source = Source {
            enabled: true,
            current_buffer_id: 7,
            playing: Some(Playing {
                frames: vec![[1000, 1000]; 160],
                logical_length: 160,
                looping: false,
                position: 40 << 24,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 40,
            }),
            ..Source::default()
        };

        apply_partial_embedded_buffer_update(&mut source, 32, false, 7);

        assert_eq!(source.playing.as_ref().unwrap().logical_length, 32);
        let physical = GpuPhysicalMemory::new();
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];
        mix_source(&mut source, &physical, &mut buses);
        assert!(source.playing.is_none());
        assert_eq!(source.last_buffer_id, 7);
        assert_eq!(source.current_buffer_id, 0);
        assert!(source.buffer_id_dirty);
    }

    #[test]
    fn partial_buffer_update_ignores_negative_signed_length() {
        let mut source = Source {
            enabled: true,
            current_buffer_id: 7,
            playing: Some(Playing {
                frames: vec![[1000, 1000]; 16],
                logical_length: 16,
                looping: false,
                position: 4 << 24,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 4,
            }),
            ..Source::default()
        };

        apply_partial_embedded_buffer_update(&mut source, u32::MAX, true, 7);

        let playing = source.playing.as_ref().unwrap();
        assert_eq!(playing.logical_length, 16);
        assert!(!playing.looping);
        assert_eq!(playing.position, 4 << 24);
    }

    #[test]
    fn decoder_rejects_negative_guest_buffer_length() {
        let mut source = Source::default();
        let buffer = QueuedBuffer {
            physical_address: 0,
            length: u32::MAX,
            adpcm_yn: [0; 2],
            adpcm_dirty: false,
            looping: false,
            from_queue: false,
            play_position: None,
            id: 1,
            format: Format::Pcm16,
            stereo: false,
        };

        assert!(decode_buffer(&mut source, &buffer, &GpuPhysicalMemory::new()).is_none());
    }

    #[test]
    fn partial_buffer_update_never_reads_beyond_decoded_samples() {
        let mut source = Source {
            enabled: true,
            current_buffer_id: 7,
            playing: Some(Playing {
                frames: vec![[1000, 1000]; 16],
                logical_length: 16,
                looping: false,
                position: 4 << 24,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 4,
            }),
            ..Source::default()
        };

        apply_partial_embedded_buffer_update(&mut source, 64, true, 7);

        assert_eq!(source.playing.as_ref().unwrap().logical_length, 16);
    }

    #[test]
    fn looping_history_repeats_buffers_shorter_than_three_samples() {
        assert_eq!(history_tail(&[[100, 101]], 1, true), [[100, 101]; 3]);
        assert_eq!(
            history_tail(&[[100, 101], [200, 201]], 2, true),
            [[200, 201], [100, 101], [200, 201]]
        );
        assert_eq!(
            history_tail(&[[100, 101]], 1, false),
            [[0, 0], [0, 0], [100, 101]]
        );
    }

    #[test]
    fn high_bit_rate_ends_non_looping_buffer_without_playing_samples() {
        let mut source = Source {
            enabled: true,
            current_buffer_id: 9,
            rate_step: 0x8000_0000,
            interpolation_mode: 2,
            gain: [[1.0; 4]; 3],
            playing: Some(Playing {
                frames: vec![[2000, 2000]; 160],
                logical_length: 160,
                looping: false,
                position: 0,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 0,
            }),
            ..Source::default()
        };
        let physical = GpuPhysicalMemory::new();
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];

        mix_source(&mut source, &physical, &mut buses);

        assert!(source.playing.is_none());
        assert_eq!(source.last_buffer_id, 9);
        assert!(source.buffer_id_dirty);
        assert!(
            buses
                .iter()
                .flatten()
                .flatten()
                .all(|sample| *sample == 0.0)
        );
    }

    #[test]
    fn rate_to_step_matches_dsp_8_24_conversion_rules() {
        let minimum = (1u32 << 24) / SAMPLES_PER_FRAME as u32;
        assert_eq!(rate_to_step(0.0), 0);
        assert_eq!(rate_to_step(1.0), 1 << 24);
        assert_eq!(rate_to_step(0.5), 1 << 23);
        assert_eq!(rate_to_step(2.0), 2 << 24);
        assert_eq!(rate_to_step(8.0), 8 << 24);
        assert_eq!(rate_to_step(-1.0), minimum);
        assert_eq!(rate_to_step(f32::INFINITY), minimum);
        assert_eq!(rate_to_step(f32::NAN), minimum);
        assert_eq!(rate_to_step(256.0), minimum, "large-rate conversion wraps");
        assert_eq!(rate_to_step(-0.0), minimum, "negative zero is not a stall");
    }

    #[test]
    fn guest_rate_multiplier_dirty_flag_updates_fixed_point_step() {
        let mut dsp = Dsp::new().unwrap();
        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, 1 << 18);
        write_f32(&mut bank, 0x34, 0.5);

        dsp.apply_source_config(0, &mut bank, 0);

        assert_eq!(dsp.sources[0].rate_step, 1 << 23);
        assert_eq!(read_u32(&bank, 0), 0);

        write_u32(&mut bank, 0, 1 << 18);
        write_f32(&mut bank, 0x34, 0.0);
        dsp.apply_source_config(0, &mut bank, 0);

        assert_eq!(
            dsp.sources[0].rate_step, 0,
            "positive zero pauses the voice"
        );
    }

    #[test]
    fn zero_rate_keeps_voice_position_and_outputs_silence() {
        let mut source = Source {
            enabled: true,
            rate_step: 0,
            interpolation_mode: 2,
            gain: [[1.0; 4]; 3],
            playing: Some(Playing {
                frames: vec![[1200, -1200]; SAMPLES_PER_FRAME],
                logical_length: SAMPLES_PER_FRAME,
                looping: true,
                position: 0,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 0,
            }),
            ..Source::default()
        };
        let physical = GpuPhysicalMemory::new();
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];

        mix_source(&mut source, &physical, &mut buses);

        assert!(source.enabled);
        assert_eq!(source.playing.as_ref().unwrap().position, 0);
        assert!(
            buses
                .iter()
                .flatten()
                .flatten()
                .all(|sample| *sample == 0.0)
        );
    }

    #[test]
    fn linear_and_zero_order_modes_use_the_two_sample_predelay_taps() {
        let samples = [[100, 200], [300, 400], [500, 600], [700, 800]];
        assert_eq!(interpolate_source_sample(1, 0, 0, samples), [300, 400]);
        assert_eq!(
            interpolate_source_sample(1, 0, 0x0080_0000, samples),
            [400, 500]
        );
        assert_eq!(
            interpolate_source_sample(2, 0, 0x00FF_FFFF, samples),
            [300, 400]
        );
    }

    #[test]
    fn polyphase_voice_uses_selected_firmware_filter_table() {
        let mut source = Source {
            enabled: true,
            rate_step: 1 << 23,
            interpolation_mode: 0,
            polyphase_table: 2,
            gain: [[1.0; 4]; 3],
            playing: Some(Playing {
                frames: (0..200)
                    .map(|index| match index {
                        0 => [1000, 1000],
                        1 => [2000, 2000],
                        _ => [3000, 3000],
                    })
                    .collect(),
                logical_length: 200,
                looping: true,
                position: 0,
                interpolation_history: [[0; 2]; 3],
                history_cursor: 0,
            }),
            ..Source::default()
        };
        let physical = GpuPhysicalMemory::new();
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];

        mix_source(&mut source, &physical, &mut buses);

        let expected = polyphase::interpolate(2, 64 << 17, [[0; 2], [0; 2], [0; 2], [1000; 2]]);
        assert_eq!(buses[0][1][0], f32::from(expected[0]));
    }

    #[test]
    fn dirty_gain_config_captures_previous_values_before_updating_targets() {
        let mut dsp = Dsp::new().unwrap();
        dsp.sources[0].gain[0] = [0.25; 4];

        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, 1 << 25);
        for channel in 0..4 {
            bank[0x04 + channel * 4..0x08 + channel * 4]
                .copy_from_slice(&0.75f32.to_bits().to_le_bytes());
        }

        dsp.apply_source_config(0, &mut bank, 0);

        assert_eq!(dsp.sources[0].gain_ramp_start[0], [0.25; 4]);
        assert_eq!(dsp.sources[0].gain[0], [0.75; 4]);
        assert!(dsp.sources[0].gain_ramp_active[0]);
        assert!(!dsp.sources[0].gain_ramp_active[1]);
        assert!(!dsp.sources[0].gain_ramp_active[2]);
        assert_eq!(read_u32(&bank, 0), 0, "the dirty word is consumed");
    }

    #[test]
    fn disabled_source_discards_pending_gain_ramps() {
        let mut source = Source {
            gain: [[0.5; 4]; 3],
            gain_ramp_start: [[0.0; 4]; 3],
            gain_ramp_active: [true; 3],
            ..Source::default()
        };
        let physical = GpuPhysicalMemory::new();
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];

        mix_source(&mut source, &physical, &mut buses);

        assert!(!source.gain_ramp_active.iter().any(|active| *active));
        assert_eq!(source.gain_ramp_start, source.gain);
        assert!(
            buses
                .iter()
                .flatten()
                .flatten()
                .all(|sample| *sample == 0.0)
        );
    }

    #[test]
    fn source_status_position_reports_whole_samples_from_8_24_state() {
        let mut dsp = Dsp::new().unwrap();
        let source = &mut dsp.sources[0];
        source.enabled = true;
        source.current_buffer_id = 12;
        source.sync_count = 7;
        source.playing = Some(Playing {
            frames: vec![[1000, 1000]; 512],
            logical_length: 512,
            looping: true,
            position: (123u64 << 24) | 0x0080_0000,
            interpolation_history: [[0; 2]; 3],
            history_cursor: 123,
        });

        let physical = GpuPhysicalMemory::new();
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        dsp.mix_frame(&physical);

        let status = get(&dsp, 1, OFF_SOURCE_STATUSES, SOURCE_STATUS_SIZE);
        assert_eq!(
            decode_u32_dsp(read_u32(&status, 4)),
            283,
            "123.5 position advances 160 output samples at the default 1.0 rate"
        );
        assert_eq!(read_u16(&status, 8), 12);
        assert_eq!(read_u16(&status, 2), 7);
    }

    #[test]
    fn embedded_buffer_precedes_new_queue_slots_and_replaces_old_queue() {
        let mut dsp = Dsp::new().unwrap();
        dsp.sources[0].queue.set_slot(
            0,
            QueuedBuffer {
                physical_address: 0,
                length: 1,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 99,
                format: Format::Pcm16,
                stereo: false,
            },
        );

        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, (1 << 19) | (1 << 30));
        write_u16(&mut bank, 0x4A, 1);
        write_u32(&mut bank, 0x4C, encode_u32_dsp(0x1000));
        write_u32(&mut bank, 0x50, encode_u32_dsp(32));
        write_u16(&mut bank, 0x5C, 2);

        write_u32(&mut bank, 0xAC, encode_u32_dsp(0x2000));
        write_u32(&mut bank, 0xB0, encode_u32_dsp(16));
        write_u16(&mut bank, 0xB4, 1 | (1 << 2));
        write_u16(&mut bank, 0xBC, 0);
        write_u16(&mut bank, 0xBE, 1);

        dsp.apply_source_config(0, &mut bank, 0);

        let pending = dsp.sources[0].embedded_buffer_pending.as_ref().unwrap();
        assert_eq!(
            (pending.id, pending.from_queue, pending.length),
            (1, false, 16)
        );
        let queued = dsp.sources[0].queue.slots[0].as_ref().unwrap();
        assert_eq!((queued.id, queued.from_queue, queued.length), (2, true, 32));
        assert_eq!(read_u32(&bank, 0), 0, "guest dirty word is consumed");
        assert_eq!(read_u16(&bank, 0x4A), 0, "queue dirty bitmap is consumed");
    }

    #[test]
    fn queued_buffer_ring_does_not_skip_an_empty_next_slot() {
        let mut source = Source::default();
        source.queue.set_slot(
            2,
            QueuedBuffer {
                physical_address: 0,
                length: 16,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 3,
                format: Format::Pcm16,
                stereo: false,
            },
        );
        assert!(!source.queue.has_next());
        assert!(source.queue.take_next().is_none());
        assert_eq!(source.queue.len(), 1);
        assert_eq!(source.queue.next, 0);

        source.queue.set_slot(
            0,
            QueuedBuffer {
                physical_address: 0,
                length: 16,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 1,
                format: Format::Pcm16,
                stereo: false,
            },
        );
        assert_eq!(source.queue.take_next().unwrap().id, 1);
        assert_eq!(source.queue.next, 1);
        assert!(
            !source.queue.has_next(),
            "slot 1 is next; slot 2 is not skipped"
        );
        source.queue.set_slot(
            1,
            QueuedBuffer {
                physical_address: 0,
                length: 16,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 2,
                format: Format::Pcm16,
                stereo: false,
            },
        );
        assert_eq!(source.queue.take_next().unwrap().id, 2);
        assert_eq!(source.queue.next, 2);
        assert_eq!(source.queue.take_next().unwrap().id, 3);
        assert_eq!(source.queue.next, 3);
    }

    #[test]
    fn queued_buffer_id_dirty_is_published_once_and_embedded_buffer_is_not_dirty() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = std::iter::repeat_n(1200i16, 512)
            .flat_map(i16::to_le_bytes)
            .collect();
        let (physical, address) = physical_with(&samples);
        dsp.sources[0].enabled = true;
        dsp.sources[0].queue.set_slot(
            0,
            QueuedBuffer {
                physical_address: address,
                length: 512,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 21,
                format: Format::Pcm16,
                stereo: false,
            },
        );
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);

        dsp.mix_frame(&physical);

        let status = get(&dsp, 1, OFF_SOURCE_STATUSES, SOURCE_STATUS_SIZE);
        assert_eq!(
            status[1], 1,
            "queued buffer start marks current_buffer_id_dirty"
        );
        assert_eq!(read_u16(&status, 8), 21);

        put_u16(&dsp, 1, OFF_FRAME_COUNTER, 2);
        dsp.mix_frame(&physical);
        let next_status = get(&dsp, 0, OFF_SOURCE_STATUSES, SOURCE_STATUS_SIZE);
        assert_eq!(next_status[1], 0, "the dirty notification is consumed once");

        let mut embedded = Dsp::new().unwrap();
        embedded.sources[0].enabled = true;
        embedded.sources[0].queue.set_slot(
            0,
            QueuedBuffer {
                physical_address: address,
                length: 512,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: false,
                play_position: None,
                id: 22,
                format: Format::Pcm16,
                stereo: false,
            },
        );
        put_u16(&embedded, 0, OFF_FRAME_COUNTER, 1);
        embedded.mix_frame(&physical);
        let embedded_status = get(&embedded, 1, OFF_SOURCE_STATUSES, SOURCE_STATUS_SIZE);
        assert_eq!(
            embedded_status[1], 0,
            "embedded buffer start is not a queue notification"
        );
        assert_eq!(read_u16(&embedded_status, 8), 22);
    }

    #[test]
    fn dsp_reads_newest_bank_and_publishes_into_the_other_bank() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(3210));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&mut dsp, 0, 0, address, 160, 1.0);
        // The input bank's final-sample buffer is not owned by the DSP.
        put(&dsp, 0, OFF_FINAL_SAMPLES, &[0x34, 0x12]);

        assert_eq!(dsp.mix_frame(&physical), 1);
        assert_eq!(final_samples(&dsp, 1)[16], 3209); // unity gain is 0x7FFF in Q15
        assert_eq!(get(&dsp, 0, OFF_FINAL_SAMPLES, 2), [0x34, 0x12]);
        assert_eq!(get(&dsp, 0, OFF_SOURCE_CONFIGURATIONS, 4), [0, 0, 0, 0]);
    }

    #[test]
    fn rear_channels_fold_into_the_stereo_output() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        let base = flat_voice(&mut dsp, 0, address, 0);
        // Left rear gain 0.5 adds to the left output; right channels are 1.0.
        put_f32(&dsp, 0, base + 0x0C, 0.5);
        dsp.sources[0].gain[0][2] = 0.5;
        dsp.mix_frame(&physical);
        let out = final_samples(&dsp, 1);
        assert_eq!((out[16], out[17]), (1499, 999));
    }

    #[test]
    fn delay_effect_returns_the_sample_after_its_configured_frame_count() {
        let mut effect = DelayEffect::default();
        let mut config = [0u8; 20];
        write_u16(&mut config, 0, 1);
        write_u16(&mut config, 2, 1);
        write_u16(&mut config, 12, 1);
        write_u16(&mut config, 14, 0);
        write_u16(&mut config, 16, 128);
        write_u16(&mut config, 18, 0);
        effect.parse_config(&config, 0);
        assert!(effect.enabled);

        let mut first = [[0.0; 4]; SAMPLES_PER_FRAME];
        first[0][0] = 2400.0;
        effect.process_frame(&mut first);
        assert_eq!(first[0][0], 0.0, "one-frame delay has no immediate output");

        let mut second = [[0.0; 4]; SAMPLES_PER_FRAME];
        effect.process_frame(&mut second);
        assert_eq!(second[0][0], 2400.0);
    }

    #[test]
    fn enabled_aux_bus_is_written_then_returned_from_the_other_shared_bank() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        let voice = OFF_SOURCE_CONFIGURATIONS;
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, (1 << 8) | (1 << 24));
        put_f32(&dsp, 0, OFF_DSP_CONFIGURATION + 8, 0.5);
        put_u16(&dsp, 0, OFF_DSP_CONFIGURATION + 0x28, 1);
        start_pcm16_voice(&mut dsp, 0, 0, address, 160, 1.0);
        // Keep the main bus silent and route the voice to AUX 0.
        put_f32(&dsp, 0, voice + 0x04, 0.0);
        put_f32(&dsp, 0, voice + 0x08, 0.0);
        put_f32(&dsp, 0, voice + 0x14, 1.0);
        put_f32(&dsp, 0, voice + 0x18, 1.0);
        dsp.sources[0].gain[0] = [0.0; 4];
        dsp.sources[0].gain[1] = [1.0; 4];
        put_u32(
            &dsp,
            0,
            voice,
            (1 << 0) | (1 << 1) | (1 << 16) | (1 << 25) | (1 << 26) | (1 << 30),
        );

        assert_eq!(dsp.mix_frame(&physical), 1);
        assert_eq!(final_samples(&dsp, 1)[0], 0, "AUX return starts empty");
        let first_aux_sample = get(&dsp, 1, OFF_INTERMEDIATE_MIX_SAMPLES + 2 * 4, 4);
        assert_eq!(
            i32::from_le_bytes(first_aux_sample.try_into().unwrap()),
            1000
        );

        // The application post-processes the returned AUX samples and
        // publishes the output bank as the next input bank.
        // Stop the voice so only the returned AUX path reaches the output.
        // The voice fed every AUX channel; the application only keeps the
        // front-left sample so the other channel must be cleared explicitly.
        put_u32(
            &dsp,
            1,
            OFF_INTERMEDIATE_MIX_SAMPLES + 2 * SAMPLES_PER_FRAME * 4,
            0,
        );
        put_u16(&dsp, 1, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 1, OFF_INTERMEDIATE_MIX_SAMPLES, 2000);
        assert_eq!(dsp.mix_frame(&physical), 0);
        assert_eq!(
            final_samples(&dsp, 0)[0],
            999,
            "2000 * AUX return 0.5, then Q15 master gain"
        );
    }

    #[test]
    fn auxiliary_mixer_reaches_the_output_through_its_return_volume() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 8);
        put_u16(&dsp, 0, OFF_DSP_CONFIGURATION + 0x28, 1);
        let base = flat_voice(&mut dsp, 0, address, 1 << 26);
        // Start AUX at its target gain so this test measures the bus return,
        // not the independent per-frame gain ramp from silence.
        dsp.sources[0].gain[1] = [1.0; 4];
        put_f32(&dsp, 0, base + 0x14, 1.0);
        put_f32(&dsp, 0, base + 0x18, 1.0);
        dsp.mix_frame(&physical);
        // Return volume is still zero: only the main mixer is audible.
        assert_eq!(
            final_samples(&dsp, 1)[4],
            999,
            "main voice follows the two-sample predelay and Q15 master gain"
        );

        // The application receives the generated AUX bus in bank 1 and
        // returns that PCM32 sample in bank 0 for the next DSP frame.
        let returned_aux = get(&dsp, 1, OFF_INTERMEDIATE_MIX_SAMPLES + 2 * 4, 4);
        assert_eq!(
            i32::from_le_bytes(returned_aux.clone().try_into().unwrap()),
            1000
        );
        put(&dsp, 0, OFF_INTERMEDIATE_MIX_SAMPLES + 2 * 4, &returned_aux);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 24);
        put_f32(&dsp, 0, OFF_DSP_CONFIGURATION + 8, 0.5);
        flat_voice(&mut dsp, 0, address, 1 << 26);
        put_f32(&dsp, 0, OFF_SOURCE_CONFIGURATIONS + 0x14, 1.0);
        put_f32(&dsp, 0, OFF_SOURCE_CONFIGURATIONS + 0x18, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[4], 1499);
    }

    #[test]
    fn mono_output_format_sums_all_channels_and_halves() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 26);
        put_u16(&dsp, 0, OFF_DSP_CONFIGURATION + 0x16, 0);
        flat_voice(&mut dsp, 0, address, 0);
        dsp.mix_frame(&physical);
        let out = final_samples(&dsp, 1);
        // (1000 + 1000) / 2 on both channels.
        assert_eq!((out[16], out[17]), (999, 999));
    }

    #[test]
    fn simple_filter_scales_by_its_fixed_point_coefficient() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        let base = flat_voice(&mut dsp, 0, address, (1 << 22) | (1 << 23));
        put_u16(&dsp, 0, base + 0x3A, 1);
        put_u16(&dsp, 0, base + 0x3C, 1 << 14); // b0 = 0.5
        put_u16(&dsp, 0, base + 0x3E, 0); // a1 = 0
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[16], 499);
    }

    #[test]
    fn biquad_filter_history_and_passthrough_follow_the_recurrence() {
        let mut filters = SourceFilters::default();
        // Disabled filters never alter a sample.
        assert_eq!(filters.process([123, -456]), [123, -456]);
        filters.enable(false, true);
        // b0 = 1.0, a1 = 0.5 (stored non-negated): y = x + y1 / 2.
        filters.biquad = [1 << 14, 0, 0, 1 << 13, 0];
        assert_eq!(filters.process([1000, 0])[0], 1000);
        assert_eq!(filters.process([0, 0])[0], 500);
        assert_eq!(filters.process([0, 0])[0], 250);
        // Clamps instead of wrapping.
        filters.biquad = [1 << 15, 0, 0, 0, 0];
        assert_eq!(filters.process([30000, 0])[0], 32767);
        // Disabling resets the history.
        filters.enable(false, false);
        assert_eq!(filters.process([7, 7]), [7, 7]);
    }

    #[test]
    fn azahar_fixed_point_mixer_helpers_match_reference_vectors() {
        assert_eq!(float_to_fixed(0.0, 15), 0);
        assert_eq!(float_to_fixed(0.5, 15), 16_384);
        assert_eq!(float_to_fixed(1.0, 15), 32_768);
        assert_eq!(volume_to_q15(1.0), 0x7FFF);
        assert_eq!(volume_to_q15(-0.5), 0);
        assert_eq!(volume_to_q15(f32::NAN), 0);
        assert_eq!(volume_to_q15(f32::INFINITY), 0);
        assert_eq!(mul_q15(30_000, 0x4000), 15_000);
        assert_eq!(wrap24(0x0080_0000), -0x0080_0000);
        assert_eq!(wrap24(-1), -1);
        assert_eq!(final_mix_sample(60_000, 0x7FFF), i16::MAX);
        assert_eq!(final_mix_sample(30_000, 0x4000), 15_000);
    }

    #[test]
    fn binary_pipe_answers_aac_requests_on_pipe_three() {
        let mut dsp = Dsp::new().unwrap();
        let mut memory = GpuPhysicalMemory::new();
        // Init request: codec 1 (decode AAC), command 0.
        let mut request = [0u8; 32];
        request[0] = 1;
        assert!(dsp.write_binary_pipe(&request, &mut memory));
        assert_eq!(dsp.pipe_readable(3), 32);
        let reply = dsp.peek_pipe(3, 32);
        assert_eq!(&reply[..2], &[1, 0], "codec echoed");
        assert_eq!(&reply[4..8], &[0, 0, 0, 0], "success");
        dsp.consume_pipe(3, 32);
        assert_eq!(dsp.pipe_readable(3), 0);
        // Wrong sizes are rejected without a reply.
        assert!(!dsp.write_binary_pipe(&request[..8], &mut memory));
        assert_eq!(dsp.pipe_readable(3), 0);
        // Pipe 2 is unaffected.
        assert_eq!(dsp.pipe_readable(2), 0);
    }

    #[test]
    fn u32_dsp_swaps_halves_and_round_trips() {
        assert_eq!(encode_u32_dsp(0x1234_5678), 0x5678_1234);
        assert_eq!(decode_u32_dsp(encode_u32_dsp(0xDEAD_BEEF)), 0xDEAD_BEEF);
    }

    #[test]
    fn dsp_addresses_convert_to_both_banks() {
        // Frame counter of bank 0 and bank 1 (bit 16 selects the second bank).
        assert_eq!(convert_dsp_address(0x8000 + 0x7FFE / 2), 0x1FF5_7FFE);
        assert_eq!(
            convert_dsp_address((0x8000 + 0x7FFE / 2) | 0x10000),
            0x1FF7_7FFE
        );
    }

    #[test]
    fn pipe2_start_replies_with_fifteen_struct_addresses() {
        let mut dsp = Dsp::new().unwrap();
        assert!(!dsp.is_running());
        assert!(dsp.write_pipe(AUDIO_PIPE, &[0, 0, 0, 0]));
        assert!(dsp.is_running());
        assert_eq!(dsp.pipe_readable(AUDIO_PIPE), 2 + 15 * 2);
        assert_eq!(dsp.peek_pipe(AUDIO_PIPE, 2), [15, 0]);
        assert_eq!(dsp.pipe_readable(AUDIO_PIPE), 2 + 15 * 2);
        let count = dsp.read_pipe(AUDIO_PIPE, 2);
        assert_eq!(u16::from_le_bytes([count[0], count[1]]), 15);
        let addresses = dsp.read_pipe(AUDIO_PIPE, 30);
        let first = u16::from_le_bytes([addresses[0], addresses[1]]);
        assert_eq!(first, 0x8000 + 0x7FFE / 2);
        assert_eq!(dsp.pipe_readable(AUDIO_PIPE), 0);
        assert!(!dsp.write_pipe(AUDIO_PIPE, &[1, 0, 0, 0]));
        assert!(!dsp.is_running());
    }

    #[test]
    fn other_pipes_stay_empty_and_ignore_writes() {
        let mut dsp = Dsp::new().unwrap();
        assert!(!dsp.write_pipe(0, &[0, 0, 0, 0]));
        assert!(!dsp.is_running());
        assert_eq!(dsp.pipe_readable(0), 0);
        assert!(dsp.read_pipe(3, 8).is_empty());
    }

    #[test]
    fn frames_due_follow_virtual_time_only_while_running() {
        let mut dsp = Dsp::new().unwrap();
        assert_eq!(dsp.frames_due(100_000_000), 0);
        dsp.write_pipe(AUDIO_PIPE, &[0, 0, 0, 0]);
        // 16.67 ms video frame: three DSP frames, remainder carried.
        assert_eq!(dsp.frames_due(16_666_667), 3);
        let mut total = 3;
        for _ in 0..59 {
            total += dsp.frames_due(16_666_667);
        }
        // 60 video frames = 1 second = ~204.5 DSP frames.
        assert!((204..=205).contains(&total), "total {total}");
    }

    #[test]
    fn pcm16_voice_plays_scaled_samples_and_reports_status() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = (0..200i16).flat_map(|i| (i * 100).to_le_bytes()).collect();
        let (physical, address) = physical_with(&samples);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 5);
        start_pcm16_voice(&mut dsp, 0, 3, address, 200, 0.5);
        let region = dsp.mix_frame(&physical);
        assert_eq!(region, 1);
        let mix = final_samples(&dsp, 1);
        assert_eq!(mix[0], 0);
        assert_eq!(
            mix[2], 0,
            "the second output frame is still in the predelay"
        );
        assert_eq!(mix[4], 0, "the first decoded sample is zero");
        assert_eq!(
            mix[6], 49,
            "the second decoded sample follows the two-sample predelay and Q15 gain"
        );
        assert_eq!(mix[2 * 159], 7849); // source sample 157 * 100 * 0.5, then Q15 truncation
        assert_eq!(mix[2 * 159 + 1], 7849);
        let status = OFF_SOURCE_STATUSES + 3 * SOURCE_STATUS_SIZE;
        let raw = get(&dsp, 1, status, 12);
        assert_eq!(raw[0], 1, "enabled");
        assert_eq!(decode_u32_dsp(read_u32(&raw, 4)), 160);
        assert_eq!(read_u16(&raw, 8), 7);
        // Dirty flags were consumed by the DSP.
        let cfg = OFF_SOURCE_CONFIGURATIONS + 3 * SOURCE_CONFIG_SIZE;
        assert_eq!(get(&dsp, 0, cfg, 4), vec![0; 4]);
        // Second frame consumes the last 40 samples and finishes the buffer.
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        assert_eq!(mix[2 * 39], 9849); // source sample 197 * 100 * 0.5, then Q15 truncation
        assert_eq!(mix[2 * 40], 0, "silence after the buffer ends");
        let raw = get(&dsp, 1, status, 12);
        assert_eq!(raw[0], 0, "voice disabled when queue empties");
        assert_eq!(raw[1], 1, "current buffer id changed to zero");
        assert_eq!(
            read_u16(&raw, 8),
            0,
            "current buffer id clears after completion"
        );
        assert_eq!(read_u16(&raw, 10), 7, "last buffer id");
    }

    #[test]
    fn output_queue_receives_each_frame_and_is_bounded() {
        let mut dsp = Dsp::new().unwrap();
        let physical = GpuPhysicalMemory::new();
        dsp.mix_frame(&physical);
        assert_eq!(dsp.queued_samples(), 320);
        let mut out = Vec::new();
        dsp.take_samples(&mut out);
        assert_eq!(out.len(), 320);
        assert_eq!(dsp.queued_samples(), 0);
        for _ in 0..200 {
            dsp.mix_frame(&physical);
        }
        assert!(dsp.queued_samples() <= MAX_QUEUED_OUTPUT_FRAMES * 2);
    }

    #[test]
    fn newer_frame_counter_selects_the_bank_including_wraparound() {
        let dsp = Dsp::new().unwrap();
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 4);
        put_u16(&dsp, 1, OFF_FRAME_COUNTER, 5);
        assert_eq!(dsp.current_region(), 1);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 6);
        assert_eq!(dsp.current_region(), 0);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 0xFFFF);
        put_u16(&dsp, 1, OFF_FRAME_COUNTER, 2);
        assert_eq!(dsp.current_region(), 1, "wrapped counter 2 follows 0xFFFF");
    }

    #[test]
    fn pcm8_voice_scales_to_sixteen_bits_and_rate_two_skips_samples() {
        let mut dsp = Dsp::new().unwrap();
        let data: Vec<u8> = (0..400u16).map(|i| (i % 100) as u8).collect();
        let (physical, address) = physical_with(&data);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        let base = OFF_SOURCE_CONFIGURATIONS;
        dsp.sources[0].gain[0] = [1.0, 1.0, 0.0, 0.0];
        reset_gain_ramps(&mut dsp.sources[0]);
        let dirty: u32 = (1 << 0) | (1 << 1) | (1 << 16) | (1 << 18) | (1 << 25) | (1 << 30);
        put_u32(&dsp, 0, base, dirty);
        put_f32(&dsp, 0, base + 0x04, 1.0);
        put_f32(&dsp, 0, base + 0x08, 1.0);
        put_f32(&dsp, 0, base + 0x34, 2.0);
        put(&dsp, 0, base + 0xA0, &[1]);
        put_u32(&dsp, 0, base + 0xAC, encode_u32_dsp(address));
        put_u32(&dsp, 0, base + 0xB0, encode_u32_dsp(400));
        put_u16(&dsp, 0, base + 0xB4, 1); // mono PCM8
        dsp.sources[0].interpolation_mode = 2;
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        assert_eq!(
            mix[4],
            (2 << 8) - 1,
            "rate-2 playback reaches input sample 2 after predelay and Q15 gain"
        );
        assert_eq!(
            mix[2 * 10],
            (18 << 8) - 1,
            "rate-2 playback selects input sample 18 at output 10, then applies Q15 gain"
        );
    }

    #[test]
    fn adpcm_voice_decodes_with_coefficients() {
        let mut dsp = Dsp::new().unwrap();
        // The first ADPCM frame contains nibbles 1..14. A second zeroed
        // frame supplies two tail samples so the initial two-sample
        // interpolation history does not truncate the final decoded values.
        let mut frame = vec![0x00u8];
        for pair in 0..7u8 {
            frame.push(((pair * 2 + 1) << 4) | (pair * 2 + 2));
        }
        frame.extend_from_slice(&[0; 8]);
        let (physical, address) = physical_with(&frame);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        // Coefficients: c0 = 0, c1 = 0 (pure scaled nibbles).
        let base = OFF_SOURCE_CONFIGURATIONS;
        dsp.sources[0].gain[0] = [1.0, 1.0, 0.0, 0.0];
        reset_gain_ramps(&mut dsp.sources[0]);
        let dirty: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 16) | (1 << 25) | (1 << 30);
        put_u32(&dsp, 0, base, dirty);
        put_f32(&dsp, 0, base + 0x04, 1.0);
        put_f32(&dsp, 0, base + 0x08, 1.0);
        put(&dsp, 0, base + 0xA0, &[1]);
        put_u32(&dsp, 0, base + 0xAC, encode_u32_dsp(address));
        put_u32(&dsp, 0, base + 0xB0, encode_u32_dsp(16));
        put_u16(&dsp, 0, base + 0xB4, 1 | (2 << 2)); // mono ADPCM
        dsp.sources[0].interpolation_mode = 2;
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        // value = (nibble << 11 + 0x400) >> 11 == sign-extended nibble.
        let signed = |n: usize| i16::from(((n as u8) << 4) as i8 >> 4);
        for n in 0..14usize {
            assert_eq!(
                mix[2 * (n + 2)],
                {
                    let sample = signed(n + 1);
                    if sample > 0 { sample - 1 } else { sample }
                },
                "ADPCM sample {n} after predelay and Q15 master gain"
            );
        }
    }

    #[test]
    fn looping_buffer_wraps_instead_of_finishing() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = (0..50i16).flat_map(|i| (i + 1).to_le_bytes()).collect();
        let (physical, address) = physical_with(&samples);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&mut dsp, 0, 0, address, 50, 1.0);
        // Looping flag lives in flags2 bit 1 of the embedded buffer.
        put_u16(&dsp, 0, OFF_SOURCE_CONFIGURATIONS + 0xBC, 2);
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        assert_eq!(
            mix[2 * 52],
            0,
            "the first loop sample follows the two-sample predelay and Q15 gain"
        );
        assert_eq!(
            mix[2 * 159],
            7,
            "output 159 selects source sample 157; 157 % 50 = 7, then Q15 gain"
        );
        let raw = get(&dsp, 1, OFF_SOURCE_STATUSES, 12);
        assert_eq!(raw[0], 1, "still enabled");
    }

    #[test]
    fn master_volume_and_clipping_apply_to_the_final_mix() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = std::iter::repeat_n(30000i16, 160)
            .flat_map(i16::to_le_bytes)
            .collect();
        let (physical, address) = physical_with(&samples);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&mut dsp, 0, 0, address, 160, 1.0);
        start_pcm16_voice(&mut dsp, 0, 1, address, 160, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[16], 32767, "60000 clips");
        // Halve the master volume next frame.
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 16);
        put_f32(&dsp, 0, OFF_DSP_CONFIGURATION + 4, 0.5);
        start_pcm16_voice(&mut dsp, 0, 0, address, 160, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[16], 15000);
    }

    #[test]
    fn reset_flag_disables_voice_but_preserves_current_buffer_and_parameters() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = vec![0x10; 2000];
        let (physical, address) = physical_with(&samples);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&mut dsp, 0, 0, address, 1000, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(get(&dsp, 1, OFF_SOURCE_STATUSES, 1)[0], 1);

        let before = dsp.sources[0].playing.as_ref().unwrap().position;
        let rate = dsp.sources[0].rate_step;
        let format = dsp.sources[0].format;
        dsp.sources[0].queue.set_slot(
            0,
            QueuedBuffer {
                physical_address: address,
                length: 100,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 8,
                format,
                stereo: false,
            },
        );
        dsp.sources[0].last_buffer_id = 4;
        dsp.sources[0].interpolation_history = [[500; 2]; 3];

        put_u16(&dsp, 1, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 1, OFF_SOURCE_CONFIGURATIONS, 1 << 29);
        dsp.mix_frame(&physical);

        let source = &dsp.sources[0];
        assert!(!source.enabled);
        assert!(source.playing.is_some(), "reset preserves current buffer");
        assert_eq!(source.playing.as_ref().unwrap().position, before);
        assert_eq!(source.rate_step, rate);
        assert_eq!(source.format, format);
        assert_eq!(source.queue.len(), 0);
        assert_eq!(source.current_buffer_id, 0);
        assert_eq!(source.last_buffer_id, 0);
        assert_eq!(source.interpolation_history, [[0; 2]; 3]);
        assert_eq!(final_samples(&dsp, 0)[0], 0);
    }

    #[test]
    fn partial_reset_only_discards_pending_queue() {
        let mut dsp = Dsp::new().unwrap();
        let source = &mut dsp.sources[0];
        source.enabled = true;
        source.current_buffer_id = 7;
        source.interpolation_history = [[123; 2]; 3];
        source.playing = Some(Playing {
            frames: vec![[1000, 1000]; 160],
            logical_length: 160,
            looping: false,
            position: 12 << 24,
            interpolation_history: [[123; 2]; 3],
            history_cursor: 12,
        });
        source.queue.set_slot(
            0,
            QueuedBuffer {
                physical_address: 0,
                length: 16,
                adpcm_yn: [0; 2],
                adpcm_dirty: false,
                looping: false,
                from_queue: true,
                play_position: None,
                id: 8,
                format: Format::Pcm16,
                stereo: false,
            },
        );

        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, 1 << 4);
        dsp.apply_source_config(0, &mut bank, 0);

        let source = &dsp.sources[0];
        assert!(source.enabled);
        assert_eq!(source.playing.as_ref().unwrap().position, 12 << 24);
        assert_eq!(source.interpolation_history, [[123; 2]; 3]);
        assert_eq!(source.queue.len(), 0);
    }

    #[test]
    fn embedded_buffer_preempts_current_voice_and_applies_play_position() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = std::iter::repeat_n(2000i16, 512)
            .flat_map(i16::to_le_bytes)
            .collect();
        let (physical, address) = physical_with(&samples);
        let source = &mut dsp.sources[0];
        source.enabled = true;
        source.interpolation_mode = 2;
        source.gain[0] = [1.0; 4];
        source.playing = Some(Playing {
            frames: vec![[1000, 1000]; 512],
            logical_length: 512,
            looping: false,
            position: 40 << 24,
            interpolation_history: [[77, 77]; 3],
            history_cursor: 40,
        });
        source.current_buffer_id = 99;

        let mut bank = vec![0u8; REGION_SIZE];
        write_u32(&mut bank, 0, (1 << 21) | (1 << 30));
        write_u32(&mut bank, 0xA4, encode_u32_dsp(10));
        write_u32(&mut bank, 0xAC, encode_u32_dsp(address));
        write_u32(&mut bank, 0xB0, encode_u32_dsp(512));
        write_u16(&mut bank, 0xB4, 1 | (1 << 2));
        write_u16(&mut bank, 0xBE, 55);
        dsp.apply_source_config(0, &mut bank, 0);

        assert_eq!(
            dsp.sources[0]
                .embedded_buffer_pending
                .as_ref()
                .unwrap()
                .play_position,
            Some(10)
        );
        let mut buses = [[[0.0; 4]; SAMPLES_PER_FRAME]; 3];
        mix_source(&mut dsp.sources[0], &physical, &mut buses);

        let source = &dsp.sources[0];
        let playing = source.playing.as_ref().unwrap();
        assert_eq!(
            source.current_buffer_id, 55,
            "embedded buffer replaces the previous buffer"
        );
        assert_eq!(
            playing.position,
            170 << 24,
            "play_position 10 plus 160 output samples"
        );
        assert_eq!(source.current_buffer_id, 55);
        assert!(
            !source.buffer_id_dirty,
            "embedded buffer start is not a queue notification"
        );
        assert_eq!(source.interpolation_history, [[2000, 2000]; 3]);
    }

    #[test]
    fn resampler_produces_the_expected_output_count_across_chunks() {
        let mut resampler = Resampler::new(32_728, 48_000);
        let input: Vec<i16> = vec![100; 545 * 2];
        let mut output = Vec::new();
        for _ in 0..60 {
            resampler.process(&input, &mut output);
        }
        // One second of input becomes about one second of output.
        let frames = output.len() / 2;
        assert!((47_900..=48_100).contains(&frames), "frames {frames}");
        assert!(output.iter().all(|sample| *sample == 100));
    }

    #[test]
    fn resampler_interpolates_linearly() {
        let mut resampler = Resampler::new(1, 2); // upsample by two
        let mut output = Vec::new();
        resampler.process(&[0, 0, 100, 200, 200, 400], &mut output);
        assert_eq!(&output[..6], &[0, 0, 50, 100, 100, 200]);
    }

    fn dsp_firmware_fixture() -> Vec<u8> {
        let program = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let data = [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x17, 0x28];
        let data_offset = DSP_FIRMWARE_HEADER_SIZE + program.len();
        let mut image = vec![0u8; data_offset + data.len()];
        image[0x100..0x104].copy_from_slice(b"DSP1");
        let image_size = image.len() as u32;
        image[0x104..0x108].copy_from_slice(&image_size.to_le_bytes());
        // Bank 0 of program RAM and bank 0 of data RAM are available.
        image[0x108..0x10A].copy_from_slice(&0x0101u16.to_le_bytes());
        image[0x10E] = 2;

        let program_record = DSP_FIRMWARE_SEGMENT_TABLE_OFFSET;
        image[program_record..program_record + 4]
            .copy_from_slice(&(DSP_FIRMWARE_HEADER_SIZE as u32).to_le_bytes());
        image[program_record + 4..program_record + 8].copy_from_slice(&0x20u32.to_le_bytes());
        image[program_record + 8..program_record + 12]
            .copy_from_slice(&(program.len() as u32).to_le_bytes());
        image[program_record + 15] = 0;
        let program_hash =
            crate::loader::ncsd::ncch::romfs::sha256::Sha256::digest(&program).unwrap();
        image[program_record + 16..program_record + 48].copy_from_slice(&program_hash);

        let data_record = program_record + DSP_FIRMWARE_SEGMENT_RECORD_SIZE;
        image[data_record..data_record + 4].copy_from_slice(&(data_offset as u32).to_le_bytes());
        image[data_record + 4..data_record + 8].copy_from_slice(&0x10u32.to_le_bytes());
        image[data_record + 8..data_record + 12]
            .copy_from_slice(&(data.len() as u32).to_le_bytes());
        image[data_record + 15] = 2;
        let data_hash = crate::loader::ncsd::ncch::romfs::sha256::Sha256::digest(&data).unwrap();
        image[data_record + 16..data_record + 48].copy_from_slice(&data_hash);

        image[DSP_FIRMWARE_HEADER_SIZE..DSP_FIRMWARE_HEADER_SIZE + program.len()]
            .copy_from_slice(&program);
        image[data_offset..data_offset + data.len()].copy_from_slice(&data);
        image
    }

    #[test]
    fn recv_data_reports_hle_power_state_and_rejects_nonzero_registers() {
        let mut dsp = Dsp::new().unwrap();
        assert_eq!(dsp.recv_data(0), Some(1));
        assert_eq!(dsp.recv_data_is_ready(0), Some(true));
        assert_eq!(dsp.recv_data(1), None);
        assert_eq!(dsp.recv_data_is_ready(2), None);

        assert!(dsp.write_pipe(AUDIO_PIPE, &[0, 0, 0, 0]));
        assert_eq!(dsp.recv_data(0), Some(0));
        assert_eq!(dsp.recv_data_is_ready(0), Some(true));

        assert!(!dsp.write_pipe(AUDIO_PIPE, &[1, 0]));
        assert!(!dsp.write_pipe(AUDIO_PIPE, &[1, 0, 0]));
        assert!(!dsp.write_pipe(AUDIO_PIPE, &[1, 0, 0, 0]));
        assert_eq!(dsp.recv_data(0), Some(1));
    }

    #[test]
    fn sleep_is_deferred_one_tick_and_completion_is_delayed_two_more_ticks() {
        let mut dsp = Dsp::new().unwrap();
        let physical = GpuPhysicalMemory::new();
        assert!(dsp.write_pipe(AUDIO_PIPE, &[0, 0, 0, 0]));
        assert_eq!(dsp.recv_data(0), Some(0));

        assert!(!dsp.write_pipe(AUDIO_PIPE, &[3, 0, 0, 0]));
        assert_eq!(dsp.recv_data(0), Some(1));
        assert_eq!(dsp.recv_data_is_ready(0), Some(false));
        assert_eq!(dsp.frames_due(FRAME_PERIOD_NS), 1);
        let sleep = dsp.process_frame(&physical);
        assert!(sleep.audio_pipe);
        assert!(!sleep.zero);
        assert!(!dsp.is_running());
        assert_eq!(dsp.recv_data(0), Some(1));
        assert_eq!(dsp.recv_data_is_ready(0), Some(false));

        assert_eq!(dsp.process_frame(&physical), DspFrameEvents::default());
        assert_eq!(dsp.recv_data_is_ready(0), Some(false));
        let reply_tick_two = dsp.process_frame(&physical);
        assert!(reply_tick_two.zero);
        assert!(!reply_tick_two.audio_pipe);
        assert_eq!(dsp.recv_data_is_ready(0), Some(true));
    }

    #[test]
    fn wakeup_restores_sleep_state_and_reinitializes_the_audio_pipe() {
        let mut dsp = Dsp::new().unwrap();
        let physical = GpuPhysicalMemory::new();
        assert!(dsp.write_pipe(AUDIO_PIPE, &[0, 0, 0, 0]));
        assert!(dsp.ram.write_bytes(0x1200, &[0x5A, 0xA5]));
        assert!(!dsp.write_pipe(AUDIO_PIPE, &[3, 0, 0, 0]));
        let _ = dsp.process_frame(&physical);
        assert!(!dsp.is_running());
        assert!(dsp.ram.write_bytes(0x1200, &[0x00, 0x00]));

        assert!(dsp.write_pipe(AUDIO_PIPE, &[2, 0, 0, 0]));
        assert!(dsp.is_running());
        assert_eq!(dsp.recv_data(0), Some(0));
        let mut restored = [0u8; 2];
        assert!(dsp.ram.read_bytes(0x1200, &mut restored));
        assert_eq!(restored, [0x5A, 0xA5]);
        assert_eq!(dsp.pipe_readable(AUDIO_PIPE), 32);
    }

    #[test]
    fn shutdown_is_immediate_but_sleep_is_not() {
        let mut dsp = Dsp::new().unwrap();
        let physical = GpuPhysicalMemory::new();
        assert!(dsp.write_pipe(AUDIO_PIPE, &[0, 0, 0, 0]));
        assert!(!dsp.write_pipe(AUDIO_PIPE, &[1, 0, 0, 0]));
        assert!(!dsp.is_running());
        assert_eq!(dsp.recv_data(0), Some(1));

        assert!(dsp.write_pipe(AUDIO_PIPE, &[2, 0, 0, 0]));
        assert!(!dsp.write_pipe(AUDIO_PIPE, &[3, 0, 0, 0]));
        assert!(dsp.is_running(), "DSP stays on until the next audio tick");
        let _ = dsp.process_frame(&physical);
        assert!(!dsp.is_running());
    }

    #[test]
    fn load_component_validates_but_does_not_map_firmware_into_hle_dsp_ram() {
        let mut dsp = Dsp::new().unwrap();
        let firmware = dsp_firmware_fixture();
        assert!(dsp.ram.write_bytes(0x40, &[0x55; 8]));
        assert!(dsp.ram.write_bytes(DSP_RAM_SIZE / 2 + 0x20, &[0xAA; 8]));
        dsp.load_component(&firmware, 0, 0).unwrap();
        let mut program = [0u8; 8];
        let mut data = [0u8; 8];
        assert!(dsp.ram.read_bytes(0x40, &mut program));
        assert!(dsp.ram.read_bytes(DSP_RAM_SIZE / 2 + 0x20, &mut data));
        assert_eq!(program, [0x55; 8]);
        assert_eq!(data, [0xAA; 8]);
    }

    #[test]
    fn load_component_accepts_type_three_and_does_not_verify_rsa_signature() {
        let mut dsp = Dsp::new().unwrap();
        let mut firmware = dsp_firmware_fixture();
        let record = DSP_FIRMWARE_SEGMENT_TABLE_OFFSET;
        firmware[record + 15] = 3;
        firmware[0] = 0x7A;
        assert_eq!(dsp.load_component(&firmware, 0, 0), Ok(()));
    }

    #[test]
    fn load_component_rejects_size_mismatch_and_one_megabyte_images() {
        let mut dsp = Dsp::new().unwrap();
        let mut firmware = dsp_firmware_fixture();
        let declared = (firmware.len() as u32) - 1;
        firmware[0x104..0x108].copy_from_slice(&declared.to_le_bytes());
        assert_eq!(
            dsp.load_component(&firmware, 1, 1),
            Err(DspFirmwareError::InvalidDeclaredSize)
        );
        let mut firmware = dsp_firmware_fixture();
        firmware.resize(DSP_FIRMWARE_MAX_SIZE, 0);
        firmware[0x104..0x108].copy_from_slice(&(DSP_FIRMWARE_MAX_SIZE as u32).to_le_bytes());
        assert_eq!(
            dsp.load_component(&firmware, 1, 1),
            Err(DspFirmwareError::InvalidDeclaredSize)
        );
    }

    #[test]
    fn load_component_rejects_word_ranges_outside_the_memory_type_limit() {
        let mut dsp = Dsp::new().unwrap();
        let mut firmware = dsp_firmware_fixture();
        let record = DSP_FIRMWARE_SEGMENT_TABLE_OFFSET;
        firmware[record + 4..record + 8].copy_from_slice(&0x1_FFFFu32.to_le_bytes());
        assert_eq!(
            dsp.load_component(&firmware, 0xFF, 0xFF),
            Err(DspFirmwareError::InvalidSegmentDestination { index: 0 })
        );
    }

    #[test]
    fn load_component_accepts_the_last_word_when_the_segment_ends_at_limit() {
        let mut dsp = Dsp::new().unwrap();
        let mut firmware = dsp_firmware_fixture();
        let record = DSP_FIRMWARE_SEGMENT_TABLE_OFFSET + DSP_FIRMWARE_SEGMENT_RECORD_SIZE;
        let offset = DSP_FIRMWARE_HEADER_SIZE + 8;
        let data = [0x91, 0x82];
        firmware[record + 4..record + 8].copy_from_slice(&0xFFFFu32.to_le_bytes());
        firmware[record + 8..record + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        firmware[offset..offset + data.len()].copy_from_slice(&data);
        let hash = crate::loader::ncsd::ncch::romfs::sha256::Sha256::digest(&data).unwrap();
        firmware[record + 16..record + 48].copy_from_slice(&hash);
        assert_eq!(dsp.load_component(&firmware, 1, 0x18), Ok(()));
    }

    #[test]
    fn invalid_component_hash_does_not_partially_overwrite_dsp_ram() {
        let mut dsp = Dsp::new().unwrap();
        assert!(dsp.ram().write_bytes(0x40, &[0x55; 8]));
        let mut firmware = dsp_firmware_fixture();
        firmware[DSP_FIRMWARE_HEADER_SIZE] ^= 0xFF;

        assert_eq!(
            dsp.load_component(&firmware, 1, 1),
            Err(DspFirmwareError::SegmentHashMismatch { index: 0 })
        );
        let mut preserved = [0u8; 8];
        assert!(dsp.ram().read_bytes(0x40, &mut preserved));
        assert_eq!(preserved, [0x55; 8]);
    }
}
