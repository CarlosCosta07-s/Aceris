//! DSP binary pipe: AAC decode requests.
//!
//! Guests send 32-byte messages (an 8-byte header plus a 24-byte payload) over
//! the binary pipe; the DSP replies with a message of the same size. Decode
//! requests carry the physical address and size of an ADTS buffer plus the two
//! destination addresses for the left/right 16-bit PCM output. The actual
//! bitstream decoding sits behind [`AacBackend`]; [`SymphoniaBackend`] is the
//! production implementation.

use crate::gpu::GpuPhysicalMemory;

pub const MESSAGE_SIZE: usize = 32;

const CODEC_DECODE_AAC: u16 = 1;
const CMD_INIT: u16 = 0;
const CMD_DECODE: u16 = 1;
const CMD_SHUTDOWN: u16 = 2;
const CMD_LOAD_STATE: u16 = 3;
const CMD_SAVE_STATE: u16 = 4;
const RESULT_SUCCESS: u32 = 0;
const RESULT_ERROR: u32 = 1;

/// Sample-rate codes used in decode replies.
const SAMPLE_RATES: [u32; 9] = [
    48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
];

/// One decoded AAC chunk, split into planar channels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecodedAac {
    pub sample_rate: u32,
    pub channels: Vec<Vec<i16>>,
}

/// Bitstream decoder behind the binary pipe.
pub trait AacBackend {
    fn reset(&mut self);
    /// Decodes every ADTS frame in `data`.
    fn decode(&mut self, data: &[u8]) -> Result<DecodedAac, String>;
}

/// A raw pipe message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinaryMessage {
    pub codec: u16,
    pub command: u16,
    pub result: u32,
    pub payload: [u8; 24],
}

impl BinaryMessage {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != MESSAGE_SIZE {
            return None;
        }
        let mut payload = [0u8; 24];
        payload.copy_from_slice(&bytes[8..]);
        Some(Self {
            codec: u16::from_le_bytes([bytes[0], bytes[1]]),
            command: u16::from_le_bytes([bytes[2], bytes[3]]),
            result: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            payload,
        })
    }

    pub fn to_bytes(self) -> [u8; MESSAGE_SIZE] {
        let mut out = [0u8; MESSAGE_SIZE];
        out[0..2].copy_from_slice(&self.codec.to_le_bytes());
        out[2..4].copy_from_slice(&self.command.to_le_bytes());
        out[4..8].copy_from_slice(&self.result.to_le_bytes());
        out[8..].copy_from_slice(&self.payload);
        out
    }

    fn word(&self, index: usize) -> u32 {
        u32::from_le_bytes(self.payload[index * 4..index * 4 + 4].try_into().unwrap())
    }

    fn set_word(&mut self, index: usize, value: u32) {
        self.payload[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn sample_rate_code(rate: u32) -> u32 {
    SAMPLE_RATES
        .iter()
        .position(|candidate| *candidate == rate)
        .unwrap_or(0) as u32
}

/// Handles one request and returns the reply.
pub fn handle_request(
    request: BinaryMessage,
    backend: &mut dyn AacBackend,
    memory: &mut GpuPhysicalMemory,
) -> BinaryMessage {
    let error = BinaryMessage {
        codec: 0,
        command: 0,
        result: RESULT_ERROR,
        payload: [0; 24],
    };
    if request.codec != CODEC_DECODE_AAC {
        return error;
    }
    match request.command {
        CMD_INIT => {
            backend.reset();
            BinaryMessage {
                result: RESULT_SUCCESS,
                ..request
            }
        }
        CMD_DECODE => decode(request, backend, memory),
        CMD_SHUTDOWN | CMD_LOAD_STATE | CMD_SAVE_STATE => BinaryMessage {
            result: RESULT_SUCCESS,
            ..request
        },
        _ => error,
    }
}

fn decode(
    request: BinaryMessage,
    backend: &mut dyn AacBackend,
    memory: &mut GpuPhysicalMemory,
) -> BinaryMessage {
    let (source, size) = (request.word(0), request.word(1));
    let destinations = [request.word(2), request.word(3)];
    // A failed decode still answers with a plausible frame description so the
    // guest keeps running (it simply plays silence).
    let mut reply = BinaryMessage {
        codec: request.codec,
        command: request.command,
        result: RESULT_SUCCESS,
        payload: [0; 24],
    };
    reply.set_word(0, sample_rate_code(48_000));
    reply.set_word(1, 2);
    reply.set_word(2, size);
    reply.set_word(5, 1024);

    let mut data = vec![0u8; size as usize];
    if memory.read(source, &mut data).is_err() {
        return reply;
    }
    let Ok(decoded) = backend.decode(&data) else {
        return reply;
    };
    if decoded.channels.is_empty() {
        return reply;
    }
    reply.set_word(0, sample_rate_code(decoded.sample_rate));
    reply.set_word(1, decoded.channels.len() as u32);
    reply.set_word(5, decoded.channels[0].len() as u32);
    for (channel, destination) in decoded.channels.iter().take(2).zip(destinations) {
        let bytes: Vec<u8> = channel.iter().flat_map(|s| s.to_le_bytes()).collect();
        if memory.write(destination, &bytes).is_err() {
            break;
        }
    }
    reply
}

/// Splits an ADTS stream into frames; returns (profile, rate index, channel
/// config, raw frame payloads).
fn split_adts(data: &[u8]) -> Result<(u8, u8, u8, Vec<&[u8]>), String> {
    let mut frames = Vec::new();
    let mut position = 0usize;
    let mut config = None;
    while position + 7 <= data.len() {
        let header = &data[position..];
        if header[0] != 0xFF || header[1] & 0xF0 != 0xF0 {
            return Err("lost ADTS sync".to_string());
        }
        let protection_absent = header[1] & 1 != 0;
        let profile = (header[2] >> 6) & 3;
        let rate_index = (header[2] >> 2) & 0xF;
        let channels = ((header[2] & 1) << 2) | (header[3] >> 6);
        let length = (usize::from(header[3] & 3) << 11)
            | (usize::from(header[4]) << 3)
            | usize::from(header[5] >> 5);
        let header_len = if protection_absent { 7 } else { 9 };
        if length < header_len || position + length > data.len() {
            return Err("truncated ADTS frame".to_string());
        }
        config.get_or_insert((profile, rate_index, channels));
        frames.push(&data[position + header_len..position + length]);
        position += length;
    }
    let (profile, rate_index, channels) = config.ok_or("no ADTS frames")?;
    Ok((profile, rate_index, channels, frames))
}

/// AAC-LC decoding through the `symphonia` codec.
#[derive(Default)]
pub struct SymphoniaBackend {
    decoder: Option<(u8, u8, u8, Box<dyn symphonia::core::codecs::Decoder>)>,
}

impl std::fmt::Debug for SymphoniaBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SymphoniaBackend")
            .field("open", &self.decoder.is_some())
            .finish()
    }
}

