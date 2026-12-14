//! Standard MIDI File (`MThd`) header parsing and pure-Rust SoundFont2 (`rustysynth`) backends.

use std::io::Cursor;
use std::sync::Arc;

use rustysynth::{
    MidiFile, MidiFileLoopType, MidiFileSequencer, SoundFont, Synthesizer, SynthesizerSettings,
};

use crate::MediaError;

use super::{MAX_SAMPLE_RATE, validate_sample_rate};

/// Maximum accepted SoundFont2 (`.sf2`) payload size (`128 MiB`).
pub const MAX_SF2_BYTES: usize = 128 * 1024 * 1024;
/// Minimum synthesizer sample rate supported by `rustysynth` (`16_000` Hz).
const MIN_SYNTH_SAMPLE_RATE: u32 = 16_000;

/// Parsed Standard MIDI File (`MThd`) header metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MidiHeader {
    /// SMF format (`0` = single-track, `1` = multi-track synchronous, `2` = independent tracks).
    pub format: u16,
    /// Number of `MTrk` tracks declared in the header.
    pub track_count: u16,
    /// Timing division (ticks per quarter note if bit 15 is 0, else SMPTE).
    pub division: u16,
}

/// Validate and parse the 14-byte Standard MIDI File (`MThd`) header.
pub fn parse_midi_header(bytes: &[u8]) -> Result<MidiHeader, MediaError> {
    if bytes.len() < 14 || &bytes[..4] != b"MThd" {
        return Err(MediaError::InvalidMidi("missing MThd header".into()));
    }
    let header_len = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if header_len < 6 {
        return Err(MediaError::InvalidMidi(format!(
            "MThd length {header_len} < 6"
        )));
    }
    let format = u16::from_be_bytes([bytes[8], bytes[9]]);
    let track_count = u16::from_be_bytes([bytes[10], bytes[11]]);
    let division = u16::from_be_bytes([bytes[12], bytes[13]]);
    if format > 2 {
        return Err(MediaError::InvalidMidi(format!(
            "unsupported SMF format {format}"
        )));
    }
    if division == 0 {
        return Err(MediaError::InvalidMidi("zero MIDI timing division".into()));
    }
    Ok(MidiHeader {
        format,
        track_count,
        division,
    })
}

/// Optional pure-Rust or host-provided MIDI synthesizer hook for `.mid` playback.
///
/// WOLF RPG Editor 2.x games rely on `GuruguruSMF4.dll` for Standard MIDI File playback.
/// Implementations can be attached to [`crate::SoftwareMixer`] to mix synthesized MIDI
/// seamlessly alongside BGM, BGS, and SE voices on both desktop and WebAssembly targets.
pub trait MidiSynth: Send {
    /// Load a Standard MIDI File (`MThd`) byte sequence and start playback.
    fn load_smf(&mut self, smf_bytes: &[u8], looping: bool) -> Result<(), MediaError>;

    /// Stop playback and silence active notes.
    fn stop(&mut self);

    /// Pause or resume sequencer progression.
    fn set_paused(&mut self, paused: bool);

    /// Set linear output gain (`0.0` = silent, `1.0` = unity).
    fn set_gain(&mut self, gain: f32);

    /// Set stereo pan in WOLF native balance range (`-255..=255`).
    fn set_pan(&mut self, pan: i16);

    /// Set playback tempo/speed multiplier (`1.0` = normal).
    fn set_tempo_scale(&mut self, scale: f32);

    /// Return `true` while a sequence is loaded and actively playing.
    fn is_playing(&self) -> bool;

    /// Render interleaved stereo `f32` samples for `output.len() / 2` frames at `sample_rate`,
    /// overwriting `output`.
    fn render_interleaved_f32(&mut self, sample_rate: u32, output: &mut [f32]);
}

/// Silent placeholder [`MidiSynth`] that validates SMF headers without synthesizing audio.
#[derive(Debug, Default)]
pub struct NullMidiSynth {
    playing: bool,
    paused: bool,
    gain: f32,
    pan: i16,
    tempo_scale: f32,
    header: Option<MidiHeader>,
}

