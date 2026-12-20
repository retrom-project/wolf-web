//! Playback parameters, channel groups, handles, and WOLF gain/pan/pitch math.

use crate::MediaError;

/// Default maximum concurrent voices in [`super::SoftwareMixer`].
pub const DEFAULT_MAX_VOICES: usize = 128;
/// Hard ceiling for configurable max voices.
pub const MAX_VOICES_CAP: usize = 256;
/// Maximum allowed linear gain multiplier.
pub const MAX_LINEAR_GAIN: f32 = 2.0;
/// Minimum allowed playback pitch/speed ratio.
pub const MIN_PITCH_RATIO: f32 = 0.01;
/// Maximum allowed playback pitch/speed ratio.
pub const MAX_PITCH_RATIO: f32 = 16.0;

/// Logical WOLF audio channel group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioGroup {
    /// Background music.
    Bgm,
    /// Background soundscape / ambience.
    Bgs,
    /// Sound effect.
    Se,
}

impl AudioGroup {
    #[inline]
    pub(super) fn index(self) -> usize {
        match self {
            Self::Bgm => 0,
            Self::Bgs => 1,
            Self::Se => 2,
        }
    }
}

/// Unique opaque handle to a playing voice inside [`super::SoftwareMixer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VoiceId(pub u64);

/// Convert WOLF native integer gain (`0..=256`) into a perceptual linear `0.0..=1.0` float
/// multiplier matching native DxLib / Browser Woditor `~(vol/100)^2.5` curve (`gain == 0` silent, #95).
#[inline]
pub fn wolf_gain_to_linear(gain: u16) -> f32 {
    if gain == 0 {
        return 0.0;
    }
    (f32::from(gain.min(256)) / 256.0).powf(2.5)
}

/// Convert WOLF native playback frequency percentage (`50..=200`, e.g. `100` = normal, `200` = 2x)
/// into a bounded pitch ratio aligned with `Sys[96]`/`Sys[98]` and `op=140` (#101).
#[inline]
pub fn wolf_pitch_percent_to_ratio(percent: u32) -> f32 {
    (percent as f32 / 100.0).clamp(0.5, 2.0)
}

/// Compute `(left_scale, right_scale)` using WOLF / DxLib linear balance (`-255..=255`).
///
/// - `pan == 0` -> `(1.0, 1.0)`
/// - `pan == -255` -> `(1.0, 0.0)`
/// - `pan == 255` -> `(0.0, 1.0)`
#[inline]
pub fn pan_gains(pan: i16) -> (f32, f32) {
    let p = i32::from(pan.clamp(-255, 255));
    let left = (255 - p.max(0)) as f32 / 255.0;
    let right = (255 + p.min(0)) as f32 / 255.0;
    (left, right)
}

/// Parameters for launching a voice in [`super::SoftwareMixer`].
#[derive(Debug, Clone, Copy)]
pub struct PlayParams {
    /// Logical group (BGM, BGS, or SE).
    pub group: AudioGroup,
    /// Linear gain (`0.0..=2.0`, default `1.0`).
    pub gain: f32,
    /// Stereo pan in WOLF native range (`-255..=255`, default `0`).
    pub pan: i16,
    /// Playback speed / pitch multiplier (`0.01..=16.0`, default `1.0`).
    pub pitch: f32,
    /// Whether the voice loops when reaching its loop end.
    pub looping: bool,
    /// Optional loop start override in source frames (falls back to [`crate::AudioClip::loop_start_frames`]).
    pub loop_start_frames: Option<u64>,
    /// Optional loop length override in source frames (falls back to [`crate::AudioClip::loop_length_frames`]).
    pub loop_length_frames: Option<u64>,
    /// Initial playback position in source frames (default `0.0`).
    pub start_frame: f64,
    /// Optional linear fade-in duration in seconds (`0.0` = immediate).
    pub fade_in_seconds: f32,
}

impl Default for PlayParams {
    fn default() -> Self {
        Self {
            group: AudioGroup::Se,
            gain: 1.0,
            pan: 0,
            pitch: 1.0,
            looping: false,
            loop_start_frames: None,
            loop_length_frames: None,
            start_frame: 0.0,
            fade_in_seconds: 0.0,
        }
    }
}

impl PlayParams {
    /// Default parameters for looping background music.
    pub fn bgm() -> Self {
        Self {
            group: AudioGroup::Bgm,
            looping: true,
            ..Self::default()
        }
    }

    /// Default parameters for looping background soundscapes.
    pub fn bgs() -> Self {
        Self {
            group: AudioGroup::Bgs,
            looping: true,
            ..Self::default()
        }
    }

    /// Default parameters for one-shot sound effects.
    pub fn se() -> Self {
        Self {
            group: AudioGroup::Se,
            looping: false,
            ..Self::default()
        }
    }

    /// Builder helper to set linear gain.
    pub fn with_gain(mut self, gain: f32) -> Self {
        self.gain = gain;
        self
    }

    /// Builder helper to set WOLF pan (`-255..=255`).
    pub fn with_pan(mut self, pan: i16) -> Self {
        self.pan = pan;
        self
    }

    /// Builder helper to set pitch multiplier.
    pub fn with_pitch(mut self, pitch: f32) -> Self {
        self.pitch = pitch;
        self
    }

    /// Builder helper to set looping behavior.
    pub fn with_looping(mut self, looping: bool) -> Self {
        self.looping = looping;
        self
    }

    /// Builder helper to override loop start and optional loop length in source frames.
    pub fn with_loop_range(mut self, start_frames: u64, length_frames: Option<u64>) -> Self {
        self.loop_start_frames = Some(start_frames);
        self.loop_length_frames = length_frames;
        self
    }

    /// Builder helper to set initial source frame cursor.
    pub fn with_start_frame(mut self, start_frame: f64) -> Self {
        self.start_frame = start_frame;
        self
    }

    /// Builder helper to set fade-in duration in seconds.
    pub fn with_fade_in(mut self, seconds: f32) -> Self {
        self.fade_in_seconds = seconds;
        self
    }
}

pub(super) fn validate_gain(gain: f32) -> Result<(), MediaError> {
    if !gain.is_finite() || !(0.0..=MAX_LINEAR_GAIN).contains(&gain) {
        return Err(MediaError::InvalidAudioParameter(format!(
            "gain {gain} must be finite and in 0.0..={MAX_LINEAR_GAIN}"
        )));
    }
    Ok(())
}

pub(super) fn validate_pitch(pitch: f32) -> Result<(), MediaError> {
    if !pitch.is_finite() || !(MIN_PITCH_RATIO..=MAX_PITCH_RATIO).contains(&pitch) {
        return Err(MediaError::InvalidAudioParameter(format!(
            "pitch {pitch} must be finite and in {MIN_PITCH_RATIO}..={MAX_PITCH_RATIO}"
        )));
    }
    Ok(())
}

pub(super) fn validate_play_params(params: &PlayParams) -> Result<(), MediaError> {
    validate_gain(params.gain)?;
    validate_pitch(params.pitch)?;
    if !params.start_frame.is_finite() || params.start_frame < 0.0 {
        return Err(MediaError::InvalidAudioParameter(
            "start_frame must be finite and >= 0".into(),
        ));
    }
    if !params.fade_in_seconds.is_finite() || params.fade_in_seconds < 0.0 {
        return Err(MediaError::InvalidAudioParameter(
            "fade_in_seconds must be finite and >= 0".into(),
        ));
    }
    Ok(())
}
