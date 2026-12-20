//! Android audio output through AAudio (`libaaudio.so`, opened with `dlopen`).
//!
//! STATUS: compiled by CI for `aarch64-linux-android` and type-checked on Linux,
//! never run on a device. `libaaudio.so` exists from Android 8 (API 26); on older
//! devices (minSdk is 24) `open` returns `None` and the game runs silent.
//! The app thread pauses and flushes the stream while the Activity is in the
//! background, the quick menu is open or no game is running.

use aceris_core::System;
use aceris_core::dsp::Resampler;
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr;

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

const RTLD_NOW: c_int = 2;
const AAUDIO_DIRECTION_OUTPUT: i32 = 0;
const AAUDIO_FORMAT_PCM_I16: i32 = 1;
/// `AAUDIO_PERFORMANCE_MODE_NONE`: the default mixer path with a larger
/// buffer. Low-latency mode gives a buffer of a few milliseconds, which a
/// render loop that writes once per ~16.7 ms frame cannot keep filled.
const AAUDIO_PERFORMANCE_MODE_NONE: i32 = 10;
/// Target queue length. The app writes once per presented frame and frames
/// can jitter, so roughly five frames of audio are kept in the stream.
const TARGET_BUFFER_MILLIS: u32 = 80;
/// Extra host-side queue, bounded so a slow device cannot accumulate seconds
/// of stale audio. The oldest queued frames are discarded when this fills.
const MAX_PENDING_MILLIS: u32 = 100;
const AAUDIO_USAGE_GAME: i32 = 14;
/// Rate requested from the device; the core's 32728 Hz is resampled to it.
const OUTPUT_RATE: u32 = 48_000;

type CreateBuilderFn = unsafe extern "C" fn(*mut *mut c_void) -> i32;
type SetI32Fn = unsafe extern "C" fn(*mut c_void, i32);
type OpenStreamFn = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type BuilderDeleteFn = unsafe extern "C" fn(*mut c_void) -> i32;
type StreamFn = unsafe extern "C" fn(*mut c_void) -> i32;
type StreamStateFn = unsafe extern "C" fn(*mut c_void) -> i32;
type WaitForStateChangeFn = unsafe extern "C" fn(*mut c_void, i32, *mut i32, i64) -> i32;
type WriteFn = unsafe extern "C" fn(*mut c_void, *const c_void, i32, i64) -> i32;
type SetBufferSizeFn = unsafe extern "C" fn(*mut c_void, i32) -> i32;

const AAUDIO_OK: i32 = 0;
const STREAM_STATE_STARTING: i32 = 3;
const STREAM_STATE_STARTED: i32 = 4;
const STREAM_STATE_PAUSING: i32 = 5;
const STREAM_STATE_PAUSED: i32 = 6;
const STREAM_STATE_FLUSHING: i32 = 7;
const STREAM_STATE_FLUSHED: i32 = 8;
const STREAM_STATE_STOPPED: i32 = 10;
const STATE_CHANGE_TIMEOUT_NANOS: i64 = 100_000_000;

/// Per-interval AAudio write counters shown in the Android diagnostics overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AAudioWriteStats {
    pub write_calls: u64,
    pub requested_frames: u64,
    pub written_frames: u64,
    pub dropped_frames: u64,
    pub partial_writes: u64,
    pub errors: u64,
    pub last_error: Option<i32>,
}

/// Accounts for a single non-blocking AAudio write. Returns the number of
/// frames accepted so the caller can retain the remainder in its bounded queue.
fn record_write_result(
    stats: &mut AAudioWriteStats,
    requested_frames: u64,
    result: i32,
) -> u64 {
    stats.write_calls = stats.write_calls.saturating_add(1);
    stats.requested_frames = stats.requested_frames.saturating_add(requested_frames);
    if result < 0 {
        stats.errors = stats.errors.saturating_add(1);
        stats.last_error = Some(result);
        return 0;
    }

    let written_frames = result as u64;
    if written_frames > requested_frames {
        // The API contract never permits more than the requested frame count.
        stats.errors = stats.errors.saturating_add(1);
        stats.last_error = Some(i32::MIN);
        return 0;
    }

    stats.written_frames = stats.written_frames.saturating_add(written_frames);
    if written_frames < requested_frames {
        stats.partial_writes = stats.partial_writes.saturating_add(1);
    } else if requested_frames > 0 {
        stats.last_error = None;
    }
    written_frames
}

