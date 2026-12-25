//! Audio command dispatch, bounded SE/encoded audio LRU caches, and MIDI SoundFont2 support.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use wolf_core::host::{AudioBus, AudioCommand};
use wolf_media::{
    AudioByteSource, AudioClip, AudioDecodeLimits, AudioGroup, AudioStream, MAX_AUDIO_INPUT_BYTES,
    MediaError, PlayParams, RustySynthMidi, decode_audio_with_limits, is_midi, parse_midi_header,
    wolf_gain_to_linear, wolf_pitch_percent_to_ratio,
};

use super::assets::VfsAudioByteSource;
use super::{MAX_CACHED_SE_PCM_BYTES, WebHostBridge};
use crate::error::WebHostError;

/// Frame ceiling corresponding to [`MAX_CACHED_SE_PCM_BYTES`] (2 channels * 4 bytes/sample).
const MAX_CACHED_SE_PCM_FRAMES: usize = MAX_CACHED_SE_PCM_BYTES / (2 * size_of::<f32>());
/// Default WOLF logical frame rate used to convert fade frame counts into seconds.
const WOLF_FPS: f32 = 60.0;

#[derive(Debug, Clone)]
pub(super) struct PendingMidiPlayback {
    pub voice_id: Option<u64>,
    pub smf_bytes: Vec<u8>,
    pub looping: bool,
    pub gain: f32,
    pub pan: i16,
    pub tempo_scale: f32,
}

pub(super) struct CacheEntry<V> {
    value: V,
    size_bytes: usize,
}

/// Strictly byte-bounded LRU cache keyed by lowercase virtual asset path.
pub(super) struct BoundedByteLru<V> {
    pub(super) entries: HashMap<String, CacheEntry<V>>,
    order: VecDeque<String>,
    total_bytes: usize,
    max_bytes: usize,
}

impl<V> BoundedByteLru<V> {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
        }
    }

    pub(super) fn get(&mut self, key: &str) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        if self.order.back().is_none_or(|back| back != key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_owned());
        }
        self.entries.get(key).map(|e| &e.value)
    }

    pub(super) fn insert(&mut self, key: String, value: V, size_bytes: usize) -> bool {
        self.remove(&key);
        if size_bytes > self.max_bytes {
            return false;
        }
        while self.total_bytes.saturating_add(size_bytes) > self.max_bytes {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.size_bytes);
            }
        }
        self.entries
            .insert(key.clone(), CacheEntry { value, size_bytes });
        self.order.push_back(key);
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);
        true
    }

    pub(super) fn remove(&mut self, key: &str) -> bool {
        let Some(removed) = self.entries.remove(key) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
        self.order.retain(|k| k != key);
        true
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[inline]
    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        while self.total_bytes > self.max_bytes {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.size_bytes);
            }
        }
    }
}

enum LoadedSeAudio {
    Clip(Arc<AudioClip>),
    Stream(Box<AudioStream>),
}

struct StartVoiceParams<'a> {
    voice_id: u64,
    bus: AudioBus,
    path: &'a str,
    gain: u16,
    pan: i16,
    pitch: u32,
    seek_ms: u32,
    loop_start_ms: u32,
    looping: bool,
}

struct MidiStartParams<'a> {
    voice_id: Option<u64>,
    raw: &'a [u8],
    looping: bool,
    gain: f32,
    pan: i16,
    tempo_scale: f32,
}

impl WebHostBridge {
    /// Set master software mixer gain (`0.0..=2.0`, typically clamped `0.0..=1.0` from UI).
    pub fn set_master_volume(&mut self, volume: f32) -> Result<(), WebHostError> {
        self.mixer.set_master_gain(volume.clamp(0.0, 2.0))?;
        Ok(())
    }

    /// Return `true` when the game has requested MIDI playback and no SoundFont2 bank is loaded yet.
    #[inline]
    pub fn needs_soundfont(&self) -> bool {
        !self.soundfont_loaded && self.pending_midi.is_some()
    }

    /// Return `true` once a SoundFont2 bank has been attached to the MIDI synthesizer.
    #[inline]
    pub fn is_soundfont_loaded(&self) -> bool {
        self.soundfont_loaded
    }

