//! High-level emulation of the 3DS audio DSP (`dsp::DSP`).
//!
//! This module combines an HLE audio engine with the guest-visible DSP RAM
//! contract. The DSP service's `LoadComponent` path validates a caller-provided
//! DSP1 segment table and its SHA-256 digests, then copies selected program/data
//! segments into the mapped 0x80000-byte DSP RAM at `0x1FF00000`. This is not a
//! DSP instruction interpreter: the DSP1 RSA signature is not verified and the
//! loaded machine code is not executed. Audio is modelled through the shared
//! memory protocol used by `ndsp`. Each DSP frame (160 stereo samples at about
//! 32728 Hz) the HLE engine picks the bank with the newer frame counter, applies
//! the dirty configuration, mixes up to 24 voices (PCM8, PCM16, DSP-ADPCM mono)
//! with linear interpolation, per-voice simple/biquad filters, three mixers
//! (front/rear gains, aux returns mixed straight into the output, mono/stereo
//! output), writes voice status and final samples back, and
//! queues the output for the frontend.
//!
//! All layouts come from public documentation and open-source emulators
//! (Azahar's `shared_memory.h`, libctru's `ndsp`). NOTHING here is verified on
//! hardware or against retail games. Not modelled: polyphase
//! interpolation (linear is used), aux effects (reverb/delay), surround, the
//! compressor, stereo ADPCM and the capture path. AAC decoding is handled by
//! `dsp_aac` over the binary pipe.

use std::collections::VecDeque;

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

/// Fixed DSP1 container header, including the signature and ten segment records.
const DSP_FIRMWARE_HEADER_SIZE: usize = 0x300;
const DSP_FIRMWARE_SEGMENT_TABLE_OFFSET: usize = 0x120;
const DSP_FIRMWARE_SEGMENT_RECORD_SIZE: usize = 0x30;
const DSP_FIRMWARE_MAX_SEGMENTS: usize = 10;
const DSP_FIRMWARE_SPECIAL_SEGMENT_SIZE: usize = 0x214;
const DSP_PROGRAM_RAM_SIZE: usize = 0x40000;
const DSP_DATA_RAM_OFFSET: usize = 0x40000;
const DSP_DATA_RAM_SIZE: usize = 0x40000;
const DSP_RAM_BANK_SIZE: usize = 0x8000;

/// A malformed or unsupported caller-supplied DSP1 firmware image.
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
    MissingMemoryRegion { index: u8 },
    InvalidSpecialSegment,
    AllocationFailed,
    MemoryReadFailed,
    MemoryWriteFailed,
}

impl std::fmt::Display for DspFirmwareError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("DSP1 image is shorter than its fixed header"),
            Self::InvalidMagic => formatter.write_str("DSP1 image has an invalid magic"),
            Self::InvalidDeclaredSize => formatter.write_str("DSP1 image size is invalid"),
            Self::InvalidSegmentCount => {
                formatter.write_str("DSP1 segment count is outside 1..=10")
            }
            Self::InvalidSegmentSourceRange { index } => {
                write!(formatter, "DSP1 segment {index} exceeds the image")
            }
            Self::InvalidSegmentDestination { index } => {
                write!(formatter, "DSP1 segment {index} exceeds DSP RAM")
            }
            Self::InvalidSegmentType(kind) => {
                write!(formatter, "DSP1 segment has unsupported memory type {kind}")
            }
            Self::SegmentHashMismatch { index } => {
                write!(formatter, "DSP1 segment {index} SHA-256 mismatch")
            }
            Self::MissingMemoryRegion { index } => {
                write!(
                    formatter,
                    "DSP1 image does not declare memory region {index}"
                )
            }
            Self::InvalidSpecialSegment => {
                formatter.write_str("DSP1 special segment metadata is invalid")
            }
            Self::AllocationFailed => formatter.write_str("could not allocate DSP RAM image"),
            Self::MemoryReadFailed => formatter.write_str("could not read DSP RAM backing"),
            Self::MemoryWriteFailed => formatter.write_str("could not publish DSP RAM image"),
        }
    }
}

impl std::error::Error for DspFirmwareError {}

#[derive(Clone, Copy, Debug)]
struct DspFirmwareSegment {
    file_offset: usize,
    destination_offset: usize,
    size_bytes: usize,
    memory_type: u8,
}

#[derive(Clone, Copy, Debug)]
struct DspFirmwareSpecialSegment {
    destination_offset: usize,
    memory_type: u8,
}

#[derive(Clone, Debug)]
struct DspFirmwareImage {
    segments: Vec<DspFirmwareSegment>,
    special_segment: Option<DspFirmwareSpecialSegment>,
    recv_data_on_start: bool,
}