/// Appends stereo samples while keeping the pending host queue within its frame
/// limit. Overflow drops the oldest audio to prevent unbounded playback delay.
fn append_pending_samples(
    pending: &mut Vec<i16>,
    offset_samples: &mut usize,
    incoming: &[i16],
    max_frames: usize,
    dropped_frames: &mut u64,
) {
    debug_assert_eq!(incoming.len() % 2, 0);
    let incoming_frames = incoming.len() / 2;
    let pending_frames = pending.len().saturating_sub(*offset_samples) / 2;
    let overflow = pending_frames
        .saturating_add(incoming_frames)
        .saturating_sub(max_frames.max(1));
    let drop_pending = overflow.min(pending_frames);
    *offset_samples = offset_samples.saturating_add(drop_pending * 2);
    *dropped_frames = dropped_frames.saturating_add(drop_pending as u64);

    let drop_incoming = overflow.saturating_sub(drop_pending);
    *dropped_frames = dropped_frames.saturating_add(drop_incoming as u64);
    if drop_incoming < incoming_frames {
        pending.extend_from_slice(&incoming[drop_incoming * 2..]);
    }

    if *offset_samples >= pending.len() {
        pending.clear();
        *offset_samples = 0;
    } else if *offset_samples > 0 && *offset_samples >= pending.len() / 2 {
        pending.drain(..*offset_samples);
        *offset_samples = 0;
    }
}

/// Plays the DSP's mixed audio on the default output device.
pub struct AAudioOutput {
    library: *mut c_void,
    stream: *mut c_void,
    write: WriteFn,
    start: StreamFn,
    pause: StreamFn,
    flush: StreamFn,
    get_state: StreamStateFn,
    wait_for_state_change: WaitForStateChangeFn,
    close: StreamFn,
    resampler: Resampler,
    resampled: Vec<i16>,
    pending_samples: Vec<i16>,
    pending_offset_samples: usize,
    write_stats: AAudioWriteStats,
    muted: bool,
    paused: bool,
    game_usage: bool,
}

fn mute_samples(samples: &mut [i16], muted: bool) {
    if muted {
        samples.fill(0);
    }
}

fn load<F: Copy>(library: *mut c_void, name: &str) -> Option<F> {
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    let symbol = CString::new(name).ok()?;
    // SAFETY: `library` is a live dlopen handle and `symbol` is NUL-terminated.
    let address = unsafe { dlsym(library, symbol.as_ptr()) };
    if address.is_null() {
        return None;
    }
    // SAFETY: `F` is the matching `extern "C"` function-pointer type for the
    // AAudio prototype named by `name` and has the size of `address`.
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&address) })
}

impl AAudioOutput {
    /// Opens a 48 kHz stereo `i16` output stream, or `None` without AAudio.
    pub fn open() -> Option<Self> {
        let name = CString::new("libaaudio.so").ok()?;
        // SAFETY: plain dlopen of a system library by name.
        let library = unsafe { dlopen(name.as_ptr(), RTLD_NOW) };
        if library.is_null() {
            return None;
        }
        let output = Self::open_stream(library);
        if output.is_none() {
            // SAFETY: `library` came from dlopen above and nothing uses it now.
            unsafe { dlclose(library) };
        }
        output
    }