    /// Attach a `RustySynthMidi` SoundFont2 backend (or fallback `NullMidiSynth` when `None`).
    ///
    /// When a MIDI track was queued before the SoundFont arrived (lazy load), immediately starts
    /// playback on the newly attached synthesizer with the latest tracked gain, pan, and tempo.
    pub fn configure_soundfont(&mut self, sf2_bytes: Option<&[u8]>) -> Result<(), WebHostError> {
        let synth = RustySynthMidi::from_optional_sf2(sf2_bytes, self.mixer.sample_rate())?;
        self.mixer.set_midi_synth(Some(synth));
        self.soundfont_loaded = sf2_bytes.is_some();
        if self.soundfont_loaded {
            if let Some(pending) = self.pending_midi.take() {
                if let Some(midi) = self.mixer.midi_synth_mut() {
                    midi.load_smf(&pending.smf_bytes, pending.looping)?;
                    midi.set_gain(pending.gain);
                    midi.set_pan(pending.pan);
                    midi.set_tempo_scale(pending.tempo_scale);
                }
                self.active_midi_voice_id = pending.voice_id;
            }
        } else {
            self.active_midi_voice_id = None;
            self.pending_midi = None;
        }
        Ok(())
    }

    /// Execute a single [`AudioCommand`] emitted by `wolf-core` against [`SoftwareMixer`].
    pub fn apply_audio_command(&mut self, cmd: &AudioCommand) -> Result<(), WebHostError> {
        match cmd {
            AudioCommand::StartVoice {
                voice_id,
                bus,
                path,
                gain,
                pan,
                pitch,
                seek_ms,
                loop_start_ms,
                looping,
            } => self.handle_start_voice(&StartVoiceParams {
                voice_id: *voice_id,
                bus: *bus,
                path,
                gain: *gain,
                pan: *pan,
                pitch: *pitch,
                seek_ms: *seek_ms,
                loop_start_ms: *loop_start_ms,
                looping: *looping,
            }),
            AudioCommand::UpdateVoice {
                voice_id,
                gain,
                pan,
                pitch,
            } => self.handle_update_voice(*voice_id, *gain, *pan, *pitch),
            AudioCommand::StopVoice { voice_id } => {
                self.handle_stop_voice(*voice_id);
                Ok(())
            }
            AudioCommand::PlayBgm {
                path,
                volume,
                pitch,
                fade_frames,
                loop_start_ms,
            } => self.handle_play_bgm(path, *volume, *pitch, *fade_frames, *loop_start_ms),
            AudioCommand::StopBgm { fade_frames } => self.handle_stop_bgm(*fade_frames),
            AudioCommand::PlayBgs {
                path,
                volume,
                pitch,
                fade_frames,
            } => self.handle_play_bgs(path, *volume, *pitch, *fade_frames),
            AudioCommand::StopBgs { fade_frames } => {
                self.mixer.fade_group(
                    AudioGroup::Bgs,
                    0.0,
                    *fade_frames as f32 / WOLF_FPS,
                    true,
                )?;
                Ok(())
            }
            AudioCommand::PlaySe {
                path,
                volume,
                pitch,
                channel: _,
            } => self.handle_play_se(path, *volume, *pitch),
            AudioCommand::StopAllSe => {
                self.mixer.stop_group(AudioGroup::Se);
                Ok(())
            }
            AudioCommand::Preload { path } => self.handle_preload(path),
            AudioCommand::Release { path } => {
                let key = path.to_ascii_lowercase();
                self.se_pcm_cache.remove(&key);
                self.encoded_audio_cache.remove(&key);
                Ok(())
            }
            AudioCommand::SetMasterVolume { bgm, bgs, se } => {
                // Store master volumes for legacy `PlayBgm`/`PlayBgs`/`PlaySe` commands only;
                // `StartVoice`/`UpdateVoice` already carry premultiplied `output_gain` from `wolf-core`.
                self.legacy_group_volumes = [
                    (f32::from(*bgm) / 100.0).clamp(0.0, 2.0),
                    (f32::from(*bgs) / 100.0).clamp(0.0, 2.0),
                    (f32::from(*se) / 100.0).clamp(0.0, 2.0),
                ];
                Ok(())
            }
        }
    }