fn dsp_firmware_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn dsp_firmware_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Converts a firmware word address into the DSP RAM byte range described by
/// the public DSP1 format. Segment types 1 and 2 restrict the start address.
fn dsp_firmware_destination(
    memory_type: u8,
    start_address_words: u32,
    size_bytes: usize,
) -> Result<(usize, usize), DspFirmwareError> {
    let (base, region_size, maximum_words) = match memory_type {
        0 => (0, DSP_PROGRAM_RAM_SIZE, 0x20000u32),
        1 => (0, DSP_PROGRAM_RAM_SIZE, 0x10000u32),
        2 => (DSP_DATA_RAM_OFFSET, DSP_DATA_RAM_SIZE, 0x10000u32),
        other => return Err(DspFirmwareError::InvalidSegmentType(other)),
    };
    if start_address_words >= maximum_words {
        return Err(DspFirmwareError::InvalidSegmentDestination { index: 0xFF });
    }
    let relative = usize::try_from(start_address_words)
        .ok()
        .and_then(|words| words.checked_mul(2))
        .ok_or(DspFirmwareError::InvalidSegmentDestination { index: 0xFF })?;
    let destination = base
        .checked_add(relative)
        .ok_or(DspFirmwareError::InvalidSegmentDestination { index: 0xFF })?;
    let end = destination
        .checked_add(size_bytes)
        .ok_or(DspFirmwareError::InvalidSegmentDestination { index: 0xFF })?;
    let region_end = base
        .checked_add(region_size)
        .ok_or(DspFirmwareError::InvalidSegmentDestination { index: 0xFF })?;
    if end > region_end || end > DSP_RAM_SIZE {
        return Err(DspFirmwareError::InvalidSegmentDestination { index: 0xFF });
    }
    Ok((destination, end))
}

fn validate_dsp_firmware_memory_layout(
    memory_layout: u16,
    memory_type: u8,
    destination: usize,
    end: usize,
) -> Result<(), DspFirmwareError> {
    if destination == end {
        return Ok(());
    }
    let (base, shift) = if memory_type == 2 {
        (DSP_DATA_RAM_OFFSET, 8usize)
    } else {
        (0usize, 0usize)
    };
    let first = destination.saturating_sub(base) / DSP_RAM_BANK_SIZE;
    let last = (end - 1).saturating_sub(base) / DSP_RAM_BANK_SIZE;
    for bank in first..=last {
        let bit = shift + bank;
        if bit >= 16 || memory_layout & (1u16 << bit) == 0 {
            return Err(DspFirmwareError::MissingMemoryRegion {
                index: u8::try_from(bit).unwrap_or(u8::MAX),
            });
        }
    }
    Ok(())
}