    fn open_stream(library: *mut c_void) -> Option<Self> {
        let create: CreateBuilderFn = load(library, "AAudio_createStreamBuilder")?;
        let set_direction: SetI32Fn = load(library, "AAudioStreamBuilder_setDirection")?;
        let set_rate: SetI32Fn = load(library, "AAudioStreamBuilder_setSampleRate")?;
        let set_channels: SetI32Fn = load(library, "AAudioStreamBuilder_setChannelCount")?;
        let set_format: SetI32Fn = load(library, "AAudioStreamBuilder_setFormat")?;
        let set_mode: SetI32Fn = load(library, "AAudioStreamBuilder_setPerformanceMode")?;
        // API 28+: identify Aceris output as game audio rather than media.
        // Older Android releases simply keep the system default.
        let set_usage: Option<SetI32Fn> = load(library, "AAudioStreamBuilder_setUsage");
        let game_usage = set_usage.is_some();
        let open_stream: OpenStreamFn = load(library, "AAudioStreamBuilder_openStream")?;
        let delete_builder: BuilderDeleteFn = load(library, "AAudioStreamBuilder_delete")?;
        let start: StreamFn = load(library, "AAudioStream_requestStart")?;
        let pause: StreamFn = load(library, "AAudioStream_requestPause")?;
        let flush: StreamFn = load(library, "AAudioStream_requestFlush")?;
        let get_state: StreamStateFn = load(library, "AAudioStream_getState")?;
        let wait_for_state_change: WaitForStateChangeFn =
            load(library, "AAudioStream_waitForStateChange")?;
        let write: WriteFn = load(library, "AAudioStream_write")?;
        let close: StreamFn = load(library, "AAudioStream_close")?;

        let mut builder: *mut c_void = ptr::null_mut();
        // SAFETY: `builder` is a valid out-pointer.
        if unsafe { create(&mut builder) } != 0 || builder.is_null() {
            return None;
        }
        let mut stream: *mut c_void = ptr::null_mut();
        // SAFETY: `builder` is the live builder created above; it is deleted exactly once.
        let status = unsafe {
            set_direction(builder, AAUDIO_DIRECTION_OUTPUT);
            set_rate(builder, OUTPUT_RATE as i32);
            set_channels(builder, 2);
            set_format(builder, AAUDIO_FORMAT_PCM_I16);
            set_mode(builder, AAUDIO_PERFORMANCE_MODE_NONE);
            if let Some(set_usage) = set_usage {
                set_usage(builder, AAUDIO_USAGE_GAME);
            }
            let status = open_stream(builder, &mut stream);
            delete_builder(builder);
            status
        };
        if status != 0 || stream.is_null() {
            return None;
        }
        // Enlarge the playable part of the buffer (clamped by AAudio to its
        // capacity) so frame-paced writes do not underrun and crackle.
        let get_capacity: Option<StreamStateFn> =
            load(library, "AAudioStream_getBufferCapacityInFrames");
        let set_buffer_size: Option<SetBufferSizeFn> =
            load(library, "AAudioStream_setBufferSizeInFrames");
        if let (Some(get_capacity), Some(set_buffer_size)) = (get_capacity, set_buffer_size) {
            let target =
                i32::try_from(OUTPUT_RATE * TARGET_BUFFER_MILLIS / 1000).unwrap_or(i32::MAX);
            // SAFETY: `stream` is open; both calls only query/resize its buffer.
            unsafe {
                let capacity = get_capacity(stream);
                let frames = if capacity > 0 {
                    target.min(capacity)
                } else {
                    target
                };
                set_buffer_size(stream, frames);
            }
        }
        // SAFETY: `stream` is the stream just opened.
        if unsafe { start(stream) } != 0 {
            // SAFETY: `stream` is open and unused afterwards.
            unsafe { close(stream) };
            return None;
        }
        Some(Self {
            library,
            stream,
            write,
            start,
            pause,
            flush,
            get_state,
            wait_for_state_change,
            close,
            resampler: Resampler::new(System::audio_sample_rate(), OUTPUT_RATE),
            resampled: Vec::new(),
            pending_samples: Vec::new(),
            pending_offset_samples: 0,
            write_stats: AAudioWriteStats::default(),
            muted: false,
            paused: false,
            game_usage,
        })
    }