    fn stop_midi_for_voice(&mut self, voice_id: u64) {
        if self.active_midi_voice_id != Some(voice_id) {
            return;
        }
        if let Some(midi) = self.mixer.midi_synth_mut() {
            midi.stop();
        }
        self.active_midi_voice_id = None;
        if self
            .pending_midi
            .as_ref()
            .is_some_and(|p| p.voice_id == Some(voice_id))
        {
            self.pending_midi = None;
        }
    }

    fn stop_all_midi(&mut self) {
        if let Some(midi) = self.mixer.midi_synth_mut() {
            midi.stop();
        }
        self.active_midi_voice_id = None;
        self.pending_midi = None;
    }

    fn start_midi_playback(&mut self, params: &MidiStartParams<'_>) -> Result<(), WebHostError> {
        let _ = parse_midi_header(params.raw)?;
        if let Some(midi) = self.mixer.midi_synth_mut() {
            midi.load_smf(params.raw, params.looping)?;
            midi.set_gain(params.gain);
            midi.set_pan(params.pan);
            midi.set_tempo_scale(params.tempo_scale);
            if params.voice_id.is_some() {
                self.active_midi_voice_id = params.voice_id;
            }
        }
        self.pending_midi = if self.soundfont_loaded {
            None
        } else {
            Some(PendingMidiPlayback {
                voice_id: params.voice_id,
                smf_bytes: params.raw.to_vec(),
                looping: params.looping,
                gain: params.gain,
                pan: params.pan,
                tempo_scale: params.tempo_scale,
            })
        };
        Ok(())
    }

    fn handle_start_voice(&mut self, req: &StartVoiceParams<'_>) -> Result<(), WebHostError> {
        if let Some(prev) = self.tracked_voices.remove(&req.voice_id) {
            self.mixer.stop(prev);
        }
        self.stop_midi_for_voice(req.voice_id);

        let group = bus_to_group(req.bus);
        let mut params = PlayParams {
            group,
            gain: wolf_gain_to_linear(req.gain),
            pan: req.pan,
            pitch: wolf_pitch_percent_to_ratio(req.pitch),
            looping: req.looping,
            ..PlayParams::default()
        };

        if group == AudioGroup::Se {
            let key = req.path.to_ascii_lowercase();
            if let Some(cached) = self.se_pcm_cache.get(&key) {
                let clip = Arc::clone(cached);
                apply_voice_timing(
                    &mut params,
                    clip.sample_rate,
                    req.seek_ms,
                    req.loop_start_ms,
                );
                let mixer_id = self.mixer.play(clip, params)?;
                self.tracked_voices.insert(req.voice_id, mixer_id);
                return Ok(());
            }
        }

        let source = self.open_audio_byte_source(req.path)?;
        if source_is_midi(source.as_ref())? {
            let raw = read_audio_source_bytes(source.as_ref(), MAX_AUDIO_INPUT_BYTES)?;
            return self.start_midi_playback(&MidiStartParams {
                voice_id: Some(req.voice_id),
                raw: &raw,
                looping: req.looping,
                gain: wolf_gain_to_linear(req.gain),
                pan: req.pan,
                tempo_scale: wolf_pitch_percent_to_ratio(req.pitch),
            });
        }

        let mixer_id = if group == AudioGroup::Se {
            match self.load_se_clip_or_stream_from_source(req.path, source)? {
                LoadedSeAudio::Clip(clip) => {
                    apply_voice_timing(
                        &mut params,
                        clip.sample_rate,
                        req.seek_ms,
                        req.loop_start_ms,
                    );
                    self.mixer.play(clip, params)?
                }
                LoadedSeAudio::Stream(stream) => {
                    apply_voice_timing(
                        &mut params,
                        stream.sample_rate(),
                        req.seek_ms,
                        req.loop_start_ms,
                    );
                    self.mixer.play_stream(*stream, params)?
                }
            }
        } else {
            let stream = AudioStream::open_source(
                source,
                audio_extension_hint(req.path),
                AudioDecodeLimits::default(),
            )?;
            apply_voice_timing(
                &mut params,
                stream.sample_rate(),
                req.seek_ms,
                req.loop_start_ms,
            );
            self.mixer.play_stream(stream, params)?
        };
        self.tracked_voices.insert(req.voice_id, mixer_id);
        Ok(())
    }