impl DspFirmwareImage {
    fn parse(bytes: &[u8]) -> Result<Self, DspFirmwareError> {
        if bytes.len() < DSP_FIRMWARE_HEADER_SIZE {
            return Err(DspFirmwareError::Truncated);
        }
        if bytes.get(0x100..0x104) != Some(&b"DSP1"[..]) {
            return Err(DspFirmwareError::InvalidMagic);
        }
        let declared_size = usize::try_from(dsp_firmware_u32(bytes, 0x104))
            .map_err(|_| DspFirmwareError::InvalidDeclaredSize)?;
        if !(DSP_FIRMWARE_HEADER_SIZE..=bytes.len()).contains(&declared_size) {
            return Err(DspFirmwareError::InvalidDeclaredSize);
        }

        let memory_layout = dsp_firmware_u16(bytes, 0x108);
        let segment_count = usize::from(bytes[0x10E]);
        if !(1..=DSP_FIRMWARE_MAX_SEGMENTS).contains(&segment_count) {
            return Err(DspFirmwareError::InvalidSegmentCount);
        }

        let mut segments = Vec::new();
        segments
            .try_reserve_exact(segment_count)
            .map_err(|_| DspFirmwareError::AllocationFailed)?;
        for index in 0..segment_count {
            let record =
                DSP_FIRMWARE_SEGMENT_TABLE_OFFSET + index * DSP_FIRMWARE_SEGMENT_RECORD_SIZE;
            let file_offset = usize::try_from(dsp_firmware_u32(bytes, record))
                .map_err(|_| DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
            let start_words = dsp_firmware_u32(bytes, record + 4);
            let size_bytes = usize::try_from(dsp_firmware_u32(bytes, record + 8))
                .map_err(|_| DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
            let memory_type = bytes[record + 15];
            let file_end = file_offset
                .checked_add(size_bytes)
                .ok_or(DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
            if file_offset < DSP_FIRMWARE_HEADER_SIZE || file_end > declared_size {
                return Err(DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 });
            }

            let (destination, end) = dsp_firmware_destination(memory_type, start_words, size_bytes)
                .map_err(|error| match error {
                    DspFirmwareError::InvalidSegmentType(kind) => {
                        DspFirmwareError::InvalidSegmentType(kind)
                    }
                    _ => DspFirmwareError::InvalidSegmentDestination { index: index as u8 },
                })?;
            validate_dsp_firmware_memory_layout(memory_layout, memory_type, destination, end)
                .map_err(|error| match error {
                    DspFirmwareError::MissingMemoryRegion { index } => {
                        DspFirmwareError::MissingMemoryRegion { index }
                    }
                    _ => DspFirmwareError::InvalidSegmentDestination { index: index as u8 },
                })?;

            let expected_hash = &bytes[record + 16..record + 48];
            let actual_hash = crate::loader::ncsd::ncch::romfs::sha256::Sha256::digest(
                &bytes[file_offset..file_end],
            )
            .map_err(|_| DspFirmwareError::InvalidSegmentSourceRange { index: index as u8 })?;
            if expected_hash != actual_hash.as_slice() {
                return Err(DspFirmwareError::SegmentHashMismatch { index: index as u8 });
            }
            segments.push(DspFirmwareSegment {
                file_offset,
                destination_offset: destination,
                size_bytes,
                memory_type,
            });
        }

        let special_segment = if bytes[0x10F] & 0x02 != 0 {
            let memory_type = bytes[0x10D];
            let start_words = dsp_firmware_u32(bytes, 0x110);
            let declared_special_size = dsp_firmware_u32(bytes, 0x114);
            if usize::try_from(declared_special_size).unwrap_or(0)
                < DSP_FIRMWARE_SPECIAL_SEGMENT_SIZE
            {
                return Err(DspFirmwareError::InvalidSpecialSegment);
            }
            let (destination, end) = dsp_firmware_destination(
                memory_type,
                start_words,
                DSP_FIRMWARE_SPECIAL_SEGMENT_SIZE,
            )
            .map_err(|_| DspFirmwareError::InvalidSpecialSegment)?;
            validate_dsp_firmware_memory_layout(memory_layout, memory_type, destination, end)
                .map_err(|_| DspFirmwareError::InvalidSpecialSegment)?;
            Some(DspFirmwareSpecialSegment {
                destination_offset: destination,
                memory_type,
            })
        } else {
            None
        };

        Ok(Self {
            segments,
            special_segment,
            recv_data_on_start: bytes[0x10F] & 1 != 0,
        })
    }

    fn copy_selected_range(
        memory: &mut [u8],
        source: &[u8],
        source_offset: usize,
        destination: usize,
        size_bytes: usize,
        memory_type: u8,
        program_mask: u16,
        data_mask: u16,
    ) {
        let (base, mask) = if memory_type == 2 {
            (DSP_DATA_RAM_OFFSET, data_mask & 0x00FF)
        } else {
            (0usize, program_mask & 0x00FF)
        };
        let mut copied = 0usize;
        while copied < size_bytes {
            let current = destination + copied;
            let bank = (current - base) / DSP_RAM_BANK_SIZE;
            let in_bank = (current - base) % DSP_RAM_BANK_SIZE;
            let chunk = (size_bytes - copied).min(DSP_RAM_BANK_SIZE - in_bank);
            if bank < 8 && mask & (1u16 << bank) != 0 {
                let source_start = source_offset + copied;
                memory[current..current + chunk]
                    .copy_from_slice(&source[source_start..source_start + chunk]);
            }
            copied += chunk;
        }
    }

    fn apply(&self, firmware: &[u8], memory: &mut [u8], program_mask: u16, data_mask: u16) {
        for segment in &self.segments {
            Self::copy_selected_range(
                memory,
                firmware,
                segment.file_offset,
                segment.destination_offset,
                segment.size_bytes,
                segment.memory_type,
                program_mask,
                data_mask,
            );
        }
        if let Some(special) = self.special_segment {
            let zeros = [0u8; DSP_FIRMWARE_SPECIAL_SEGMENT_SIZE];
            Self::copy_selected_range(
                memory,
                &zeros,
                0,
                special.destination_offset,
                DSP_FIRMWARE_SPECIAL_SEGMENT_SIZE,
                special.memory_type,
                program_mask,
                data_mask,
            );
        }
    }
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
    id: u16,
    format: Format,
    stereo: bool,
}

#[derive(Clone, Debug)]
struct Playing {
    id: u16,
    frames: Vec<[i16; 2]>,
    looping: bool,
    position: f64,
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
    rate: f32,
    nearest: bool,
    /// Gains per intermediate mixer: front-left, front-right, rear-left, rear-right.
    gain: [[f32; 4]; 3],
    filters: SourceFilters,
    coefficients: [i16; 16],
    queue: VecDeque<QueuedBuffer>,
    playing: Option<Playing>,
    adpcm_yn: [i16; 2],
    sync_count: u16,
    current_buffer_id: u16,
    last_buffer_id: u16,
    buffer_finished: bool,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            enabled: false,
            format: Format::Pcm8,
            stereo: false,
            rate: 1.0,
            nearest: false,
            gain: [[0.0; 4]; 3],
            filters: SourceFilters::default(),
            coefficients: [0; 16],
            queue: VecDeque::new(),
            playing: None,
            adpcm_yn: [0; 2],
            sync_count: 0,
            current_buffer_id: 0,
            last_buffer_id: 0,
            buffer_finished: false,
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
    recv_data_on_start: bool,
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
            recv_data_on_start: false,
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

    /// Validates a caller-supplied DSP1 image and maps its selected segments into DSP RAM.
    ///
    /// Segment SHA-256 hashes, source bounds, destination bounds and memory-region
    /// masks are checked before the shared RAM is changed. The RSA signature at
    /// the start of the image is not verified by this HLE implementation.
    pub fn load_component(
        &mut self,
        firmware: &[u8],
        program_mask: u16,
        data_mask: u16,
    ) -> Result<(), DspFirmwareError> {
        let image = DspFirmwareImage::parse(firmware)?;

        // Stage the complete RAM image first: a malformed component or a failed
        // allocation must not leave half of the DSP memory overwritten.
        let mut staged = Vec::new();
        staged
            .try_reserve_exact(DSP_RAM_SIZE)
            .map_err(|_| DspFirmwareError::AllocationFailed)?;
        staged.resize(DSP_RAM_SIZE, 0);
        if !self.ram.read_bytes(0, &mut staged) {
            return Err(DspFirmwareError::MemoryReadFailed);
        }
        image.apply(firmware, &mut staged, program_mask, data_mask);
        if !self.ram.write_bytes(0, &staged) {
            return Err(DspFirmwareError::MemoryWriteFailed);
        }
        self.recv_data_on_start = image.recv_data_on_start;
        Ok(())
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

    /// HLE does not execute or finalize DSP firmware; unloading the component
    /// therefore has no DSP-side machine state to tear down.
    pub fn unload_component(&mut self) {
        self.recv_data_on_start = false;
    }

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
        }
        let volumes = [
            self.master_volume,
            self.aux_return_volume[0],
            self.aux_return_volume[1],
        ];
        let mut samples = [0i16; SAMPLES_PER_FRAME * 2];
        for sample in 0..SAMPLES_PER_FRAME {
            let (mut left, mut right) = (0f32, 0f32);
            for (bus, frame) in buses.iter().enumerate() {
                let quad = frame[sample];
                if self.output_format == 0 {
                    let mono = (quad[0] + quad[1] + quad[2] + quad[3]) * volumes[bus] / 2.0;
                    left += mono;
                    right += mono;
                } else {
                    left += (quad[0] + quad[2]) * volumes[bus];
                    right += (quad[1] + quad[3]) * volumes[bus];
                }
            }
            samples[sample * 2] = left.clamp(-32768.0, 32767.0) as i16;
            samples[sample * 2 + 1] = right.clamp(-32768.0, 32767.0) as i16;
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
            let position = source.playing.as_ref().map_or(0, |p| p.position as u32);
            write_bank[status] = u8::from(source.enabled);
            write_bank[status + 1] = u8::from(source.buffer_finished);
            write_bank[status + 2..status + 4].copy_from_slice(&source.sync_count.to_le_bytes());
            write_u32(&mut write_bank, status + 4, encode_u32_dsp(position));
            write_bank[status + 8..status + 10]
                .copy_from_slice(&source.current_buffer_id.to_le_bytes());
            write_bank[status + 10..status + 12]
                .copy_from_slice(&source.last_buffer_id.to_le_bytes());
            source.buffer_finished = false;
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
            *source = Source::default();
        } else if bit(4) {
            source.queue.clear();
            source.playing = None;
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
            source.nearest = bank[offset + 0x38] == 2;
        }
        if bit(18) {
            let rate = read_f32(bank, offset + 0x34);
            source.rate = if rate.is_finite() && rate > 0.0 {
                rate.min(8.0)
            } else {
                1.0
            };
        }
        for bus in 0..3 {
            if bit(25 + bus as u32) {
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
        if bit(19) {
            let queue_dirty = read_u16(bank, offset + 0x4A);
            for slot in 0..4 {
                if queue_dirty & (1 << slot) == 0 {
                    continue;
                }
                let buffer = offset + 0x4C + slot * 20;
                let flags = bank[buffer + 0xE];
                let looping = bank[buffer + 0xF] != 0;
                let queued = QueuedBuffer {
                    physical_address: decode_u32_dsp(read_u32(bank, buffer)),
                    length: decode_u32_dsp(read_u32(bank, buffer + 4)),
                    adpcm_yn: [
                        read_u16(bank, buffer + 0xA) as i16,
                        read_u16(bank, buffer + 0xC) as i16,
                    ],
                    adpcm_dirty: flags != 0,
                    looping,
                    id: read_u16(bank, buffer + 0x10),
                    format: source.format,
                    stereo: source.stereo,
                };
                source.queue.push_back(queued);
            }
            write_u16(bank, offset + 0x4A, 0);
        }
        if bit(30) {
            let flags2 = read_u16(bank, offset + 0xBC);
            source.queue.push_back(QueuedBuffer {
                physical_address: decode_u32_dsp(read_u32(bank, offset + 0xAC)),
                length: decode_u32_dsp(read_u32(bank, offset + 0xB0)),
                adpcm_yn: [
                    read_u16(bank, offset + 0xB8) as i16,
                    read_u16(bank, offset + 0xBA) as i16,
                ],
                adpcm_dirty: flags2 & 1 != 0,
                looping: flags2 & 2 != 0,
                id: read_u16(bank, offset + 0xBE),
                format: source.format,
                stereo: source.stereo,
            });
        }
        if bit(21) {
            let position = decode_u32_dsp(read_u32(bank, offset + 0xA4));
            if let Some(playing) = source.playing.as_mut() {
                playing.position = f64::from(position);
            }
        }
        if bit(16) {
            source.enabled = bank[offset + 0xA0] != 0;
        }
        write_u32(bank, offset, 0);
    }
}

type QuadFrame = [[f32; 4]; SAMPLES_PER_FRAME];

fn mix_source(source: &mut Source, physical: &GpuPhysicalMemory, out: &mut [QuadFrame; 3]) {
    if !source.enabled {
        return;
    }
    let step = f64::from(source.rate);
    for sample in 0..SAMPLES_PER_FRAME {
        if source.playing.is_none() && !start_next_buffer(source, physical) {
            // Out of buffers: the voice stops, like the real DSP's status shows.
            source.enabled = false;
            return;
        }
        let Some(playing) = source.playing.as_mut() else {
            return;
        };
        let length = playing.frames.len();
        let index = (playing.position as usize).min(length - 1);
        let fraction = (playing.position - index as f64) as f32;
        let current = playing.frames[index];
        let value = if source.nearest || index + 1 >= length {
            [f32::from(current[0]), f32::from(current[1])]
        } else {
            let next = playing.frames[index + 1];
            [
                f32::from(current[0]) + (f32::from(next[0]) - f32::from(current[0])) * fraction,
                f32::from(current[1]) + (f32::from(next[1]) - f32::from(current[1])) * fraction,
            ]
        };
        let value = if source.filters.active() {
            let filtered = source.filters.process([
                value[0].round().clamp(-32768.0, 32767.0) as i16,
                value[1].round().clamp(-32768.0, 32767.0) as i16,
            ]);
            [f32::from(filtered[0]), f32::from(filtered[1])]
        } else {
            value
        };
        for (bus, frame) in out.iter_mut().enumerate() {
            let gain = &source.gain[bus];
            frame[sample][0] += value[0] * gain[0];
            frame[sample][1] += value[1] * gain[1];
            frame[sample][2] += value[0] * gain[2];
            frame[sample][3] += value[1] * gain[3];
        }

        playing.position += step;
        if playing.position >= length as f64 {
            if playing.looping {
                playing.position -= length as f64;
                if playing.position >= length as f64 {
                    playing.position = 0.0;
                }
            } else {
                let id = playing.id;
                source.last_buffer_id = id;
                source.buffer_finished = true;
                source.playing = None;
                if source.queue.is_empty() {
                    // Nothing left to play: the voice stops in this same frame.
                    source.enabled = false;
                    return;
                }
            }
        }
    }
}

/// Moves the next queued buffer into playback. Returns false when none is left.
fn start_next_buffer(source: &mut Source, physical: &GpuPhysicalMemory) -> bool {
    while let Some(buffer) = source.queue.pop_front() {
        if buffer.adpcm_dirty {
            source.adpcm_yn = buffer.adpcm_yn;
        }
        let Some(frames) = decode_buffer(source, &buffer, physical) else {
            continue;
        };
        if frames.is_empty() {
            continue;
        }
        source.current_buffer_id = buffer.id;
        source.playing = Some(Playing {
            id: buffer.id,
            frames,
            looping: buffer.looping,
            position: 0.0,
        });
        return true;
    }
    false
}

fn decode_buffer(
    source: &mut Source,
    buffer: &QueuedBuffer,
    physical: &GpuPhysicalMemory,
) -> Option<Vec<[i16; 2]>> {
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
        dsp: &Dsp,
        region: usize,
        index: usize,
        address: u32,
        length: u32,
        gain: f32,
    ) {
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

    fn flat_voice(dsp: &Dsp, region: usize, address: u32, extra_dirty: u32) -> usize {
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
    fn dsp_reads_newest_bank_and_publishes_into_the_other_bank() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(3210));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&dsp, 0, 0, address, 160, 1.0);
        // The input bank's final-sample buffer is not owned by the DSP.
        put(&dsp, 0, OFF_FINAL_SAMPLES, &[0x34, 0x12]);

        assert_eq!(dsp.mix_frame(&physical), 1);
        assert_eq!(final_samples(&dsp, 1)[0], 3210);
        assert_eq!(get(&dsp, 0, OFF_FINAL_SAMPLES, 2), [0x34, 0x12]);
        assert_eq!(get(&dsp, 0, OFF_SOURCE_CONFIGURATIONS, 4), [0, 0, 0, 0]);
        assert_eq!(get(&dsp, 1, OFF_SOURCE_STATUSES, 1), [1]);
    }

    #[test]
    fn rear_channels_fold_into_the_stereo_output() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        let base = flat_voice(&dsp, 0, address, 0);
        // Left rear gain 0.5 adds to the left output; right channels are 1.0.
        put_f32(&dsp, 0, base + 0x0C, 0.5);
        dsp.mix_frame(&physical);
        let out = final_samples(&dsp, 1);
        assert_eq!((out[0], out[1]), (1500, 1000));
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
        start_pcm16_voice(&dsp, 0, 0, address, 160, 1.0);
        // Keep the main bus silent and route the voice to AUX 0.
        put_f32(&dsp, 0, voice + 0x04, 0.0);
        put_f32(&dsp, 0, voice + 0x08, 0.0);
        put_f32(&dsp, 0, voice + 0x14, 1.0);
        put_f32(&dsp, 0, voice + 0x18, 1.0);
        put_u32(
            &dsp,
            0,
            voice,
            (1 << 0) | (1 << 1) | (1 << 16) | (1 << 25) | (1 << 26) | (1 << 30),
        );

        assert_eq!(dsp.mix_frame(&physical), 1);
        assert_eq!(final_samples(&dsp, 1)[0], 0, "AUX return starts empty");
        let first_aux_sample = get(&dsp, 1, OFF_INTERMEDIATE_MIX_SAMPLES, 4);
        assert_eq!(
            i32::from_le_bytes(first_aux_sample.try_into().unwrap()),
            1000
        );

        // The application post-processes the returned AUX samples and
        // publishes the output bank as the next input bank.
        put_u16(&dsp, 1, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 1, OFF_INTERMEDIATE_MIX_SAMPLES, 2000);
        assert_eq!(dsp.mix_frame(&physical), 0);
        assert_eq!(final_samples(&dsp, 0)[0], 1000, "2000 * AUX return 0.5");
    }