impl NullMidiSynth {
    /// Create a silent [`NullMidiSynth`] instance.
    pub fn new() -> Self {
        Self {
            playing: false,
            paused: false,
            gain: 1.0,
            pan: 0,
            tempo_scale: 1.0,
            header: None,
        }
    }

    /// Return the parsed [`MidiHeader`] of the most recently loaded SMF, if any.
    pub fn loaded_header(&self) -> Option<MidiHeader> {
        self.header
    }
}

impl MidiSynth for NullMidiSynth {
    fn load_smf(&mut self, smf_bytes: &[u8], _looping: bool) -> Result<(), MediaError> {
        self.header = Some(parse_midi_header(smf_bytes)?);
        self.playing = true;
        self.paused = false;
        Ok(())
    }

    fn stop(&mut self) {
        self.playing = false;
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    fn set_gain(&mut self, gain: f32) {
        self.gain = gain.clamp(0.0, 2.0);
    }

    fn set_pan(&mut self, pan: i16) {
        self.pan = pan.clamp(-255, 255);
    }

    fn set_tempo_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.tempo_scale = scale;
        }
    }

    fn is_playing(&self) -> bool {
        self.playing
    }

    fn render_interleaved_f32(&mut self, _sample_rate: u32, output: &mut [f32]) {
        output.fill(0.0);
    }
}

/// Shareable parsed SoundFont2 (`.sf2`) bank used by [`RustySynthMidi`].
#[derive(Clone)]
pub struct SoundFontBank {
    inner: Arc<SoundFont>,
}

impl std::fmt::Debug for SoundFontBank {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundFontBank")
            .field("presets", &self.inner.get_presets().len())
            .field("instruments", &self.inner.get_instruments().len())
            .finish()
    }
}

impl SoundFontBank {
    /// Parse a SoundFont2 (`.sf2`) byte slice with bounded input validation.
    pub fn from_sf2_bytes(sf2_bytes: &[u8]) -> Result<Self, MediaError> {
        if sf2_bytes.len() > MAX_SF2_BYTES {
            return Err(MediaError::InputTooLarge {
                actual: sf2_bytes.len(),
                limit: MAX_SF2_BYTES,
            });
        }
        let mut cursor = Cursor::new(sf2_bytes);
        let sf = SoundFont::new(&mut cursor)
            .map_err(|err| MediaError::InvalidMidi(format!("SoundFont2 parse error: {err}")))?;
        Ok(Self {
            inner: Arc::new(sf),
        })
    }

    /// Number of SoundFont presets loaded.
    pub fn preset_count(&self) -> usize {
        self.inner.get_presets().len()
    }
}

/// Pure-Rust MIT-licensed `rustysynth` [`MidiSynth`] backend supporting runtime-supplied
/// SoundFont2 (`.sf2`) bytes and RPG Maker / WOLF `CC#111` loop markers.
pub struct RustySynthMidi {
    soundfont: SoundFontBank,
    sample_rate: u32,
    sequencer: MidiFileSequencer,
    active: bool,
    paused: bool,
    gain: f32,
    pan: i16,
    tempo_scale: f32,
    left_scratch: Vec<f32>,
    right_scratch: Vec<f32>,
}

impl RustySynthMidi {
    /// Construct a [`RustySynthMidi`] synthesizer from a shared [`SoundFontBank`].
    pub fn new(soundfont: SoundFontBank, sample_rate: u32) -> Result<Self, MediaError> {
        validate_sample_rate(sample_rate)?;
        let synth_rate = sample_rate.clamp(MIN_SYNTH_SAMPLE_RATE, MAX_SAMPLE_RATE);
        let sequencer = build_sequencer(&soundfont, synth_rate)?;
        Ok(Self {
            soundfont,
            sample_rate: synth_rate,
            sequencer,
            active: false,
            paused: false,
            gain: 1.0,
            pan: 0,
            tempo_scale: 1.0,
            left_scratch: Vec::new(),
            right_scratch: Vec::new(),
        })
    }

    /// Parse SoundFont2 (`.sf2`) bytes and construct a [`RustySynthMidi`] synthesizer.
    pub fn from_sf2_bytes(sf2_bytes: &[u8], sample_rate: u32) -> Result<Self, MediaError> {
        let bank = SoundFontBank::from_sf2_bytes(sf2_bytes)?;
        Self::new(bank, sample_rate)
    }