    fn handle_update_voice(
        &mut self,
        voice_id: u64,
        gain: u16,
        pan: i16,
        pitch: u32,
    ) -> Result<(), WebHostError> {
        if self.active_midi_voice_id == Some(voice_id) {
            let linear_gain = wolf_gain_to_linear(gain);
            let tempo_scale = wolf_pitch_percent_to_ratio(pitch);
            if let Some(midi) = self.mixer.midi_synth_mut() {
                midi.set_gain(linear_gain);
                midi.set_pan(pan);
                midi.set_tempo_scale(tempo_scale);
            }
            if let Some(pending) = self.pending_midi.as_mut()
                && pending.voice_id == Some(voice_id)
            {
                pending.gain = linear_gain;
                pending.pan = pan;
                pending.tempo_scale = tempo_scale;
            }
        } else if let Some(&mixer_id) = self.tracked_voices.get(&voice_id)
            && self.mixer.is_voice_active(mixer_id)
        {
            self.mixer.set_gain(mixer_id, wolf_gain_to_linear(gain))?;
            self.mixer.set_pan(mixer_id, pan)?;
            self.mixer
                .set_pitch(mixer_id, wolf_pitch_percent_to_ratio(pitch))?;
        }
        Ok(())
    }

    fn handle_stop_voice(&mut self, voice_id: u64) {
        self.stop_midi_for_voice(voice_id);
        if let Some(mixer_id) = self.tracked_voices.remove(&voice_id) {
            self.mixer.stop(mixer_id);
        }
    }

    fn handle_play_bgm(
        &mut self,
        path: &str,
        volume: u8,
        pitch: u16,
        fade_frames: u32,
        loop_start_ms: Option<u32>,
    ) -> Result<(), WebHostError> {
        self.mixer.stop_group(AudioGroup::Bgm);
        self.stop_all_midi();
        let bgm_scale = self.legacy_group_volumes[0];
        let source = self.open_audio_byte_source(path)?;
        if source_is_midi(source.as_ref())? {
            let raw = read_audio_source_bytes(source.as_ref(), MAX_AUDIO_INPUT_BYTES)?;
            return self.start_midi_playback(&MidiStartParams {
                voice_id: None,
                raw: &raw,
                looping: true,
                gain: ((f32::from(volume) / 100.0) * bgm_scale).clamp(0.0, 2.0),
                pan: 0,
                tempo_scale: wolf_pitch_percent_to_ratio(u32::from(pitch)),
            });
        }
        let stream = AudioStream::open_source(
            source,
            audio_extension_hint(path),
            AudioDecodeLimits::default(),
        )?;
        let mut params = PlayParams::bgm()
            .with_gain(((f32::from(volume) / 100.0) * bgm_scale).clamp(0.0, 2.0))
            .with_pitch(wolf_pitch_percent_to_ratio(u32::from(pitch)))
            .with_fade_in(fade_frames as f32 / WOLF_FPS);
        if let Some(ms) = loop_start_ms
            && ms > 0
        {
            params.loop_start_frames = Some(u64::from(ms) * u64::from(stream.sample_rate()) / 1000);
        }
        self.mixer.play_stream(stream, params)?;
        Ok(())
    }

    fn handle_stop_bgm(&mut self, fade_frames: u32) -> Result<(), WebHostError> {
        self.mixer
            .fade_group(AudioGroup::Bgm, 0.0, fade_frames as f32 / WOLF_FPS, true)?;
        self.stop_all_midi();
        Ok(())
    }

    fn handle_play_bgs(
        &mut self,
        path: &str,
        volume: u8,
        pitch: u16,
        fade_frames: u32,
    ) -> Result<(), WebHostError> {
        self.mixer.stop_group(AudioGroup::Bgs);
        let bgs_scale = self.legacy_group_volumes[1];
        let source = self.open_audio_byte_source(path)?;
        let stream = AudioStream::open_source(
            source,
            audio_extension_hint(path),
            AudioDecodeLimits::default(),
        )?;
        let params = PlayParams::bgs()
            .with_gain(((f32::from(volume) / 100.0) * bgs_scale).clamp(0.0, 2.0))
            .with_pitch(wolf_pitch_percent_to_ratio(u32::from(pitch)))
            .with_fade_in(fade_frames as f32 / WOLF_FPS);
        self.mixer.play_stream(stream, params)?;
        Ok(())
    }