    #[test]
    fn auxiliary_mixer_reaches_the_output_through_its_return_volume() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        let base = flat_voice(&dsp, 0, address, 1 << 26);
        put_f32(&dsp, 0, base + 0x14, 1.0);
        put_f32(&dsp, 0, base + 0x18, 1.0);
        dsp.mix_frame(&physical);
        // Return volume is still zero: only the main mixer is audible.
        assert_eq!(final_samples(&dsp, 1)[0], 1000);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 24);
        put_f32(&dsp, 0, OFF_DSP_CONFIGURATION + 8, 0.5);
        flat_voice(&dsp, 0, address, 1 << 26);
        put_f32(&dsp, 0, OFF_SOURCE_CONFIGURATIONS + 0x14, 1.0);
        put_f32(&dsp, 0, OFF_SOURCE_CONFIGURATIONS + 0x18, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[0], 1500);
    }

    #[test]
    fn mono_output_format_sums_all_channels_and_halves() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 26);
        put_u16(&dsp, 0, OFF_DSP_CONFIGURATION + 0x16, 0);
        flat_voice(&dsp, 0, address, 0);
        dsp.mix_frame(&physical);
        let out = final_samples(&dsp, 1);
        // (1000 + 1000) / 2 on both channels.
        assert_eq!((out[0], out[1]), (1000, 1000));
    }

    #[test]
    fn simple_filter_scales_by_its_fixed_point_coefficient() {
        let mut dsp = Dsp::new().unwrap();
        let (physical, address) = physical_with(&constant_samples(1000));
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        let base = flat_voice(&dsp, 0, address, (1 << 22) | (1 << 23));
        put_u16(&dsp, 0, base + 0x3A, 1);
        put_u16(&dsp, 0, base + 0x3C, 1 << 14); // b0 = 0.5
        put_u16(&dsp, 0, base + 0x3E, 0); // a1 = 0
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[10], 500);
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
        assert!(dsp.write_pipe(AUDIO_PIPE, &[1, 0, 0, 0]));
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
        start_pcm16_voice(&dsp, 0, 3, address, 200, 0.5);
        let region = dsp.mix_frame(&physical);
        assert_eq!(region, 1);
        let mix = final_samples(&dsp, 1);
        assert_eq!(mix[0], 0);
        assert_eq!(mix[2], 50); // 100 * 0.5
        assert_eq!(mix[2 * 159], 7950); // 15900 * 0.5
        assert_eq!(mix[2 * 159 + 1], 7950);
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
        assert_eq!(mix[2 * 39], 9950); // sample 199 * 100 * 0.5
        assert_eq!(mix[2 * 40], 0, "silence after the buffer ends");
        let raw = get(&dsp, 1, status, 12);
        assert_eq!(raw[0], 0, "voice disabled when queue empties");
        assert_eq!(raw[1], 1, "buffer finished flag");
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
        let dirty: u32 = (1 << 0) | (1 << 1) | (1 << 16) | (1 << 18) | (1 << 25) | (1 << 30);
        put_u32(&dsp, 0, base, dirty);
        put_f32(&dsp, 0, base + 0x04, 1.0);
        put_f32(&dsp, 0, base + 0x08, 1.0);
        put_f32(&dsp, 0, base + 0x34, 2.0);
        put(&dsp, 0, base + 0xA0, &[1]);
        put_u32(&dsp, 0, base + 0xAC, encode_u32_dsp(address));
        put_u32(&dsp, 0, base + 0xB0, encode_u32_dsp(400));
        put_u16(&dsp, 0, base + 0xB4, 1); // mono PCM8
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        assert_eq!(mix[2], 2 << 8, "second output is input sample 2");
        assert_eq!(mix[2 * 10], 20 << 8);
    }

    #[test]
    fn adpcm_voice_decodes_with_coefficients() {
        let mut dsp = Dsp::new().unwrap();
        // One ADPCM frame: predictor 0, scale 0, nibbles 1,2,3,... 14 samples.
        let mut frame = vec![0x00u8];
        for pair in 0..7u8 {
            frame.push(((pair * 2 + 1) << 4) | (pair * 2 + 2));
        }
        let (physical, address) = physical_with(&frame);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        // Coefficients: c0 = 0, c1 = 0 (pure scaled nibbles).
        let base = OFF_SOURCE_CONFIGURATIONS;
        let dirty: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 16) | (1 << 25) | (1 << 30);
        put_u32(&dsp, 0, base, dirty);
        put_f32(&dsp, 0, base + 0x04, 1.0);
        put_f32(&dsp, 0, base + 0x08, 1.0);
        put(&dsp, 0, base + 0xA0, &[1]);
        put_u32(&dsp, 0, base + 0xAC, encode_u32_dsp(address));
        put_u32(&dsp, 0, base + 0xB0, encode_u32_dsp(14));
        put_u16(&dsp, 0, base + 0xB4, 1 | (2 << 2)); // mono ADPCM
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        // value = (nibble << 11 + 0x400) >> 11 == sign-extended nibble.
        let signed = |n: usize| i16::from(((n as u8) << 4) as i8 >> 4);
        for n in 0..14usize {
            assert_eq!(mix[2 * n], signed(n + 1), "sample {n}");
        }
    }

    #[test]
    fn looping_buffer_wraps_instead_of_finishing() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = (0..50i16).flat_map(|i| (i + 1).to_le_bytes()).collect();
        let (physical, address) = physical_with(&samples);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&dsp, 0, 0, address, 50, 1.0);
        // Looping flag lives in flags2 bit 1 of the embedded buffer.
        put_u16(&dsp, 0, OFF_SOURCE_CONFIGURATIONS + 0xBC, 2);
        dsp.mix_frame(&physical);
        let mix = final_samples(&dsp, 1);
        assert_eq!(mix[2 * 50], 1, "restarts at the first sample");
        assert_eq!(mix[2 * 159], 10, "159 % 50 = 9 -> sample value 10");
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
        start_pcm16_voice(&dsp, 0, 0, address, 160, 1.0);
        start_pcm16_voice(&dsp, 0, 1, address, 160, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[0], 32767, "60000 clips");
        // Halve the master volume next frame.
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 2);
        put_u32(&dsp, 0, OFF_DSP_CONFIGURATION, 1 << 16);
        put_f32(&dsp, 0, OFF_DSP_CONFIGURATION + 4, 0.5);
        start_pcm16_voice(&dsp, 0, 0, address, 160, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(final_samples(&dsp, 1)[0], 15000);
    }

    #[test]
    fn reset_flag_clears_a_playing_voice() {
        let mut dsp = Dsp::new().unwrap();
        let samples: Vec<u8> = vec![0x10; 2000];
        let (physical, address) = physical_with(&samples);
        put_u16(&dsp, 0, OFF_FRAME_COUNTER, 1);
        start_pcm16_voice(&dsp, 0, 0, address, 1000, 1.0);
        dsp.mix_frame(&physical);
        assert_eq!(get(&dsp, 1, OFF_SOURCE_STATUSES, 1)[0], 1);
        put_u32(&dsp, 0, OFF_SOURCE_CONFIGURATIONS, 1 << 29);
        dsp.mix_frame(&physical);
        assert_eq!(get(&dsp, 1, OFF_SOURCE_STATUSES, 1)[0], 0);
        assert_eq!(final_samples(&dsp, 1)[0], 0);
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
        assert!(dsp.write_pipe(AUDIO_PIPE, &[1, 0, 0, 0]));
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
    fn dsp1_recv_data_on_start_flag_is_reserved_for_lle_not_hle_registers() {
        let mut dsp = Dsp::new().unwrap();
        let mut firmware = dsp_firmware_fixture();
        firmware[0x10F] |= 1;
        dsp.load_component(&firmware, 1, 1).unwrap();

        // The flag is consumed by the DSP firmware-start handshake in LLE.
        // HLE still exposes RecvData(0) only as its power/sleep query.
        assert_eq!(dsp.recv_data(0), Some(1));
        assert_eq!(dsp.recv_data_is_ready(0), Some(true));
        assert_eq!(dsp.recv_data(1), None);
        assert_eq!(dsp.recv_data_is_ready(2), None);

        dsp.unload_component();
        assert_eq!(dsp.recv_data(0), Some(1));
        assert_eq!(dsp.recv_data(1), None);
    }

    #[test]
    fn load_component_validates_hashes_and_maps_program_and_data_segments() {
        let mut dsp = Dsp::new().unwrap();
        let firmware = dsp_firmware_fixture();
        dsp.load_component(&firmware, 1, 1).unwrap();

        let mut program = [0u8; 8];
        let mut data = [0u8; 8];
        assert!(dsp.ram().read_bytes(0x40, &mut program));
        assert!(dsp.ram().read_bytes(DSP_DATA_RAM_OFFSET + 0x20, &mut data));
        assert_eq!(program, [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80]);
        assert_eq!(data, [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x17, 0x28]);
    }

    #[test]
    fn load_component_respects_requested_memory_bank_masks() {
        let mut dsp = Dsp::new().unwrap();
        let firmware = dsp_firmware_fixture();
        dsp.load_component(&firmware, 0, 1).unwrap();

        let mut program = [0xFFu8; 8];
        let mut data = [0u8; 8];
        assert!(dsp.ram().read_bytes(0x40, &mut program));
        assert!(dsp.ram().read_bytes(DSP_DATA_RAM_OFFSET + 0x20, &mut data));
        assert_eq!(program, [0; 8]);
        assert_eq!(data, [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x17, 0x28]);
    }

    #[test]
    fn load_component_can_cross_into_the_upper_data_ram_banks() {
        let mut dsp = Dsp::new().unwrap();
        let mut firmware = dsp_firmware_fixture();
        let data_offset = DSP_FIRMWARE_HEADER_SIZE + 8;
        let data_record = DSP_FIRMWARE_SEGMENT_TABLE_OFFSET + DSP_FIRMWARE_SEGMENT_RECORD_SIZE;
        let data = [0x91, 0x82, 0x73, 0x64, 0x55, 0x46, 0x37, 0x28];

        firmware[0x108..0x10A].copy_from_slice(&0x1801u16.to_le_bytes());
        firmware[data_record + 4..data_record + 8].copy_from_slice(&0xFFFFu32.to_le_bytes());
        firmware[data_offset..data_offset + data.len()].copy_from_slice(&data);
        let hash = crate::loader::ncsd::ncch::romfs::sha256::Sha256::digest(&data).unwrap();
        firmware[data_record + 16..data_record + 48].copy_from_slice(&hash);

        // A final segment may begin at the highest valid word address and
        // continue into the next 0x8000-byte data bank.
        dsp.load_component(&firmware, 1, 0x18).unwrap();
        let mut loaded = [0u8; 8];
        assert!(
            dsp.ram()
                .read_bytes(DSP_DATA_RAM_OFFSET + 0x1FFFE, &mut loaded)
        );
        assert_eq!(loaded, data);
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