    /// Waits for one asynchronous AAudio transition to leave its transient state.
    fn wait_for_transition(&self, transient: i32, operation: &str) -> Result<i32, String> {
        // SAFETY: the stream is open and owned by this output object.
        let mut state = unsafe { (self.get_state)(self.stream) };
        if state == transient {
            let mut next_state = state;
            // SAFETY: the stream is live; the output pointer is a valid local.
            let status = unsafe {
                (self.wait_for_state_change)(
                    self.stream,
                    transient,
                    &mut next_state,
                    STATE_CHANGE_TIMEOUT_NANOS,
                )
            };
            // Re-read the state even after timeout: the transition may have
            // completed at the boundary of the wait.
            // SAFETY: the stream remains open on this app thread.
            state = unsafe { (self.get_state)(self.stream) };
            if status != AAUDIO_OK && state == transient {
                return Err(format!(
                    "AAudio {operation} did not finish before the state-change timeout"
                ));
            }
        }
        Ok(state)
    }

    /// Pauses the output and discards queued samples; resumes from a clean queue.
    ///
    /// AAudio state changes are asynchronous, so each transition is observed
    /// before requesting the next one. This method is called only by the
    /// Android app thread, never by an audio callback.
    pub fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        let mut state = {
            // SAFETY: the stream is open and owned by this output object.
            unsafe { (self.get_state)(self.stream) }
        };

