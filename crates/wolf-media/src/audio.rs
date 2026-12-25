//! Pure-Rust audio decoding (OGG Vorbis & Ogg Opus with `LOOPSTART`/`LOOPLENGTH`,
//! FLAC with Vorbis comments, MP4/M4A carrying AAC-LC/ALAC/MP3/Opus, raw ADTS AAC,
//! MP3, WAV PCM & ADPCM) plus Standard MIDI File (`MThd`) detection and the
//! [`MidiSynth`] backend hook.

mod decode;
mod format;
mod loop_cache;
mod loop_tags;
mod midi;
mod opus;
mod seek_anchors;
mod source;
mod stream;
mod stream_seek;

use std::sync::Arc;

use crate::MediaError;

pub use decode::{decode_audio, decode_audio_with_hint, decode_audio_with_limits};
use format::frames_to_duration_ms;
pub use format::{
    AudioFormat, detect_audio_format, is_midi, is_supported_audio, is_supported_audio_extension,
    normalize_audio_extension_hint,
};
pub use loop_cache::LOOP_HOT_CACHE_FRAMES;
pub(crate) use loop_tags::{resolve_loop_bounds, resolve_loop_bounds_u64};
pub use midi::{
    MAX_SF2_BYTES, MidiHeader, MidiSynth, NullMidiSynth, RustySynthMidi, SoundFontBank,
    parse_midi_header,
};
pub use opus::{OpusHead, parse_opus_head};
pub use seek_anchors::{DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES, MAX_SEEK_ANCHORS};
pub use source::AudioByteSource;
pub use stream::{AudioStream, AudioStreamStats, audio_duration_ms, audio_duration_ms_from_source};

/// Minimum accepted audio sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum accepted audio sample rate in Hz.
pub const MAX_SAMPLE_RATE: u32 = 192_000;
/// Default maximum encoded audio input size (`64 MiB`).
pub const MAX_AUDIO_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Default maximum decoded stereo frame count (`32_000_000` frames ~= 12 min @ 44.1 kHz).
pub const MAX_AUDIO_FRAMES: usize = 32_000_000;

/// Configurable safety bounds for audio decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioDecodeLimits {
    /// Maximum compressed/encoded input size in bytes.
    pub max_input_bytes: usize,
    /// Maximum decoded stereo sample frames.
    pub max_frames: usize,
}

impl Default for AudioDecodeLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: MAX_AUDIO_INPUT_BYTES,
            max_frames: MAX_AUDIO_FRAMES,
        }
    }
}

/// Decoded interleaved stereo `f32` PCM audio clip with optional loop metadata.
#[derive(Debug, Clone)]
pub struct AudioClip {
    /// Source sample rate in Hz (`8000..=192000`).
    pub sample_rate: u32,
    /// Interleaved stereo `f32` samples (`[L0, R0, L1, R1, ...]`). Length is always even and non-zero.
    pub samples: Arc<[f32]>,
    /// Optional loop start frame (0-based, e.g. from Vorbis `LOOPSTART` or WAV `smpl`).
    pub loop_start_frames: Option<u64>,
    /// Optional loop length in frames (e.g. from Vorbis `LOOPLENGTH` or `LOOPEND - LOOPSTART`).
    pub loop_length_frames: Option<u64>,
}

impl AudioClip {
    /// Validate and construct an [`AudioClip`] from interleaved stereo `f32` samples.
    pub fn new(
        sample_rate: u32,
        samples: Vec<f32>,
        loop_start_frames: Option<u64>,
        loop_length_frames: Option<u64>,
    ) -> Result<Self, MediaError> {
        validate_sample_rate(sample_rate)?;
        if samples.is_empty() || !samples.len().is_multiple_of(2) {
            return Err(MediaError::InvalidPcm(
                "interleaved stereo samples must be non-empty and even length".into(),
            ));
        }
        let frames = samples.len() / 2;
        if frames > MAX_AUDIO_FRAMES {
            return Err(MediaError::AudioFrameLimitExceeded {
                frames,
                limit: MAX_AUDIO_FRAMES,
            });
        }
        Ok(Self {
            sample_rate,
            samples: Arc::from(samples),
            loop_start_frames,
            loop_length_frames,
        })
    }

    /// Construct an [`AudioClip`] from stereo `[left, right]` frames.
    pub fn from_stereo_frames(sample_rate: u32, frames: &[[f32; 2]]) -> Result<Self, MediaError> {
        let mut samples = Vec::with_capacity(frames.len() * 2);
        for &[l, r] in frames {
            samples.push(l);
            samples.push(r);
        }
        Self::new(sample_rate, samples, None, None)
    }

    /// Decode an OGG Vorbis, Ogg Opus, FLAC, M4A/MP4, ADTS AAC, MP3, or WAV byte slice using default limits.
    pub fn decode(bytes: &[u8]) -> Result<Self, MediaError> {
        decode_audio(bytes)
    }

    /// Decode an OGG Vorbis, Ogg Opus, FLAC, M4A/MP4, ADTS AAC, MP3, or WAV byte slice with custom safety limits.
    pub fn decode_with_limits(bytes: &[u8], limits: AudioDecodeLimits) -> Result<Self, MediaError> {
        decode_audio_with_limits(bytes, None, limits)
    }

    /// Number of stereo frames (`samples.len() / 2`).
    #[inline]
    pub fn frame_count(&self) -> usize {
        self.samples.len() / 2
    }

    /// Total duration of the clip in seconds.
    #[inline]
    pub fn duration_seconds(&self) -> f64 {
        self.frame_count() as f64 / f64::from(self.sample_rate)
    }

    /// Total duration of the clip in whole milliseconds (clamped to `u32::MAX`).
    #[inline]
    pub fn duration_ms(&self) -> u32 {
        frames_to_duration_ms(self.frame_count() as u64, self.sample_rate)
    }

    /// Resolve effective `(loop_start, loop_end)` frame bounds clamped to the clip length.
    ///
    /// Guarantees `loop_start < loop_end <= self.frame_count()` for any valid non-empty clip.
    pub fn effective_loop_bounds(&self) -> (usize, usize) {
        resolve_loop_bounds(
            self.frame_count(),
            self.loop_start_frames,
            self.loop_length_frames,
        )
    }
}

/// Validate that a sample rate is within `MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE`.
pub fn validate_sample_rate(sample_rate: u32) -> Result<(), MediaError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(MediaError::InvalidSampleRate(sample_rate));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod source_tests;

#[cfg(test)]
mod stream_opt_tests;
