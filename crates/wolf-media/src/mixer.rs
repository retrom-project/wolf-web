//! Deterministic, WASM-friendly software stereo `f32` audio mixer.
//!
//! Supports BGM/BGS/SE voice groups, bounded voice counts, per-voice gain,
//! WOLF native stereo pan (`-255..=255`), fractional linear-interpolation pitch
//! & sample-rate resampling, sample-accurate loop-point wrapping, smooth fade
//! envelopes, and an optional [`MidiSynth`] mix hook.

mod params;
mod render;

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::MediaError;
use crate::audio::{
    AudioClip, AudioStream, AudioStreamStats, MidiSynth, resolve_loop_bounds,
    resolve_loop_bounds_u64, validate_sample_rate,
};

pub use params::{
    AudioGroup, DEFAULT_MAX_VOICES, MAX_LINEAR_GAIN, MAX_PITCH_RATIO, MAX_VOICES_CAP,
    MIN_PITCH_RATIO, PlayParams, VoiceId, pan_gains, wolf_gain_to_linear,
    wolf_pitch_percent_to_ratio,
};
use params::{validate_gain, validate_pitch, validate_play_params};
use render::{
    FadeEnvelope, RenderVoiceCtx, Voice, VoiceSource, VoiceState, normalize_cursor,
    normalize_cursor_u64, render_voice,
};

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

    /// Query cumulative decode/cache/seek statistics of an active streaming voice, or `None`
    /// if the voice is inactive or backed by a pre-decoded [`AudioClip`].
    #[inline]
    pub fn voice_stream_stats(&self, id: VoiceId) -> Option<AudioStreamStats> {
        self.voices.get(&id).and_then(|v| match &v.source {
            VoiceSource::Stream(stream) => Some(stream.stats()),
            VoiceSource::Clip(_) => None,
        })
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
        self.voices.get(&id).map(|v| v.state.cursor)
    }

    /// Query the current effective linear gain of an active voice.
    #[inline]
    pub fn voice_gain(&self, id: VoiceId) -> Option<f32> {
        self.voices.get(&id).map(|v| v.state.gain)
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
        validate_play_params(&params)?;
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
                state: VoiceState {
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
        validate_play_params(&params)?;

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
            stream.set_loop_region(loop_start, loop_end);
            // If starting past `loop_start`, capture its boundary sample once up front
            // so linear interpolation across `loop_end - 1 -> loop_start` is bit-exact.
            if cursor > loop_start as f64 && stream.cached_loop_start_sample(loop_start).is_none() {
                let _ = stream.ensure_frame(loop_start)?;
            }
        } else {
            stream.clear_loop_region();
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
                stream.set_loop_region(ls, Some(le));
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
                state: VoiceState {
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
        self.voices.retain(|_, v| v.state.group != group);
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
        voice.state.paused = paused;
        Ok(())
    }

    /// Pause or resume all voices belonging to `group`.
    pub fn set_group_paused(&mut self, group: AudioGroup, paused: bool) {
        for voice in self.voices.values_mut() {
            if voice.state.group == group {
                voice.state.paused = paused;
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
        voice.state.gain = gain;
        voice.state.fade = None;
        Ok(())
    }

    /// Update stereo pan (`-255..=255`) on an active voice without restarting it.
    pub fn set_pan(&mut self, id: VoiceId, pan: i16) -> Result<(), MediaError> {
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.state.pan = pan.clamp(-255, 255);
        Ok(())
    }

    /// Update playback pitch ratio (`MIN_PITCH_RATIO..=MAX_PITCH_RATIO`) on an active voice.
    pub fn set_pitch(&mut self, id: VoiceId, pitch: f32) -> Result<(), MediaError> {
        validate_pitch(pitch)?;
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.state.pitch = pitch;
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
        let state = &mut voice.state;
        match &mut voice.source {
            VoiceSource::Clip(clip) => {
                let total = clip.frame_count();
                let loop_end = state.loop_end.unwrap_or(total as u64) as usize;
                state.cursor = normalize_cursor(
                    frame,
                    state.looping,
                    state.loop_start as usize,
                    loop_end,
                    total,
                );
                state.finished = !state.looping && state.cursor >= total as f64;
            }
            VoiceSource::Stream(stream) => {
                let mut target = frame;
                if state.looping
                    && let Some(end) = state.loop_end
                    && target >= end as f64
                {
                    let loop_len = (end - state.loop_start).max(1) as f64;
                    target = state.loop_start as f64
                        + (target - state.loop_start as f64).rem_euclid(loop_len);
                }
                if state.looping
                    && target > state.loop_start as f64
                    && stream.cached_loop_start_sample(state.loop_start).is_none()
                {
                    let _ = stream.ensure_frame(state.loop_start)?;
                }
                stream.seek_to_frame(target.floor() as u64)?;
                if let Some(total) = stream.known_total_frames() {
                    let (ls, le) =
                        resolve_loop_bounds_u64(total, state.loop_start_opt, state.loop_len_opt);
                    state.loop_start = ls;
                    state.loop_end = Some(le);
                    if state.looping {
                        stream.set_loop_region(ls, Some(le));
                        target = normalize_cursor_u64(target, true, ls, le, total);
                        stream.seek_to_frame(target.floor() as u64)?;
                        state.finished = false;
                    } else {
                        target = target.min(total as f64);
                        state.finished = target >= total as f64;
                    }
                } else {
                    state.finished = false;
                }
                state.cursor = target;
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
                voice.state.gain = target_gain;
                voice.state.fade = None;
            }
            return Ok(());
        }
        let voice = self
            .voices
            .get_mut(&id)
            .ok_or(MediaError::VoiceNotFound(id.0))?;
        voice.state.fade = Some(FadeEnvelope {
            start_gain: voice.state.gain,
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
                    if voice.state.group == group {
                        voice.state.gain = target_gain;
                        voice.state.fade = None;
                    }
                }
            }
            return Ok(());
        }
        for voice in self.voices.values_mut() {
            if voice.state.group == group {
                voice.state.fade = Some(FadeEnvelope {
                    start_gain: voice.state.gain,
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
            if voice.state.paused || voice.state.finished {
                continue;
            }
            let (pan_l, pan_r) = pan_gains(voice.state.pan);
            let ctx = RenderVoiceCtx {
                frame_count,
                step: (f64::from(voice.state.sample_rate) / out_rate)
                    * f64::from(voice.state.pitch),
                group_scale: master * group_gains[voice.state.group.index()],
                pan_l,
                pan_r,
            };
            render_voice(voice, output, &ctx);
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

        self.voices.retain(|_, v| !v.state.finished);
        frame_count
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod stream_loop_tests;