    fn handle_play_se(&mut self, path: &str, volume: u8, pitch: u16) -> Result<(), WebHostError> {
        let se_scale = self.legacy_group_volumes[2];
        let params = PlayParams::se()
            .with_gain(((f32::from(volume) / 100.0) * se_scale).clamp(0.0, 2.0))
            .with_pitch(wolf_pitch_percent_to_ratio(u32::from(pitch)));
        let key = path.to_ascii_lowercase();
        if let Some(cached) = self.se_pcm_cache.get(&key) {
            let clip = Arc::clone(cached);
            self.mixer.play(clip, params)?;
            return Ok(());
        }
        let source = self.open_audio_byte_source(path)?;
        match self.load_se_clip_or_stream_from_source(path, source)? {
            LoadedSeAudio::Clip(clip) => {
                self.mixer.play(clip, params)?;
            }
            LoadedSeAudio::Stream(stream) => {
                self.mixer.play_stream(*stream, params)?;
            }
        }
        Ok(())
    }

    fn handle_preload(&mut self, path: &str) -> Result<(), WebHostError> {
        let source = self.open_audio_byte_source(path)?;
        let len = source.len();
        let source = if len <= MAX_CACHED_SE_PCM_BYTES as u64 {
            let key = path.to_ascii_lowercase();
            if let Some(cached) = self.encoded_audio_cache.get(&key) {
                Arc::new(Arc::clone(cached)) as Arc<dyn AudioByteSource>
            } else {
                // Read from the already-opened (WOLFX-decrypted) streaming source so encrypted
                // `.wolfx` assets are cached in plaintext and never poison `encoded_audio_cache`.
                let raw = read_audio_source_bytes(source.as_ref(), MAX_CACHED_SE_PCM_BYTES)?;
                let raw_len = raw.len();
                let arc: Arc<[u8]> = Arc::from(raw);
                self.encoded_audio_cache
                    .insert(key, Arc::clone(&arc), raw_len);
                Arc::new(arc) as Arc<dyn AudioByteSource>
            }
        } else {
            source
        };
        if source_is_midi(source.as_ref())? {
            let raw = read_audio_source_bytes(source.as_ref(), MAX_AUDIO_INPUT_BYTES)?;
            let _ = parse_midi_header(&raw)?;
        } else {
            // Validate stream header and first packet without expanding full-track PCM.
            let _ = AudioStream::open_source(
                source,
                audio_extension_hint(path),
                AudioDecodeLimits::default(),
            )?;
        }
        Ok(())
    }

    /// Render interleaved stereo `f32` PCM into `output` for `AudioWorklet` / host callbacks.
    /// Outputs silence while paused or after exit.
    pub fn render_audio_f32(&mut self, output: &mut [f32]) -> usize {
        if self.paused || self.exit_requested {
            output.fill(0.0);
            return output.len() / 2;
        }
        self.mixer.render_interleaved_f32(output)
    }

    /// Current decoded short-SE PCM cache memory usage in bytes.
    #[inline]
    pub fn se_pcm_cache_bytes(&self) -> usize {
        self.se_pcm_cache.total_bytes()
    }

    /// Number of short SE clips currently cached as decoded PCM.
    #[inline]
    pub fn se_pcm_cache_entries(&self) -> usize {
        self.se_pcm_cache.len()
    }

    /// Current compressed encoded-audio cache memory usage in bytes.
    #[inline]
    pub fn encoded_audio_cache_bytes(&self) -> usize {
        self.encoded_audio_cache.total_bytes()
    }

    /// Adjust the maximum decoded short-SE PCM cache budget in bytes, evicting LRU entries if needed.
    pub fn set_max_se_pcm_cache_bytes(&mut self, max_bytes: usize) {
        self.se_pcm_cache.set_max_bytes(max_bytes);
    }