        if paused {
            if state == STREAM_STATE_STARTING {
                state = self.wait_for_transition(STREAM_STATE_STARTING, "start")?;
            }
            if state == STREAM_STATE_STARTED {
                // SAFETY: requestPause is valid for this output stream.
                let status = unsafe { (self.pause)(self.stream) };
                if status != AAUDIO_OK {
                    return Err(format!("AAudio requestPause failed (error {status})"));
                }
                state = self.wait_for_transition(STREAM_STATE_PAUSING, "pause")?;
            } else if state == STREAM_STATE_PAUSING {
                state = self.wait_for_transition(STREAM_STATE_PAUSING, "pause")?;
            }

            if state == STREAM_STATE_FLUSHING {
                state = self.wait_for_transition(STREAM_STATE_FLUSHING, "flush")?;
            }
            if state == STREAM_STATE_PAUSED {
                // SAFETY: requestFlush is valid after the output has reached PAUSED.
                let status = unsafe { (self.flush)(self.stream) };
                if status != AAUDIO_OK {
                    return Err(format!("AAudio requestFlush failed (error {status})"));
                }
                state = self.wait_for_transition(STREAM_STATE_FLUSHING, "flush")?;
            }
            if state != STREAM_STATE_FLUSHED {
                return Err(format!("AAudio cannot pause from stream state {state}"));
            }
            self.paused = true;
            self.discard_pending_audio();
        } else {
            if state == STREAM_STATE_STARTING {
                state = self.wait_for_transition(STREAM_STATE_STARTING, "start")?;
            }
            if state == STREAM_STATE_PAUSING {
                state = self.wait_for_transition(STREAM_STATE_PAUSING, "pause")?;
            }
            if state == STREAM_STATE_PAUSED {
                // A previous pause may have reached PAUSED but failed before
                // its flush completed. Discard those samples before restarting.
                // SAFETY: requestFlush is valid from PAUSED.
                let status = unsafe { (self.flush)(self.stream) };
                if status != AAUDIO_OK {
                    return Err(format!(
                        "AAudio requestFlush before resume failed (error {status})"
                    ));
                }
                state = self.wait_for_transition(STREAM_STATE_FLUSHING, "flush before resume")?;
            } else if state == STREAM_STATE_FLUSHING {
                state = self.wait_for_transition(STREAM_STATE_FLUSHING, "flush")?;
            }
            if state == STREAM_STATE_FLUSHED || state == STREAM_STATE_STOPPED {
                // SAFETY: requestStart resumes a paused/flushed output stream.
                let status = unsafe { (self.start)(self.stream) };
                if status != AAUDIO_OK {
                    return Err(format!("AAudio requestStart failed (error {status})"));
                }
                state = self.wait_for_transition(STREAM_STATE_STARTING, "resume")?;
            }
            if state != STREAM_STATE_STARTED {
                return Err(format!("AAudio cannot resume from stream state {state}"));
            }
            self.paused = false;
        }
        Ok(())
    }

    /// Mutes only the emulator's output while keeping the stream clock alive.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// True when the platform accepted the dedicated game-audio usage.
    pub fn uses_game_usage(&self) -> bool {
        self.game_usage
    }

    /// Queues interleaved stereo samples (core rate) without blocking.
    ///
    /// Any frames not accepted immediately remain in a bounded queue and are
    /// retried on the next frame. This keeps the audio clock moving without
    /// allowing host-side latency to grow without limit.
    pub fn feed(&mut self, samples: &[i16]) {
        if self.paused {
            return;
        }
        self.resampled.clear();
        if !samples.is_empty() {
            self.resampler.process(samples, &mut self.resampled);
        }
        mute_samples(&mut self.resampled, self.muted);
        let max_frames = (OUTPUT_RATE * MAX_PENDING_MILLIS / 1000) as usize;
        append_pending_samples(
            &mut self.pending_samples,
            &mut self.pending_offset_samples,
            &self.resampled,
            max_frames,
            &mut self.write_stats.dropped_frames,
        );

        let pending_frames =
            self.pending_samples.len().saturating_sub(self.pending_offset_samples) / 2;
        if pending_frames == 0 {
            return;
        }
        let frames = pending_frames as i32;
        let pending = &self.pending_samples[self.pending_offset_samples..];
        // SAFETY: the remaining slice contains exactly `frames` interleaved
        // stereo frames and stays alive for the duration of this synchronous write.
        let result = unsafe { (self.write)(self.stream, pending.as_ptr().cast(), frames, 0) };
        let written = record_write_result(&mut self.write_stats, pending_frames as u64, result);
        self.pending_offset_samples = self
            .pending_offset_samples
            .saturating_add(written as usize * 2);
        if self.pending_offset_samples >= self.pending_samples.len() {
            self.pending_samples.clear();
            self.pending_offset_samples = 0;
        } else if self.pending_offset_samples > 0
            && self.pending_offset_samples >= self.pending_samples.len() / 2
        {
            self.pending_samples.drain(..self.pending_offset_samples);
            self.pending_offset_samples = 0;
        }
    }

    fn discard_pending_audio(&mut self) {
        let pending_frames =
            self.pending_samples.len().saturating_sub(self.pending_offset_samples) / 2;
        self.write_stats.dropped_frames = self
            .write_stats
            .dropped_frames
            .saturating_add(pending_frames as u64);
        self.pending_samples.clear();
        self.pending_offset_samples = 0;
    }

    /// Returns and resets interval counters while preserving the last write error.
    pub fn take_diagnostic_summary(&mut self) -> String {
        // SAFETY: the stream is live and only accessed on the Android app thread.
        let state = unsafe { (self.get_state)(self.stream) };
        let snapshot = std::mem::take(&mut self.write_stats);
        self.write_stats.last_error = snapshot.last_error;
        let error = snapshot
            .last_error
            .map(|code| format!(" ERR:{code}"))
            .unwrap_or_default();
        format!(
            "S{state} W:{}/{} D:{} P:{} E:{}{error}",
            snapshot.written_frames,
            snapshot.requested_frames,
            snapshot.dropped_frames,
            snapshot.partial_writes,
            snapshot.errors,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AAudioWriteStats, STREAM_STATE_FLUSHED, STREAM_STATE_PAUSED, STREAM_STATE_STARTED,
        append_pending_samples, mute_samples, record_write_result,
    };

    fn is_silent_queue_state(state: i32) -> bool {
        state == STREAM_STATE_PAUSED || state == STREAM_STATE_FLUSHED
    }

    #[test]
    fn only_paused_or_flushed_streams_are_treated_as_silent_queue_states() {
        assert!(is_silent_queue_state(STREAM_STATE_PAUSED));
        assert!(is_silent_queue_state(STREAM_STATE_FLUSHED));
        assert!(!is_silent_queue_state(STREAM_STATE_STARTED));
    }

    #[test]
    fn muting_keeps_a_silent_buffer_with_the_same_length() {
        let mut samples = [1200, -800, 300, -100];
        let len = samples.len();
        mute_samples(&mut samples, true);
        assert_eq!(samples, [0; 4]);
        assert_eq!(samples.len(), len);

        samples.copy_from_slice(&[1200, -800, 300, -100]);
        mute_samples(&mut samples, false);
        assert_eq!(samples, [1200, -800, 300, -100]);
    }

    #[test]
    fn partial_nonblocking_write_retains_unwritten_stereo_frames() {
        let mut pending = Vec::new();
        let mut offset = 0;
        let mut stats = AAudioWriteStats::default();
        append_pending_samples(
            &mut pending,
            &mut offset,
            &[10, -10, 20, -20, 30, -30],
            16,
            &mut stats.dropped_frames,
        );

        let written = record_write_result(&mut stats, 3, 1);
        offset += written as usize * 2;
        assert_eq!(&pending[offset..], &[20, -20, 30, -30]);

        let remaining_frames = (pending.len() - offset) / 2;
        let written = record_write_result(&mut stats, remaining_frames as u64, 2);
        offset += written as usize * 2;
        assert_eq!(offset, pending.len());
        assert_eq!(stats.write_calls, 2);
        assert_eq!(stats.requested_frames, 5);
        assert_eq!(stats.written_frames, 3);
        assert_eq!(stats.partial_writes, 1);
        assert_eq!(stats.dropped_frames, 0);
    }

    #[test]
    fn bounded_audio_queue_discards_oldest_frames_when_full() {
        let mut pending = Vec::new();
        let mut offset = 0;
        let mut dropped = 0;
        append_pending_samples(
            &mut pending,
            &mut offset,
            &[1, 2, 3, 4, 5, 6, 7, 8],
            4,
            &mut dropped,
        );
        append_pending_samples(
            &mut pending,
            &mut offset,
            &[9, 10, 11, 12, 13, 14, 15, 16],
            4,
            &mut dropped,
        );

        assert_eq!(&pending[offset..], &[9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(dropped, 4);
        assert_eq!((pending.len() - offset) / 2, 4);
    }

    #[test]
    fn oversized_input_keeps_only_the_newest_frames() {
        let mut pending = Vec::new();
        let mut offset = 0;
        let mut dropped = 0;
        append_pending_samples(
            &mut pending,
            &mut offset,
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            4,
            &mut dropped,
        );

        assert_eq!(&pending[offset..], &[5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(dropped, 2);
    }

    #[test]
    fn negative_aaudio_results_are_recorded_without_consuming_frames() {
        let mut stats = AAudioWriteStats::default();
        assert_eq!(record_write_result(&mut stats, 8, -899), 0);
        assert_eq!(stats.errors, 1);
        assert_eq!(stats.last_error, Some(-899));
        assert_eq!(stats.requested_frames, 8);
        assert_eq!(stats.written_frames, 0);

        assert_eq!(record_write_result(&mut stats, 8, 8), 8);
        assert_eq!(stats.last_error, None);
    }
}

impl Drop for AAudioOutput {
    fn drop(&mut self) {
        // SAFETY: both handles are live and not used after this point.
        unsafe {
            (self.close)(self.stream);
            dlclose(self.library);
        }
    }
}
