//! Deterministic, WASM-friendly software stereo `f32` audio mixer.
//!
//! Supports BGM/BGS/SE voice groups, bounded voice counts, per-voice gain,
//! WOLF native stereo pan (`-255..=255`), fractional linear-interpolation pitch
//! & sample-rate resampling, sample-accurate loop-point wrapping, smooth fade
//! envelopes, and an optional [`MidiSynth`] mix hook.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::MediaError;
use crate::audio::{
    AudioClip, AudioStream, MidiSynth, resolve_loop_bounds, resolve_loop_bounds_u64,
    validate_sample_rate,
};

/// Default maximum concurrent voices in [`SoftwareMixer`].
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
    fn index(self) -> usize {
        match self {
            Self::Bgm => 0,
            Self::Bgs => 1,
            Self::Se => 2,
        }
    }
}

/// Unique opaque handle to a playing voice inside [`SoftwareMixer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VoiceId(pub u64);

/// Convert WOLF native integer gain (`0..=256`) into a linear `0.0..=1.0` float multiplier.
#[inline]
pub fn wolf_gain_to_linear(gain: u16) -> f32 {
    f32::from(gain.min(256)) / 256.0
}

/// Convert WOLF native playback frequency percentage (e.g. `100` = normal, `200` = 2x)
/// into a bounded pitch ratio.
#[inline]
pub fn wolf_pitch_percent_to_ratio(percent: u32) -> f32 {
    (percent as f32 / 100.0).clamp(MIN_PITCH_RATIO, MAX_PITCH_RATIO)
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

/// Parameters for launching a voice in [`SoftwareMixer`].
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
    /// Optional loop start override in source frames (falls back to [`AudioClip::loop_start_frames`]).
    pub loop_start_frames: Option<u64>,
    /// Optional loop length override in source frames (falls back to [`AudioClip::loop_length_frames`]).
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

#[derive(Debug, Clone, Copy)]
struct FadeEnvelope {
    start_gain: f32,
    target_gain: f32,
    elapsed_frames: u64,
    duration_frames: u64,
    stop_on_complete: bool,
}

enum VoiceSource {
    Clip(Arc<AudioClip>),
    Stream(Box<AudioStream>),
}

struct Voice {
    source: VoiceSource,
    sample_rate: u32,
    group: AudioGroup,
    /// Current fractional source frame index.
    cursor: f64,
    gain: f32,
    pan: i16,
    pitch: f32,
    looping: bool,
    loop_start_opt: Option<u64>,
    loop_len_opt: Option<u64>,
    loop_start: u64,
    loop_end: Option<u64>,
    paused: bool,
    fade: Option<FadeEnvelope>,
    finished: bool,
}

/// Pure-Rust software stereo `f32` mixer suitable for Web `AudioWorklet` and desktop callbacks.
pub struct SoftwareMixer {
    sample_rate: u32,
    max_voices: usize,
    next_voice_id: u64,
    master_gain: f32,
    group_gains: [f32; 3],
    voices: BTreeMap<VoiceId, Voice>,
    midi_synth: Option<Box<dyn MidiSynth>>,
    midi_scratch: Vec<f32>,
}

impl SoftwareMixer {
    /// Create a new [`SoftwareMixer`] at `sample_rate` Hz (`8000..=192000`) with [`DEFAULT_MAX_VOICES`].
    pub fn new(sample_rate: u32) -> Result<Self, MediaError> {
        Self::with_max_voices(sample_rate, DEFAULT_MAX_VOICES)
    }

    /// Create a new [`SoftwareMixer`] with an explicit voice limit (`1..=MAX_VOICES_CAP`).
    pub fn with_max_voices(sample_rate: u32, max_voices: usize) -> Result<Self, MediaError> {
        validate_sample_rate(sample_rate)?;
        if max_voices == 0 || max_voices > MAX_VOICES_CAP {
            return Err(MediaError::InvalidAudioParameter(format!(
                "max_voices {max_voices} must be in 1..={MAX_VOICES_CAP}"
            )));
        }
        Ok(Self {
            sample_rate,
            max_voices,
            next_voice_id: 1,
            master_gain: 1.0,
            group_gains: [1.0, 1.0, 1.0],
            voices: BTreeMap::new(),
            midi_synth: None,
            midi_scratch: Vec::new(),
        })
    }

    /// Output sample rate in Hz.
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Configured maximum number of concurrent voices.
    #[inline]
    pub fn max_voices(&self) -> usize {
        self.max_voices
    }

    /// Number of currently active voices.
    #[inline]
    pub fn active_voice_count(&self) -> usize {
        self.voices.len()
    }

    /// Return `true` if `id` is still active in the mixer.
    #[inline]
    pub fn is_voice_active(&self, id: VoiceId) -> bool {
        self.voices.contains_key(&id)
    }

    /// Return `Some(true)` if active voice `id` is backed by a streaming decoder,
    /// `Some(false)` if backed by a cached PCM [`AudioClip`], or `None` if inactive.
    #[inline]
    pub fn is_voice_streaming(&self, id: VoiceId) -> Option<bool> {
        self.voices
            .get(&id)
            .map(|v| matches!(v.source, VoiceSource::Stream(_)))
    }

    /// Number of currently active streaming voices.
    #[inline]
    pub fn streaming_voice_count(&self) -> usize {
        self.voices
            .values()
            .filter(|v| matches!(v.source, VoiceSource::Stream(_)))
            .count()
    }

    /// Query the current source-frame playback cursor of an active voice.
    #[inline]
    pub fn voice_position_frames(&self, id: VoiceId) -> Option<f64> {
        self.voices.get(&id).map(|v| v.cursor)
    }

    /// Query the current effective linear gain of an active voice.
    #[inline]
    pub fn voice_gain(&self, id: VoiceId) -> Option<f32> {
        self.voices.get(&id).map(|v| v.gain)
    }

    /// Master output gain (`0.0..=MAX_LINEAR_GAIN`).
    #[inline]
    pub fn master_gain(&self) -> f32 {
        self.master_gain
    }

    /// Set master output gain (`0.0..=MAX_LINEAR_GAIN`).
    pub fn set_master_gain(&mut self, gain: f32) -> Result<(), MediaError> {
        validate_gain(gain)?;
        self.master_gain = gain;
        Ok(())
    }

    /// Query the group gain for BGM, BGS, or SE.
    #[inline]
    pub fn group_gain(&self, group: AudioGroup) -> f32 {
        self.group_gains[group.index()]
    }

    /// Set the group gain (`0.0..=MAX_LINEAR_GAIN`) for BGM, BGS, or SE.
    pub fn set_group_gain(&mut self, group: AudioGroup, gain: f32) -> Result<(), MediaError> {
        validate_gain(gain)?;
        self.group_gains[group.index()] = gain;
        Ok(())
    }

    /// Attach or detach an optional [`MidiSynth`] backend mixed into [`Self::render_interleaved_f32`].
    pub fn set_midi_synth(&mut self, synth: Option<Box<dyn MidiSynth>>) {
        self.midi_synth = synth;
    }

    /// Access the attached [`MidiSynth`] mutably, if present.
    pub fn midi_synth_mut(&mut self) -> Option<&mut (dyn MidiSynth + 'static)> {
        self.midi_synth.as_deref_mut()
    }

    /// Start playing `clip` with the provided [`PlayParams`] and return its [`VoiceId`].
    pub fn play(
        &mut self,
        clip: Arc<AudioClip>,
        params: PlayParams,
    ) -> Result<VoiceId, MediaError> {
        if self.voices.len() >= self.max_voices {
            return Err(MediaError::VoiceLimitExceeded(self.max_voices));
        }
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
        let total_frames = clip.frame_count();
        if total_frames == 0 {
            return Err(MediaError::InvalidPcm("cannot play empty AudioClip".into()));
        }

        let sample_rate = clip.sample_rate;
        let loop_start_opt = params.loop_start_frames.or(clip.loop_start_frames);
        let loop_len_opt = params.loop_length_frames.or(clip.loop_length_frames);
        let (loop_start, loop_end) =
            resolve_loop_bounds(total_frames, loop_start_opt, loop_len_opt);

        let cursor = normalize_cursor(
            params.start_frame,
            params.looping,
            loop_start,
            loop_end,
            total_frames,
        );
        let finished = !params.looping && cursor >= total_frames as f64;

        let (initial_gain, fade) = self.build_fade_in(params.gain, params.fade_in_seconds);
        let id = self.allocate_voice_id();

        self.voices.insert(
            id,
            Voice {
                source: VoiceSource::Clip(clip),
                sample_rate,
                group: params.group,
                cursor,
                gain: initial_gain,
                pan: params.pan.clamp(-255, 255),
                pitch: params.pitch,
                looping: params.looping,
                loop_start_opt,
                loop_len_opt,
                loop_start: loop_start as u64,
                loop_end: Some(loop_end as u64),
                paused: false,
                fade,
                finished,
            },
        );
        Ok(id)
    }

    /// Start playing a chunked streaming [`AudioStream`] with the provided [`PlayParams`].
    ///
    /// Keeps only the compressed bytes and a small sliding PCM window in memory while
    /// preserving sample-accurate looping, pitch resampling, gain, pan, and fades.
    pub fn play_stream(
        &mut self,
        mut stream: AudioStream,
        params: PlayParams,
    ) -> Result<VoiceId, MediaError> {
        if self.voices.len() >= self.max_voices {
            return Err(MediaError::VoiceLimitExceeded(self.max_voices));
        }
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

        let sample_rate = stream.sample_rate();
        let loop_start_opt = params
            .loop_start_frames
            .or_else(|| stream.loop_start_frames());
        let loop_len_opt = params
            .loop_length_frames
            .or_else(|| stream.loop_length_frames());
        let mut loop_start = loop_start_opt.unwrap_or(0);
        let mut loop_end = match loop_len_opt {
            Some(len) if len > 0 => Some(loop_start.saturating_add(len)),
            _ => stream.known_total_frames(),
        };
        if let Some(end) = loop_end
            && end <= loop_start
        {
            loop_start = 0;
            loop_end = stream.known_total_frames();
        }

        let mut cursor = params.start_frame;
        if params.looping
            && let Some(end) = loop_end
            && cursor >= end as f64
        {
            let loop_len = (end - loop_start).max(1) as f64;
            cursor = loop_start as f64 + (cursor - loop_start as f64).rem_euclid(loop_len);
        }

        if params.looping {
            stream.set_watched_loop_start(Some(loop_start));
            // If starting past `loop_start`, capture its 8-byte boundary sample once up front
            // so linear interpolation across `loop_end - 1 -> loop_start` is bit-exact.
            if cursor > loop_start as f64 && stream.cached_loop_start_sample(loop_start).is_none() {
                let _ = stream.ensure_frame(loop_start)?;
            }
        }

        let start_idx = cursor.floor() as u64;
        if start_idx > 0 || stream.buffered_frames() == 0 {
            stream.seek_to_frame(start_idx)?;
        }

        let mut finished = false;
        if let Some(total) = stream.known_total_frames() {
            let (ls, le) = resolve_loop_bounds_u64(total, loop_start_opt, loop_len_opt);
            loop_start = ls;
            loop_end = Some(le);
            if params.looping {
                stream.set_watched_loop_start(Some(ls));
                cursor = normalize_cursor_u64(cursor, true, ls, le, total);
                if cursor > ls as f64 && stream.cached_loop_start_sample(ls).is_none() {
                    let _ = stream.ensure_frame(ls)?;
                }
                stream.seek_to_frame(cursor.floor() as u64)?;
            } else {
                cursor = cursor.min(total as f64);
                finished = cursor >= total as f64;
            }
        }

        let (initial_gain, fade) = self.build_fade_in(params.gain, params.fade_in_seconds);
        let id = self.allocate_voice_id();

        self.voices.insert(
            id,
            Voice {
                source: VoiceSource::Stream(Box::new(stream)),
                sample_rate,
                group: params.group,
                cursor,
                gain: initial_gain,
                pan: params.pan.clamp(-255, 255),
                pitch: params.pitch,
                looping: params.looping,
                loop_start_opt,
                loop_len_opt,
                loop_start,
                loop_end,
                paused: false,
                fade,
                finished,
            },
        );
        Ok(id)
    }

    fn build_fade_in(&self, gain: f32, fade_in_seconds: f32) -> (f32, Option<FadeEnvelope>) {
        let fade_frames = (f64::from(fade_in_seconds) * f64::from(self.sample_rate)).round() as u64;
        if fade_frames > 0 {
            (
                0.0,
                Some(FadeEnvelope {
                    start_gain: 0.0,
                    target_gain: gain,
                    elapsed_frames: 0,
                    duration_frames: fade_frames,
                    stop_on_complete: false,
                }),
            )
        } else {
            (gain, None)
        }
    }

    fn allocate_voice_id(&mut self) -> VoiceId {
        let id = VoiceId(self.next_voice_id);
        self.next_voice_id = self.next_voice_id.wrapping_add(1).max(1);
        id
    }

    /// Stop and remove a single voice. Returns `true` if the voice existed.
    pub fn stop(&mut self, id: VoiceId) -> bool {
        self.voices.remove(&id).is_some()
    }

    /// Stop and remove all voices in `group`.
    pub fn stop_group(&mut self, group: AudioGroup) {
        self.voices.retain(|_, v| v.group != group);
    }

    /// Stop all active voices (and stop the attached MIDI synth if any).
    pub fn stop_all(&mut self) {
        self.voices.clear();
        if let Some(midi) = &mut self.midi_synth {
            midi.stop();
        }
    }

    /// Pause or resume a specific voice.
    pub fn set_paused(&mut self, id: VoiceId, paused: bool) -> Result<(), MediaError> {
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.paused = paused;
        Ok(())
    }

    /// Pause or resume all voices belonging to `group`.
    pub fn set_group_paused(&mut self, group: AudioGroup, paused: bool) {
        for voice in self.voices.values_mut() {
            if voice.group == group {
                voice.paused = paused;
            }
        }
    }

    /// Update linear gain (`0.0..=MAX_LINEAR_GAIN`) on an active voice without restarting it.
    /// Clears any active fade envelope on that voice.
    pub fn set_gain(&mut self, id: VoiceId, gain: f32) -> Result<(), MediaError> {
        validate_gain(gain)?;
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.gain = gain;
        voice.fade = None;
        Ok(())
    }

    /// Update stereo pan (`-255..=255`) on an active voice without restarting it.
    pub fn set_pan(&mut self, id: VoiceId, pan: i16) -> Result<(), MediaError> {
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.pan = pan.clamp(-255, 255);
        Ok(())
    }

    /// Update playback pitch ratio (`MIN_PITCH_RATIO..=MAX_PITCH_RATIO`) on an active voice.
    pub fn set_pitch(&mut self, id: VoiceId, pitch: f32) -> Result<(), MediaError> {
        validate_pitch(pitch)?;
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.pitch = pitch;
        Ok(())
    }

    /// Seek an active voice to `frame` in source-clip frame units.
    pub fn seek_frames(&mut self, id: VoiceId, frame: f64) -> Result<(), MediaError> {
        if !frame.is_finite() || frame < 0.0 {
            return Err(MediaError::InvalidAudioParameter(
                "seek frame must be finite and >= 0".into(),
            ));
        }
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        match &mut voice.source {
            VoiceSource::Clip(clip) => {
                let total = clip.frame_count();
                let loop_end = voice.loop_end.unwrap_or(total as u64) as usize;
                voice.cursor = normalize_cursor(
                    frame,
                    voice.looping,
                    voice.loop_start as usize,
                    loop_end,
                    total,
                );
                voice.finished = !voice.looping && voice.cursor >= total as f64;
            }
            VoiceSource::Stream(stream) => {
                let mut target = frame;
                if voice.looping
                    && let Some(end) = voice.loop_end
                    && target >= end as f64
                {
                    let loop_len = (end - voice.loop_start).max(1) as f64;
                    target = voice.loop_start as f64
                        + (target - voice.loop_start as f64).rem_euclid(loop_len);
                }
                if voice.looping
                    && target > voice.loop_start as f64
                    && stream.cached_loop_start_sample(voice.loop_start).is_none()
                {
                    let _ = stream.ensure_frame(voice.loop_start)?;
                }
                stream.seek_to_frame(target.floor() as u64)?;
                if let Some(total) = stream.known_total_frames() {
                    let (ls, le) =
                        resolve_loop_bounds_u64(total, voice.loop_start_opt, voice.loop_len_opt);
                    voice.loop_start = ls;
                    voice.loop_end = Some(le);
                    if voice.looping {
                        stream.set_watched_loop_start(Some(ls));
                        target = normalize_cursor_u64(target, true, ls, le, total);
                        stream.seek_to_frame(target.floor() as u64)?;
                        voice.finished = false;
                    } else {
                        target = target.min(total as f64);
                        voice.finished = target >= total as f64;
                    }
                } else {
                    voice.finished = false;
                }
                voice.cursor = target;
            }
        }
        Ok(())
    }

    /// Start a smooth linear gain fade on a single voice over `duration_seconds`.
    ///
    /// When `stop_on_complete` is `true`, the voice is automatically removed when the fade ends.
    pub fn fade_voice(
        &mut self,
        id: VoiceId,
        target_gain: f32,
        duration_seconds: f32,
        stop_on_complete: bool,
    ) -> Result<(), MediaError> {
        validate_gain(target_gain)?;
        if !duration_seconds.is_finite() || duration_seconds < 0.0 {
            return Err(MediaError::InvalidAudioParameter(
                "fade duration must be finite and >= 0".into(),
            ));
        }
        let duration_frames =
            (f64::from(duration_seconds) * f64::from(self.sample_rate)).round() as u64;
        if duration_frames == 0 {
            if stop_on_complete {
                self.voices
                    .remove(&id)
                    .ok_or(MediaError::VoiceNotFound(id.0))?;
            } else {
                let voice = self
                    .voices
                    .get_mut(&id)
                    .ok_or(MediaError::VoiceNotFound(id.0))?;
                voice.gain = target_gain;
                voice.fade = None;
            }
            return Ok(());
        }
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.fade = Some(FadeEnvelope {
            start_gain: voice.gain,
            target_gain,
            elapsed_frames: 0,
            duration_frames,
            stop_on_complete,
        });
        Ok(())
    }

    /// Convenience helper: fade a voice to silence (`0.0`) and stop it upon completion.
    pub fn fade_out_voice(&mut self, id: VoiceId, duration_seconds: f32) -> Result<(), MediaError> {
        self.fade_voice(id, 0.0, duration_seconds, true)
    }

    /// Apply a linear fade envelope to every active voice in `group`.
    pub fn fade_group(
        &mut self,
        group: AudioGroup,
        target_gain: f32,
        duration_seconds: f32,
        stop_on_complete: bool,
    ) -> Result<(), MediaError> {
        validate_gain(target_gain)?;
        if !duration_seconds.is_finite() || duration_seconds < 0.0 {
            return Err(MediaError::InvalidAudioParameter(
                "fade duration must be finite and >= 0".into(),
            ));
        }
        let duration_frames =
            (f64::from(duration_seconds) * f64::from(self.sample_rate)).round() as u64;
        if duration_frames == 0 {
            if stop_on_complete {
                self.stop_group(group);
            } else {
                for voice in self.voices.values_mut() {
                    if voice.group == group {
                        voice.gain = target_gain;
                        voice.fade = None;
                    }
                }
            }
            return Ok(());
        }
        for voice in self.voices.values_mut() {
            if voice.group == group {
                voice.fade = Some(FadeEnvelope {
                    start_gain: voice.gain,
                    target_gain,
                    elapsed_frames: 0,
                    duration_frames,
                    stop_on_complete,
                });
            }
        }
        Ok(())
    }

    /// Render interleaved stereo `f32` samples (`[L0, R0, L1, R1, ...]`) into `output`.
    ///
    /// Designed for Web `AudioWorklet` and native audio callbacks: avoids per-frame heap
    /// allocation, mixes all active voices + optional [`MidiSynth`], clamps output to
    /// `[-1.0, 1.0]`, and reaps completed voices. Returns the number of stereo frames rendered.
    pub fn render_interleaved_f32(&mut self, output: &mut [f32]) -> usize {
        output.fill(0.0);
        let frame_count = output.len() / 2;
        if frame_count == 0 {
            return 0;
        }
        let sample_count = frame_count * 2;
        let out_rate = f64::from(self.sample_rate);
        let master = self.master_gain;
        let group_gains = self.group_gains;

        for voice in self.voices.values_mut() {
            if voice.paused || voice.finished {
                continue;
            }
            let step = (f64::from(voice.sample_rate) / out_rate) * f64::from(voice.pitch);
            let group_scale = master * group_gains[voice.group.index()];
            let (pan_l, pan_r) = pan_gains(voice.pan);

            match &mut voice.source {
                VoiceSource::Clip(clip) => {
                    let total_frames = clip.frame_count();
                    if total_frames == 0 {
                        voice.finished = true;
                        continue;
                    }
                    let pcm = &clip.samples;
                    let loop_start = voice.loop_start as usize;
                    let loop_end = voice.loop_end.unwrap_or(total_frames as u64) as usize;
                    let loop_len = (loop_end - loop_start) as f64;

                    for frame_idx in 0..frame_count {
                        let (frame_gain, stop_after_frame) =
                            advance_voice_fade(&mut voice.gain, &mut voice.fade);

                        if !voice.looping && voice.cursor >= total_frames as f64 {
                            voice.finished = true;
                            break;
                        }

                        let pos = voice.cursor;
                        let i0 = (pos.floor() as usize).min(total_frames - 1);
                        let frac = (pos - i0 as f64).clamp(0.0, 1.0) as f32;
                        let i1 = if voice.looping {
                            if i0 + 1 < loop_end {
                                i0 + 1
                            } else {
                                loop_start
                            }
                        } else {
                            (i0 + 1).min(total_frames - 1)
                        };

                        let base0 = i0 * 2;
                        let base1 = i1 * 2;
                        let s0_l = pcm[base0];
                        let s0_r = pcm[base0 + 1];
                        let s1_l = pcm[base1];
                        let s1_r = pcm[base1 + 1];

                        let sample_l = s0_l + (s1_l - s0_l) * frac;
                        let sample_r = s0_r + (s1_r - s0_r) * frac;

                        let gain = frame_gain * group_scale;
                        let out_base = frame_idx * 2;
                        output[out_base] += sample_l * gain * pan_l;
                        output[out_base + 1] += sample_r * gain * pan_r;

                        let mut next_pos = pos + step;
                        if voice.looping {
                            if next_pos >= loop_end as f64 {
                                next_pos = loop_start as f64
                                    + (next_pos - loop_start as f64).rem_euclid(loop_len);
                            }
                        } else if next_pos >= total_frames as f64 {
                            voice.cursor = total_frames as f64;
                            voice.finished = true;
                            break;
                        }
                        voice.cursor = next_pos;

                        if stop_after_frame {
                            voice.finished = true;
                            break;
                        }
                    }
                }
                VoiceSource::Stream(stream) => {
                    for frame_idx in 0..frame_count {
                        let (frame_gain, stop_after_frame) =
                            advance_voice_fade(&mut voice.gain, &mut voice.fade);

                        if !voice.looping
                            && let Some(total) = stream.known_total_frames()
                            && voice.cursor >= total as f64
                        {
                            voice.finished = true;
                            break;
                        }

                        let mut pos = voice.cursor;
                        let mut i0 = pos.floor() as u64;
                        let s0 = match stream.ensure_frame(i0) {
                            Ok(Some(frame0)) => frame0,
                            Ok(None) => {
                                let total = stream.known_total_frames().unwrap_or(0);
                                if !voice.looping || total == 0 {
                                    voice.cursor = total as f64;
                                    voice.finished = true;
                                    break;
                                }
                                let (ls, le) = resolve_loop_bounds_u64(
                                    total,
                                    voice.loop_start_opt,
                                    voice.loop_len_opt,
                                );
                                voice.loop_start = ls;
                                voice.loop_end = Some(le);
                                stream.set_watched_loop_start(Some(ls));
                                pos = normalize_cursor_u64(pos, true, ls, le, total);
                                voice.cursor = pos;
                                i0 = pos.floor() as u64;
                                if stream.seek_to_frame(i0).is_err() {
                                    voice.finished = true;
                                    break;
                                }
                                match stream.ensure_frame(i0) {
                                    Ok(Some(f0)) => f0,
                                    _ => {
                                        voice.finished = true;
                                        break;
                                    }
                                }
                            }
                            Err(_) => {
                                voice.finished = true;
                                break;
                            }
                        };

                        let frac = (pos - i0 as f64).clamp(0.0, 1.0) as f32;
                        let s1 = if voice.looping && voice.loop_end.is_some_and(|le| i0 + 1 >= le) {
                            stream
                                .cached_loop_start_sample(voice.loop_start)
                                .unwrap_or(s0)
                        } else {
                            match stream.ensure_frame(i0 + 1) {
                                Ok(Some(f1)) => f1,
                                Ok(None) => {
                                    let total = stream.known_total_frames().unwrap_or(i0 + 1);
                                    if voice.looping {
                                        let (ls, le) = resolve_loop_bounds_u64(
                                            total,
                                            voice.loop_start_opt,
                                            voice.loop_len_opt,
                                        );
                                        voice.loop_start = ls;
                                        voice.loop_end = Some(le);
                                        stream.set_watched_loop_start(Some(ls));
                                        stream.cached_loop_start_sample(ls).unwrap_or(s0)
                                    } else {
                                        s0
                                    }
                                }
                                Err(_) => s0,
                            }
                        };

                        let sample_l = s0[0] + (s1[0] - s0[0]) * frac;
                        let sample_r = s0[1] + (s1[1] - s0[1]) * frac;

                        let gain = frame_gain * group_scale;
                        let out_base = frame_idx * 2;
                        output[out_base] += sample_l * gain * pan_l;
                        output[out_base + 1] += sample_r * gain * pan_r;

                        let mut next_pos = pos + step;
                        if voice.looping {
                            if let Some(le) = voice.loop_end
                                && next_pos >= le as f64
                            {
                                let ls = voice.loop_start;
                                let loop_len = (le - ls).max(1) as f64;
                                next_pos = ls as f64 + (next_pos - ls as f64).rem_euclid(loop_len);
                                if stream.seek_to_frame(next_pos.floor() as u64).is_err() {
                                    voice.finished = true;
                                    break;
                                }
                            }
                        } else if let Some(total) = stream.known_total_frames()
                            && next_pos >= total as f64
                        {
                            voice.cursor = total as f64;
                            voice.finished = true;
                            break;
                        }
                        voice.cursor = next_pos;

                        if stop_after_frame {
                            voice.finished = true;
                            break;
                        }
                    }
                    if !voice.finished {
                        stream.discard_before(voice.cursor.floor() as u64);
                    }
                }
            }
        }

        if let Some(midi) = &mut self.midi_synth
            && midi.is_playing()
        {
            if self.midi_scratch.len() < sample_count {
                self.midi_scratch.resize(sample_count, 0.0);
            }
            let scratch = &mut self.midi_scratch[..sample_count];
            midi.render_interleaved_f32(self.sample_rate, scratch);
            for (dst, &src) in output[..sample_count].iter_mut().zip(scratch.iter()) {
                *dst += src * master;
            }
        }

        for sample in &mut output[..sample_count] {
            *sample = sample.clamp(-1.0, 1.0);
        }

        self.voices.retain(|_, v| !v.finished);
        frame_count
    }
}

fn validate_gain(gain: f32) -> Result<(), MediaError> {
    if !gain.is_finite() || !(0.0..=MAX_LINEAR_GAIN).contains(&gain) {
        return Err(MediaError::InvalidAudioParameter(format!(
            "gain {gain} must be finite and in 0.0..={MAX_LINEAR_GAIN}"
        )));
    }
    Ok(())
}

fn validate_pitch(pitch: f32) -> Result<(), MediaError> {
    if !pitch.is_finite() || !(MIN_PITCH_RATIO..=MAX_PITCH_RATIO).contains(&pitch) {
        return Err(MediaError::InvalidAudioParameter(format!(
            "pitch {pitch} must be finite and in {MIN_PITCH_RATIO}..={MAX_PITCH_RATIO}"
        )));
    }
    Ok(())
}

fn advance_voice_fade(gain: &mut f32, fade_slot: &mut Option<FadeEnvelope>) -> (f32, bool) {
    let mut frame_gain = *gain;
    let mut stop_after_frame = false;
    if let Some(fade) = fade_slot {
        let t = (fade.elapsed_frames as f64 / fade.duration_frames as f64).clamp(0.0, 1.0) as f32;
        frame_gain = fade.start_gain + (fade.target_gain - fade.start_gain) * t;
        fade.elapsed_frames = fade.elapsed_frames.saturating_add(1);
        if fade.elapsed_frames >= fade.duration_frames {
            *gain = fade.target_gain;
            stop_after_frame = fade.stop_on_complete;
            *fade_slot = None;
        } else {
            *gain = frame_gain;
        }
    }
    (frame_gain, stop_after_frame)
}

fn normalize_cursor(
    frame: f64,
    looping: bool,
    loop_start: usize,
    loop_end: usize,
    total_frames: usize,
) -> f64 {
    normalize_cursor_u64(
        frame,
        looping,
        loop_start as u64,
        loop_end as u64,
        total_frames as u64,
    )
}

fn normalize_cursor_u64(
    frame: f64,
    looping: bool,
    loop_start: u64,
    loop_end: u64,
    total_frames: u64,
) -> f64 {
    if looping {
        if frame >= loop_end as f64 {
            let loop_len = (loop_end - loop_start).max(1) as f64;
            loop_start as f64 + (frame - loop_start as f64).rem_euclid(loop_len)
        } else {
            frame
        }
    } else {
        frame.min(total_frames as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_clip(rate: u32, frames: &[[f32; 2]]) -> Arc<AudioClip> {
        Arc::new(AudioClip::from_stereo_frames(rate, frames).unwrap())
    }

    #[test]
    fn gain_pan_and_group_scaling_match_wolf_balance() {
        let mut mixer = SoftwareMixer::new(8000).unwrap();
        let clip = make_clip(8000, &[[0.5, 1.0]; 8]);
        let voice = mixer
            .play(clip, PlayParams::bgm().with_gain(1.0).with_pan(89))
            .unwrap();

        let mut out = [0.0f32; 2];
        mixer.render_interleaved_f32(&mut out);
        let expected_left = 0.5 * (255.0 - 89.0) / 255.0;
        assert!((out[0] - expected_left).abs() < 1e-5);
        assert!((out[1] - 1.0).abs() < 1e-5);

        // Extreme left pan silences right channel without restarting voice.
        mixer.set_pan(voice, -999).unwrap();
        mixer.render_interleaved_f32(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!(out[1].abs() < 1e-6);

        // Extreme right pan silences left channel; group gain scales output.
        mixer.set_pan(voice, 999).unwrap();
        mixer.set_group_gain(AudioGroup::Bgm, 0.5).unwrap();
        mixer.render_interleaved_f32(&mut out);
        assert!(out[0].abs() < 1e-6);
        assert!((out[1] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn pitch_and_sample_rate_linear_interpolation() {
        let mut mixer = SoftwareMixer::new(16000).unwrap();
        // Source at 8000 Hz -> 0.5 source frames per output frame at pitch 1.0.
        let clip = make_clip(8000, &[[0.0, 0.0], [0.4, 0.8], [0.8, 0.4], [0.8, 0.4]]);
        mixer.play(clip, PlayParams::se()).unwrap();

        let mut out = [0.0f32; 8];
        mixer.render_interleaved_f32(&mut out);
        // Frame 0: pos 0.0 -> (0.0, 0.0)
        // Frame 1: pos 0.5 -> lerp(0, 1, 0.5) = (0.2, 0.4)
        // Frame 2: pos 1.0 -> (0.4, 0.8)
        // Frame 3: pos 1.5 -> lerp(1, 2, 0.5) = (0.6, 0.6)
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 0.0).abs() < 1e-6);
        assert!((out[2] - 0.2).abs() < 1e-6);
        assert!((out[3] - 0.4).abs() < 1e-6);
        assert!((out[4] - 0.4).abs() < 1e-6);
        assert!((out[5] - 0.8).abs() < 1e-6);
        assert!((out[6] - 0.6).abs() < 1e-6);
        assert!((out[7] - 0.6).abs() < 1e-6);

        // Pitch 2.0 at matching rate skips every other frame.
        let mut fast_mixer = SoftwareMixer::new(8000).unwrap();
        let clip2 = make_clip(8000, &[[0.1, 0.1], [0.2, 0.2], [0.3, 0.3], [0.4, 0.4]]);
        fast_mixer
            .play(clip2, PlayParams::se().with_pitch(2.0))
            .unwrap();
        let mut fast_out = [0.0f32; 6];
        fast_mixer.render_interleaved_f32(&mut fast_out);
        assert!((fast_out[0] - 0.1).abs() < 1e-6);
        assert!((fast_out[2] - 0.3).abs() < 1e-6);
        assert_eq!(fast_out[4], 0.0); // voice ended after frame 2
        assert_eq!(fast_mixer.active_voice_count(), 0);
    }

    #[test]
    fn loop_start_and_loop_length_preserve_intro_and_wrap_loop_region() {
        let mut mixer = SoftwareMixer::new(8000).unwrap();
        let clip = Arc::new(
            AudioClip::new(
                8000,
                vec![
                    0.1, 0.1, // frame 0 (intro)
                    0.2, 0.2, // frame 1 (loop start)
                    0.3, 0.3, // frame 2
                    0.4, 0.4, // frame 3 (loop end = 1 + 3 = 4)
                    0.9,
                    0.9, // frame 4 (tail beyond loop_length, never reached while looping)
                ],
                Some(1),
                Some(3),
            )
            .unwrap(),
        );
        let id = mixer.play(clip, PlayParams::bgm()).unwrap();
        let mut out = [0.0f32; 16]; // 8 stereo frames
        mixer.render_interleaved_f32(&mut out);
        let left: Vec<f32> = out.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
        let expected = [0.1, 0.2, 0.3, 0.4, 0.2, 0.3, 0.4, 0.2];
        for (a, b) in left.iter().zip(expected.iter()) {
            assert!((a - b).abs() < 1e-6, "got {left:?}, expected {expected:?}");
        }
        assert!(mixer.is_voice_active(id));
    }

    #[test]
    fn fade_in_and_fade_out_envelopes_work_smoothly() {
        let mut mixer = SoftwareMixer::new(8000).unwrap();
        let clip = make_clip(8000, &[[1.0, 1.0]; 32]);
        // 4-frame fade-in: 4 / 8000 = 0.0005 s
        let id = mixer
            .play(
                clip,
                PlayParams::bgm().with_gain(0.8).with_fade_in(4.0 / 8000.0),
            )
            .unwrap();
        let mut out = [0.0f32; 12]; // 6 frames
        mixer.render_interleaved_f32(&mut out);
        let left: Vec<f32> = out.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
        assert!((left[0] - 0.0).abs() < 1e-5);
        assert!((left[1] - 0.2).abs() < 1e-5);
        assert!((left[2] - 0.4).abs() < 1e-5);
        assert!((left[3] - 0.6).abs() < 1e-5);
        assert!((left[4] - 0.8).abs() < 1e-5);
        assert!((left[5] - 0.8).abs() < 1e-5);

        // 4-frame fade-out with automatic stop
        mixer.fade_out_voice(id, 4.0 / 8000.0).unwrap();
        let mut out2 = [0.0f32; 12];
        mixer.render_interleaved_f32(&mut out2);
        let left2: Vec<f32> = out2.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
        assert!((left2[0] - 0.8).abs() < 1e-5);
        assert!((left2[1] - 0.6).abs() < 1e-5);
        assert!((left2[2] - 0.4).abs() < 1e-5);
        assert!((left2[3] - 0.2).abs() < 1e-5);
        assert!((left2[4] - 0.0).abs() < 1e-5);
        assert!(!mixer.is_voice_active(id));
    }

    #[test]
    fn voice_limit_and_group_stop_are_enforced() {
        let mut mixer = SoftwareMixer::with_max_voices(8000, 2).unwrap();
        let clip = make_clip(8000, &[[0.25, 0.25]; 8]);
        let _v1 = mixer.play(clip.clone(), PlayParams::bgm()).unwrap();
        let _v2 = mixer.play(clip.clone(), PlayParams::se()).unwrap();
        assert!(matches!(
            mixer.play(clip.clone(), PlayParams::bgs()),
            Err(MediaError::VoiceLimitExceeded(2))
        ));
        mixer.stop_group(AudioGroup::Se);
        assert_eq!(mixer.active_voice_count(), 1);
        let _v3 = mixer.play(clip, PlayParams::bgs()).unwrap();
        assert_eq!(mixer.active_voice_count(), 2);
    }

    #[test]
    fn attached_midi_synth_mixes_into_output() {
        struct ConstMidi(f32);
        impl MidiSynth for ConstMidi {
            fn load_smf(&mut self, _: &[u8], _: bool) -> Result<(), MediaError> {
                Ok(())
            }
            fn stop(&mut self) {}
            fn set_paused(&mut self, _: bool) {}
            fn set_gain(&mut self, _: f32) {}
            fn set_pan(&mut self, _: i16) {}
            fn set_tempo_scale(&mut self, _: f32) {}
            fn is_playing(&self) -> bool {
                true
            }
            fn render_interleaved_f32(&mut self, _: u32, output: &mut [f32]) {
                output.fill(self.0);
            }
        }

        let mut mixer = SoftwareMixer::new(44100).unwrap();
        let clip = make_clip(44100, &[[0.25, -0.25]; 4]);
        mixer.play(clip, PlayParams::se()).unwrap();
        mixer.set_midi_synth(Some(Box::new(ConstMidi(0.5))));
        let mut out = [0.0f32; 4];
        mixer.render_interleaved_f32(&mut out);
        assert!((out[0] - 0.75).abs() < 1e-6);
        assert!((out[1] - 0.25).abs() < 1e-6);
    }
}