    fn open_audio_byte_source(
        &mut self,
        path: &str,
    ) -> Result<Arc<dyn AudioByteSource>, WebHostError> {
        let key = path.to_ascii_lowercase();
        if let Some(cached) = self.encoded_audio_cache.get(&key) {
            return Ok(Arc::new(Arc::clone(cached)) as Arc<dyn AudioByteSource>);
        }
        let vfs_src = self.assets.open_vfs_source(path)?;
        Ok(Arc::new(VfsAudioByteSource(vfs_src)))
    }

    fn load_se_clip_or_stream_from_source(
        &mut self,
        path: &str,
        source: Arc<dyn AudioByteSource>,
    ) -> Result<LoadedSeAudio, WebHostError> {
        let key = path.to_ascii_lowercase();
        if let Some(cached) = self.se_pcm_cache.get(&key) {
            return Ok(LoadedSeAudio::Clip(Arc::clone(cached)));
        }
        let hint_ext = audio_extension_hint(path);
        if source.len() <= MAX_CACHED_SE_PCM_BYTES as u64 {
            let encoded = read_audio_source_bytes(source.as_ref(), MAX_CACHED_SE_PCM_BYTES)?;
            let se_limits = AudioDecodeLimits {
                max_input_bytes: MAX_AUDIO_INPUT_BYTES,
                max_frames: MAX_CACHED_SE_PCM_FRAMES,
            };
            match decode_audio_with_limits(&encoded, hint_ext, se_limits) {
                Ok(clip) => {
                    let clip_bytes = clip.samples.len() * size_of::<f32>();
                    let arc = Arc::new(clip);
                    if clip_bytes <= MAX_CACHED_SE_PCM_BYTES {
                        self.se_pcm_cache.insert(key, Arc::clone(&arc), clip_bytes);
                    }
                    return Ok(LoadedSeAudio::Clip(arc));
                }
                Err(MediaError::AudioFrameLimitExceeded { .. }) => {
                    // Long SE / voice clip (> 1 MiB decoded PCM): fall back cleanly to streaming.
                }
                Err(err) => return Err(err.into()),
            }
        }
        let stream = AudioStream::open_source(source, hint_ext, AudioDecodeLimits::default())?;
        Ok(LoadedSeAudio::Stream(Box::new(stream)))
    }
}

fn source_is_midi(source: &dyn AudioByteSource) -> Result<bool, WebHostError> {
    let mut magic = [0u8; 4];
    let mut read = 0usize;
    while read < magic.len() {
        let n = source
            .read_at(read as u64, &mut magic[read..])
            .map_err(|err| MediaError::AudioDecode(err.to_string()))?;
        if n == 0 {
            break;
        }
        read += n;
    }
    Ok(is_midi(&magic[..read]))
}

fn read_audio_source_bytes(
    source: &dyn AudioByteSource,
    limit: usize,
) -> Result<Vec<u8>, WebHostError> {
    let len_u64 = source.len();
    let len = usize::try_from(len_u64).unwrap_or(usize::MAX);
    if len > limit {
        return Err(MediaError::InputTooLarge { actual: len, limit }.into());
    }
    let mut out = vec![0u8; len];
    let mut off = 0usize;
    while off < len {
        let n = source
            .read_at(off as u64, &mut out[off..])
            .map_err(|err| MediaError::AudioDecode(err.to_string()))?;
        if n == 0 {
            out.truncate(off);
            break;
        }
        off += n;
    }
    Ok(out)
}

fn apply_voice_timing(params: &mut PlayParams, sample_rate: u32, seek_ms: u32, loop_start_ms: u32) {
    params.start_frame = f64::from(seek_ms) * f64::from(sample_rate) / 1000.0;
    if loop_start_ms > 0 {
        params.loop_start_frames = Some(u64::from(loop_start_ms) * u64::from(sample_rate) / 1000);
    }
}

fn bus_to_group(bus: AudioBus) -> AudioGroup {
    match bus {
        AudioBus::Bgm => AudioGroup::Bgm,
        AudioBus::Bgs => AudioGroup::Bgs,
        AudioBus::Se => AudioGroup::Se,
    }
}

pub(super) fn audio_extension_hint(path: &str) -> Option<&'static str> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let bytes = base.as_bytes();
    let stripped = if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".wolfx") {
        &base[..bytes.len() - 6]
    } else {
        base
    };
    if !stripped.contains('.') {
        return None;
    }
    wolf_media::normalize_audio_extension_hint(stripped)
}