    /// Construct a boxed [`MidiSynth`]: uses [`RustySynthMidi`] when `.sf2` bytes are provided,
    /// or seamlessly falls back to [`NullMidiSynth`] when `sf2_bytes` is `None`.
    pub fn from_optional_sf2(
        sf2_bytes: Option<&[u8]>,
        sample_rate: u32,
    ) -> Result<Box<dyn MidiSynth>, MediaError> {
        validate_sample_rate(sample_rate)?;
        match sf2_bytes {
            Some(bytes) if !bytes.is_empty() => {
                Ok(Box::new(Self::from_sf2_bytes(bytes, sample_rate)?))
            }
            _ => Ok(Box::new(NullMidiSynth::new())),
        }
    }

    /// Synthesizer sample rate in Hz.
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

fn build_sequencer(
    soundfont: &SoundFontBank,
    sample_rate: u32,
) -> Result<MidiFileSequencer, MediaError> {
    let settings = SynthesizerSettings::new(sample_rate as i32);
    let synth = Synthesizer::new(&soundfont.inner, &settings)
        .map_err(|err| MediaError::InvalidMidi(format!("synthesizer init failed: {err}")))?;
    Ok(MidiFileSequencer::new(synth))
}

impl MidiSynth for RustySynthMidi {
    fn load_smf(&mut self, smf_bytes: &[u8], looping: bool) -> Result<(), MediaError> {
        let _ = parse_midi_header(smf_bytes)?;
        let mut cursor = Cursor::new(smf_bytes);
        let midi_file = Arc::new(
            MidiFile::new_with_loop_type(&mut cursor, MidiFileLoopType::RpgMaker)
                .map_err(|err| MediaError::InvalidMidi(format!("SMF parse error: {err}")))?,
        );
        self.sequencer.set_speed(f64::from(self.tempo_scale));
        self.sequencer.play(&midi_file, looping);
        self.active = true;
        self.paused = false;
        Ok(())
    }

    fn stop(&mut self) {
        self.sequencer.stop();
        self.active = false;
        self.paused = false;
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    fn set_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.gain = gain.clamp(0.0, 2.0);
        }
    }

    fn set_pan(&mut self, pan: i16) {
        self.pan = pan.clamp(-255, 255);
    }

    fn set_tempo_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.tempo_scale = scale.clamp(0.1, 4.0);
            self.sequencer.set_speed(f64::from(self.tempo_scale));
        }
    }

    fn is_playing(&self) -> bool {
        self.active && !self.sequencer.end_of_sequence()
    }

    fn render_interleaved_f32(&mut self, sample_rate: u32, output: &mut [f32]) {
        output.fill(0.0);
        let frames = output.len() / 2;
        if frames == 0 || !self.active || self.paused {
            return;
        }
        let target_rate = sample_rate.clamp(MIN_SYNTH_SAMPLE_RATE, MAX_SAMPLE_RATE);
        if target_rate != self.sample_rate
            && let Ok(rebuilt) = build_sequencer(&self.soundfont, target_rate)
        {
            self.sequencer = rebuilt;
            self.sample_rate = target_rate;
            self.active = false;
            return;
        }
        if self.left_scratch.len() < frames {
            self.left_scratch.resize(frames, 0.0);
            self.right_scratch.resize(frames, 0.0);
        }
        let left = &mut self.left_scratch[..frames];
        let right = &mut self.right_scratch[..frames];
        left.fill(0.0);
        right.fill(0.0);
        self.sequencer.render(left, right);

        let (pan_l, pan_r) = crate::mixer::pan_gains(self.pan);
        let gain_l = self.gain * pan_l;
        let gain_r = self.gain * pan_r;
        for i in 0..frames {
            output[i * 2] = (left[i] * gain_l).clamp(-1.0, 1.0);
            output[i * 2 + 1] = (right[i] * gain_r).clamp(-1.0, 1.0);
        }
        if self.sequencer.end_of_sequence() {
            self.active = false;
        }
    }
}