impl AacBackend for SymphoniaBackend {
    fn reset(&mut self) {
        self.decoder = None;
    }

    fn decode(&mut self, data: &[u8]) -> Result<DecodedAac, String> {
        use symphonia::core::audio::SampleBuffer;
        use symphonia::core::codecs::{CODEC_TYPE_AAC, CodecParameters, DecoderOptions};
        use symphonia::core::formats::Packet;

        let (profile, rate_index, channel_config, frames) = split_adts(data)?;
        let needs_new = self
            .decoder
            .as_ref()
            .is_none_or(|(p, r, c, _)| (*p, *r, *c) != (profile, rate_index, channel_config));
        if needs_new {
            // AudioSpecificConfig: object type, rate index, channel config.
            let object_type = profile + 1;
            let asc = [
                (object_type << 3) | (rate_index >> 1),
                ((rate_index & 1) << 7) | (channel_config << 3),
            ];
            let mut params = CodecParameters::new();
            params
                .for_codec(CODEC_TYPE_AAC)
                .with_extra_data(Box::new(asc));
            let decoder = symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .map_err(|error| error.to_string())?;
            self.decoder = Some((profile, rate_index, channel_config, decoder));
        }
        let (_, _, _, decoder) = self.decoder.as_mut().unwrap();
        let mut result = DecodedAac::default();
        for (index, frame) in frames.iter().enumerate() {
            let packet = Packet::new_from_slice(0, index as u64 * 1024, 1024, frame);
            let buffer = decoder.decode(&packet).map_err(|error| error.to_string())?;
            let spec = *buffer.spec();
            let channels = spec.channels.count();
            let mut samples = SampleBuffer::<i16>::new(buffer.capacity() as u64, spec);
            samples.copy_interleaved_ref(buffer);
            result.sample_rate = spec.rate;
            if result.channels.len() != channels {
                result.channels = vec![Vec::new(); channels];
            }
            for chunk in samples.samples().chunks_exact(channels) {
                for (channel, sample) in chunk.iter().enumerate() {
                    result.channels[channel].push(*sample);
                }
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::FCRAM_BASE;

    struct Fake(Result<DecodedAac, String>, u32);
    impl AacBackend for Fake {
        fn reset(&mut self) {
            self.1 += 1;
        }
        fn decode(&mut self, _data: &[u8]) -> Result<DecodedAac, String> {
            self.0.clone()
        }
    }

    fn request(command: u16, words: [u32; 6]) -> BinaryMessage {
        let mut message = BinaryMessage {
            codec: 1,
            command,
            result: 1,
            payload: [0; 24],
        };
        for (index, word) in words.into_iter().enumerate() {
            message.set_word(index, word);
        }
        message
    }

    #[test]
    fn message_round_trips_and_rejects_wrong_sizes() {
        let message = request(1, [1, 2, 3, 4, 5, 6]);
        assert_eq!(BinaryMessage::parse(&message.to_bytes()), Some(message));
        assert_eq!(BinaryMessage::parse(&[0; 31]), None);
    }

    #[test]
    fn init_resets_the_backend_and_succeeds_and_unknown_codecs_fail() {
        let mut memory = GpuPhysicalMemory::new();
        let mut backend = Fake(Err("x".into()), 0);
        let reply = handle_request(request(0, [0; 6]), &mut backend, &mut memory);
        assert_eq!((reply.result, backend.1), (0, 1));
        let mut bad = request(0, [0; 6]);
        bad.codec = 2;
        assert_eq!(handle_request(bad, &mut backend, &mut memory).result, 1);
        let unknown = request(9, [0; 6]);
        assert_eq!(handle_request(unknown, &mut backend, &mut memory).result, 1);
    }

    #[test]
    fn decode_writes_planar_pcm_and_describes_the_frame() {
        let mut memory = GpuPhysicalMemory::new();
        let source = FCRAM_BASE + 0x1000;
        memory.write(source, &[0u8; 16]).unwrap();
        let mut backend = Fake(
            Ok(DecodedAac {
                sample_rate: 44_100,
                channels: vec![vec![1, 2, 3], vec![-1, -2, -3]],
            }),
            0,
        );
        let left = FCRAM_BASE + 0x2000;
        let right = FCRAM_BASE + 0x3000;
        let reply = handle_request(
            request(1, [source, 16, left, right, 0, 0]),
            &mut backend,
            &mut memory,
        );
        assert_eq!(reply.result, 0);
        assert_eq!(reply.word(0), 1, "44.1 kHz code");
        assert_eq!((reply.word(1), reply.word(2), reply.word(5)), (2, 16, 3));
        let mut out = [0u8; 6];
        memory.read(right, &mut out).unwrap();
        assert_eq!(out, [0xFF, 0xFF, 0xFE, 0xFF, 0xFD, 0xFF]);
    }

    #[test]
    fn failed_decode_still_answers_with_a_default_frame_description() {
        let mut memory = GpuPhysicalMemory::new();
        let source = FCRAM_BASE;
        memory.write(source, &[0u8; 8]).unwrap();
        let mut backend = Fake(Err("bad".into()), 0);
        let reply = handle_request(
            request(1, [source, 8, FCRAM_BASE, FCRAM_BASE, 0, 0]),
            &mut backend,
            &mut memory,
        );
        assert_eq!(reply.result, 0);
        assert_eq!((reply.word(0), reply.word(1), reply.word(5)), (0, 2, 1024));
        // Unreadable source memory behaves the same way.
        let reply = handle_request(
            request(1, [0xDEAD_0000, 8, 0, 0, 0, 0]),
            &mut backend,
            &mut memory,
        );
        assert_eq!(reply.word(5), 1024);
    }

    #[test]
    fn adts_splitting_reads_header_fields_and_rejects_garbage() {
        // Two empty 7-byte frames: AAC-LC (profile 1), 44.1 kHz (index 4), stereo.
        let header = [0xFF, 0xF1, (1 << 6) | (4 << 2), (2 << 6), 0x00, 0xE0, 0xFC];
        let mut stream = header.to_vec();
        stream.extend(header);
        let (profile, rate, channels, frames) = split_adts(&stream).unwrap();
        assert_eq!((profile, rate, channels, frames.len()), (1, 4, 2, 2));
        assert!(split_adts(&[0u8; 16]).is_err());
        assert!(split_adts(&[]).is_err());
    }

    #[test]
    fn symphonia_backend_rejects_garbage_without_panicking() {
        let mut backend = SymphoniaBackend::default();
        assert!(backend.decode(&[0u8; 32]).is_err());
        let header = [0xFF, 0xF1, (1 << 6) | (4 << 2), (2 << 6), 0x01, 0x20, 0xFC];
        let mut stream = header.to_vec();
        stream.extend([0u8; 9]);
        // Whether the codec accepts or rejects the bogus payload, it must not panic.
        let _ = backend.decode(&stream);
    }
}
