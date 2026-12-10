//! Pure-Rust audio decoding (OGG Vorbis with `LOOPSTART`/`LOOPLENGTH`, MP3, WAV PCM & ADPCM)
//! plus Standard MIDI File (`MThd`) detection and the [`MidiSynth`] backend hook.

use std::io::{self, Cursor};
use std::sync::Arc;

use rustysynth::{
    MidiFile, MidiFileLoopType, MidiFileSequencer, SoundFont, Synthesizer, SynthesizerSettings,
};
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{CODEC_TYPE_NULL, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{Metadata, MetadataOptions, MetadataRevision, Value};
use symphonia::core::probe::Hint;

use crate::MediaError;

/// Minimum accepted audio sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum accepted audio sample rate in Hz.
pub const MAX_SAMPLE_RATE: u32 = 192_000;
/// Default maximum encoded audio input size (`64 MiB`).
pub const MAX_AUDIO_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Default maximum decoded stereo frame count (`32_000_000` frames ~= 12 min @ 44.1 kHz).
pub const MAX_AUDIO_FRAMES: usize = 32_000_000;
/// Maximum accepted SoundFont2 (`.sf2`) payload size (`128 MiB`).
pub const MAX_SF2_BYTES: usize = 128 * 1024 * 1024;
/// Minimum synthesizer sample rate supported by `rustysynth` (`16_000` Hz).
const MIN_SYNTH_SAMPLE_RATE: u32 = 16_000;
/// Threshold of consumed leading frames before compacting an [`AudioStream`]'s sliding PCM window.
const STREAM_WINDOW_COMPACT_FRAMES: usize = 4096;
/// Pre-roll frames decoded before a non-zero seek target so Vorbis MDCT overlap-add and
/// MP3 synthesis filterbank / bit reservoir converge to bit-exact linear-decode samples.
const STREAM_SEEK_PRIMING_FRAMES: u64 = 4096;

/// Supported audio container/stream formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    /// Ogg Vorbis (`.ogg`).
    OggVorbis,
    /// MPEG Layer III (`.mp3`), optionally preceded by an ID3v2 tag.
    Mp3,
    /// RIFF WAVE (`.wav`, PCM 8/16/24/32-bit, IEEE float, IMA/MS ADPCM).
    Wav,
    /// Standard MIDI File (`.mid`, `MThd`).
    Midi,
}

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

    /// Decode an OGG Vorbis, MP3, or WAV byte slice using default limits.
    pub fn decode(bytes: &[u8]) -> Result<Self, MediaError> {
        decode_audio(bytes)
    }

    /// Decode an OGG Vorbis, MP3, or WAV byte slice with custom safety limits.
    pub fn decode_with_limits(
        bytes: &[u8],
        limits: AudioDecodeLimits,
    ) -> Result<Self, MediaError> {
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

/// Resolve `(loop_start, loop_end)` within `0..=total_frames` with `loop_start < loop_end`.
pub(crate) fn resolve_loop_bounds(
    total_frames: usize,
    loop_start_frames: Option<u64>,
    loop_length_frames: Option<u64>,
) -> (usize, usize) {
    let (s, e) = resolve_loop_bounds_u64(
        total_frames as u64,
        loop_start_frames,
        loop_length_frames,
    );
    (s as usize, e as usize)
}

/// Resolve `(loop_start, loop_end)` in `u64` frame coordinates with `loop_start < loop_end`.
pub(crate) fn resolve_loop_bounds_u64(
    total_frames: u64,
    loop_start_frames: Option<u64>,
    loop_length_frames: Option<u64>,
) -> (u64, u64) {
    if total_frames == 0 {
        return (0, 0);
    }
    let start = match loop_start_frames {
        Some(s) if s < total_frames => s,
        _ => 0,
    };
    let end = match loop_length_frames {
        Some(len) if len > 0 => start.saturating_add(len).min(total_frames),
        _ => total_frames,
    };
    if end <= start {
        (0, total_frames)
    } else {
        (start, end)
    }
}

/// Validate that a sample rate is within `MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE`.
pub fn validate_sample_rate(sample_rate: u32) -> Result<(), MediaError> {
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(MediaError::InvalidSampleRate(sample_rate));
    }
    Ok(())
}

/// Return `true` if `bytes` begins with the Standard MIDI File header magic (`MThd`).
#[inline]
pub fn is_midi(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MThd")
}

/// Detect audio format from leading binary signatures.
pub fn detect_audio_format(bytes: &[u8]) -> Option<AudioFormat> {
    if is_midi(bytes) {
        return Some(AudioFormat::Midi);
    }
    if bytes.starts_with(b"OggS") {
        return Some(AudioFormat::OggVorbis);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(AudioFormat::Wav);
    }
    if bytes.starts_with(b"ID3") || has_mpeg_audio_sync(bytes) {
        return Some(AudioFormat::Mp3);
    }
    None
}

fn has_mpeg_audio_sync(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    // Check leading frame sync (11 set bits, valid MPEG version != 01, valid layer != 00,
    // valid bitrate index != 15, valid sample rate index != 3).
    let b0 = bytes[0];
    let b1 = bytes[1];
    let b2 = bytes[2];
    b0 == 0xFF
        && (b1 & 0xE0) == 0xE0
        && ((b1 >> 3) & 0x03) != 0x01
        && ((b1 >> 1) & 0x03) != 0x00
        && ((b2 >> 4) & 0x0F) != 0x0F
        && ((b2 >> 2) & 0x03) != 0x03
}

/// Decode an OGG Vorbis, MP3, or WAV audio buffer into interleaved stereo `f32` PCM.
///
/// Parses Vorbis `LOOPSTART` / `LOOPLENGTH` (and `LOOPEND` fallback) comments as well as
/// RIFF WAV `smpl` loop markers when present. Returns [`MediaError::MidiRequiresSynth`]
/// for Standard MIDI Files (`MThd`).
pub fn decode_audio(bytes: &[u8]) -> Result<AudioClip, MediaError> {
    decode_audio_with_limits(bytes, None, AudioDecodeLimits::default())
}

/// Decode an audio buffer with an optional file extension hint (e.g. `"ogg"`, `"mp3"`, `"wav"`).
pub fn decode_audio_with_hint(bytes: &[u8], hint_ext: Option<&str>) -> Result<AudioClip, MediaError> {
    decode_audio_with_limits(bytes, hint_ext, AudioDecodeLimits::default())
}

/// Zero-copy seekable `symphonia` [`MediaSource`] backed by shared compressed bytes.
struct ArcBytesSource(Cursor<Arc<[u8]>>);

impl io::Read for ArcBytesSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::Seek for ArcBytesSource {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

impl MediaSource for ArcBytesSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
}

struct ProbedStream {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    codec_params: CodecParameters,
    loop_tags: LoopTags,
}

fn build_hint(hint_ext: Option<&str>, detected: Option<AudioFormat>) -> Hint {
    let mut hint = Hint::new();
    if let Some(ext) = hint_ext {
        hint.with_extension(ext);
    } else if let Some(fmt) = detected {
        match fmt {
            AudioFormat::OggVorbis => {
                hint.with_extension("ogg");
            }
            AudioFormat::Mp3 => {
                hint.with_extension("mp3");
            }
            AudioFormat::Wav => {
                hint.with_extension("wav");
            }
            AudioFormat::Midi => {}
        }
    }
    hint
}

fn probe_arc_stream(
    data: Arc<[u8]>,
    hint_ext: Option<&str>,
    detected: Option<AudioFormat>,
) -> Result<ProbedStream, MediaError> {
    let hint = build_hint(hint_ext, detected);
    let source = ArcBytesSource(Cursor::new(data));
    let mss = MediaSourceStream::new(Box::new(source), Default::default());

    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|err| match err {
            SymphoniaError::Unsupported(_) if detected.is_none() => {
                MediaError::UnsupportedAudioFormat
            }
            other => MediaError::AudioDecode(other.to_string()),
        })?;

    let mut loop_tags = LoopTags::default();
    if let Some(probed_meta) = probed.metadata.get() {
        scan_metadata(probed_meta, &mut loop_tags);
    }
    scan_metadata(probed.format.metadata(), &mut loop_tags);

    let track = probed
        .format
        .default_track()
        .or_else(|| {
            probed
                .format
                .tracks()
                .iter()
                .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        })
        .ok_or_else(|| MediaError::AudioDecode("no decodable audio track found".into()))?;

    let track_id = track.id;
    let codec_params = track.codec_params.clone();

    let decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|err| MediaError::AudioDecode(err.to_string()))?;

    Ok(ProbedStream {
        format: probed.format,
        decoder,
        track_id,
        codec_params,
        loop_tags,
    })
}

fn copy_decoded_interleaved<'a>(
    decoded: AudioBufferRef<'_>,
    sample_buf: &'a mut Option<SampleBuffer<f32>>,
) -> Result<(&'a [f32], usize, usize, u32), MediaError> {
    let spec = *decoded.spec();
    let channels = spec.channels.count();
    if channels == 0 {
        return Err(MediaError::AudioDecode("audio packet has 0 channels".into()));
    }
    let frames = decoded.frames();
    let needed_samples = decoded.capacity() * channels;
    let recreate = sample_buf
        .as_ref()
        .is_none_or(|buf| buf.capacity() < needed_samples);
    if recreate {
        *sample_buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
    }
    let buf = sample_buf.as_mut().expect("sample buffer initialized");
    buf.copy_interleaved_ref(decoded);
    Ok((buf.samples(), channels, frames, spec.rate))
}

fn append_interleaved_stereo(
    out: &mut Vec<f32>,
    interleaved: &[f32],
    channels: usize,
    skip_frames: usize,
) {
    let start = skip_frames.saturating_mul(channels);
    if start >= interleaved.len() {
        return;
    }
    let slice = &interleaved[start..];
    match channels {
        1 => {
            out.reserve(slice.len() * 2);
            for &s in slice {
                out.push(s);
                out.push(s);
            }
        }
        2 => {
            out.extend_from_slice(slice);
        }
        _ => {
            let frames = slice.len() / channels;
            out.reserve(frames * 2);
            // Safely fold multi-channel streams into stereo (front-left/right + optional center).
            for frame in slice.chunks_exact(channels) {
                let mut left = frame[0];
                let mut right = frame[1];
                if channels >= 3 {
                    let center = frame[2] * 0.707_106_77;
                    left = (left + center).clamp(-1.0, 1.0);
                    right = (right + center).clamp(-1.0, 1.0);
                }
                out.push(left);
                out.push(right);
            }
        }
    }
}

/// Streaming chunked stereo `f32` audio decoder backed by `symphonia`.
///
/// Retains only the compressed audio payload (`Arc<[u8]>`) and a small sliding PCM
/// window (~64 KiB) instead of expanding multi-minute OGG/MP3/WAV tracks into full-track
/// PCM, while supporting sample-accurate primed seeking and loop-point wrapping.
pub struct AudioStream {
    data: Arc<[u8]>,
    hint_ext: Option<String>,
    detected: Option<AudioFormat>,
    limits: AudioDecodeLimits,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    loop_start_frames: Option<u64>,
    loop_length_frames: Option<u64>,
    total_frames_hint: Option<u64>,
    known_total_frames: Option<u64>,
    ts_origin: u64,
    sample_buf: Option<SampleBuffer<f32>>,
    window: Vec<f32>,
    window_start_frame: u64,
    window_head_frames: usize,
    eof_reached: bool,
    first_frame: [f32; 2],
    watched_loop_start: Option<u64>,
    cached_loop_start: Option<(u64, [f32; 2])>,
}

impl std::fmt::Debug for AudioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioStream")
            .field("format", &self.detected)
            .field("compressed_bytes", &self.data.len())
            .field("sample_rate", &self.sample_rate)
            .field("loop_start_frames", &self.loop_start_frames)
            .field("loop_length_frames", &self.loop_length_frames)
            .field("window_start_frame", &self.window_start_frame)
            .field("buffered_frames", &self.buffered_frames())
            .field("known_total_frames", &self.known_total_frames)
            .finish()
    }
}

impl AudioStream {
    /// Open a streaming decoder over shared compressed OGG Vorbis, MP3, or WAV bytes.
    ///
    /// Decodes only the first non-empty packet to validate sample rate and extract
    /// OGG Vorbis `LOOPSTART`/`LOOPLENGTH`/`LOOPEND` comments and WAV `smpl` markers.
    pub fn open(
        bytes: Arc<[u8]>,
        hint_ext: Option<&str>,
        limits: AudioDecodeLimits,
    ) -> Result<Self, MediaError> {
        if bytes.len() > limits.max_input_bytes {
            return Err(MediaError::InputTooLarge {
                actual: bytes.len(),
                limit: limits.max_input_bytes,
            });
        }
        if bytes.is_empty() {
            return Err(MediaError::UnsupportedAudioFormat);
        }
        let detected = detect_audio_format(&bytes);
        if detected == Some(AudioFormat::Midi) {
            return Err(MediaError::MidiRequiresSynth);
        }
        let wav_smpl_loop = if detected == Some(AudioFormat::Wav) {
            parse_wav_smpl_loop(&bytes)
        } else {
            None
        };

        let mut probed = probe_arc_stream(Arc::clone(&bytes), hint_ext, detected)?;
        let mut sample_rate = probed.codec_params.sample_rate;
        let total_frames_hint = probed.codec_params.n_frames;
        let mut sample_buf: Option<SampleBuffer<f32>> = None;
        let mut window: Vec<f32> = Vec::with_capacity(STREAM_WINDOW_COMPACT_FRAMES * 4);
        let mut ts_origin: Option<u64> = None;

        // Decode only until the first non-empty audio packet so sample rate & OGG comment
        // metadata headers are guaranteed to be observed without decoding the whole file.
        loop {
            let packet = match probed.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => {
                    probed.decoder.reset();
                    continue;
                }
                Err(err) => return Err(MediaError::AudioDecode(err.to_string())),
            };
            scan_metadata(probed.format.metadata(), &mut probed.loop_tags);
            if packet.track_id() != probed.track_id {
                continue;
            }
            let pkt_ts = packet.ts();
            let decoded = match probed.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(SymphoniaError::ResetRequired) => {
                    probed.decoder.reset();
                    continue;
                }
                Err(err) => return Err(MediaError::AudioDecode(err.to_string())),
            };
            let (interleaved, channels, frames, rate) =
                copy_decoded_interleaved(decoded, &mut sample_buf)?;
            if sample_rate.is_none() {
                sample_rate = Some(rate);
            }
            if frames == 0 {
                continue;
            }
            if frames > limits.max_frames {
                return Err(MediaError::AudioFrameLimitExceeded {
                    frames,
                    limit: limits.max_frames,
                });
            }
            ts_origin = Some(pkt_ts);
            append_interleaved_stereo(&mut window, interleaved, channels, 0);
            break;
        }

        scan_metadata(probed.format.metadata(), &mut probed.loop_tags);
        let rate =
            sample_rate.ok_or_else(|| MediaError::AudioDecode("missing sample rate".into()))?;
        validate_sample_rate(rate)?;
        if window.is_empty() {
            return Err(MediaError::InvalidPcm(
                "decoded audio stream contained zero frames".into(),
            ));
        }

        let (loop_start_frames, loop_length_frames) =
            finalize_loop_tags(probed.loop_tags, wav_smpl_loop);
        let first_frame = [window[0], window[1]];

        Ok(Self {
            data: bytes,
            hint_ext: hint_ext.map(str::to_owned),
            detected,
            limits,
            format: probed.format,
            decoder: probed.decoder,
            track_id: probed.track_id,
            sample_rate: rate,
            loop_start_frames,
            loop_length_frames,
            total_frames_hint,
            known_total_frames: None,
            ts_origin: ts_origin.unwrap_or(0),
            sample_buf,
            window,
            window_start_frame: 0,
            window_head_frames: 0,
            eof_reached: false,
            first_frame,
            watched_loop_start: None,
            cached_loop_start: None,
        })
    }

    /// Source sample rate in Hz (`8000..=192000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Detected audio container format, if known.
    #[inline]
    pub fn format(&self) -> Option<AudioFormat> {
        self.detected
    }

    /// Size of the compressed audio payload retained by this stream in bytes.
    #[inline]
    pub fn compressed_len(&self) -> usize {
        self.data.len()
    }

    /// Optional loop start frame parsed from Vorbis comments or WAV `smpl`.
    #[inline]
    pub fn loop_start_frames(&self) -> Option<u64> {
        self.loop_start_frames
    }

    /// Optional loop length in frames parsed from Vorbis comments or WAV `smpl`.
    #[inline]
    pub fn loop_length_frames(&self) -> Option<u64> {
        self.loop_length_frames
    }

    /// Optional total frame count reported by the container header.
    #[inline]
    pub fn total_frames_hint(&self) -> Option<u64> {
        self.total_frames_hint
    }

    /// Exact total frame count once EOF has been observed at least once.
    #[inline]
    pub fn known_total_frames(&self) -> Option<u64> {
        self.known_total_frames
    }

    /// Number of unconsumed stereo frames currently buffered in the sliding PCM window.
    #[inline]
    pub fn buffered_frames(&self) -> usize {
        (self.window.len() / 2).saturating_sub(self.window_head_frames)
    }

    /// Current heap allocation size of the sliding PCM window in bytes.
    #[inline]
    pub fn window_capacity_bytes(&self) -> usize {
        self.window.capacity() * std::mem::size_of::<f32>()
    }

    #[inline]
    fn window_frames(&self) -> usize {
        self.window.len() / 2
    }

    #[inline]
    fn window_end_frame(&self) -> u64 {
        self.window_start_frame + self.window_frames() as u64
    }

    /// Register a loop start frame so the stream passively caches its single stereo sample
    /// (8 bytes) when decoded, enabling pop-free boundary interpolation on wrap.
    pub(crate) fn set_watched_loop_start(&mut self, frame: Option<u64>) {
        self.watched_loop_start = frame;
        if let Some(target) = frame {
            if target == 0 {
                self.cached_loop_start = Some((0, self.first_frame));
            } else if self.cached_loop_start.is_none_or(|(f, _)| f != target)
                && let Some(sample) = self.frame_in_window(target)
            {
                self.cached_loop_start = Some((target, sample));
            }
        }
    }

    #[inline]
    pub(crate) fn cached_loop_start_sample(&self, frame: u64) -> Option<[f32; 2]> {
        if frame == 0 {
            return Some(self.first_frame);
        }
        match self.cached_loop_start {
            Some((cached_frame, sample)) if cached_frame == frame => Some(sample),
            _ => None,
        }
    }

    #[inline]
    fn frame_in_window(&self, frame: u64) -> Option<[f32; 2]> {
        if frame < self.window_start_frame || frame >= self.window_end_frame() {
            return None;
        }
        let idx = ((frame - self.window_start_frame) as usize) * 2;
        Some([self.window[idx], self.window[idx + 1]])
    }

    fn maybe_capture_watched_loop_start(&mut self) {
        if let Some(target) = self.watched_loop_start
            && self.cached_loop_start.is_none_or(|(f, _)| f != target)
            && let Some(sample) = self.frame_in_window(target)
        {
            self.cached_loop_start = Some((target, sample));
        }
    }

    /// Discard already-consumed frames prior to `keep_from_frame` and compact the sliding
    /// window in place once consumed slack reaches [`STREAM_WINDOW_COMPACT_FRAMES`].
    pub(crate) fn discard_before(&mut self, keep_from_frame: u64) {
        if keep_from_frame <= self.window_start_frame {
            return;
        }
        let advance = (keep_from_frame - self.window_start_frame)
            .min(self.window_frames() as u64) as usize;
        if advance > self.window_head_frames {
            self.window_head_frames = advance;
        }
        if self.window_head_frames >= STREAM_WINDOW_COMPACT_FRAMES {
            self.compact_window();
        }
    }

    fn compact_window(&mut self) {
        if self.window_head_frames == 0 {
            return;
        }
        let drop_samples = (self.window_head_frames * 2).min(self.window.len());
        let remaining = self.window.len() - drop_samples;
        if remaining > 0 {
            self.window.copy_within(drop_samples.., 0);
        }
        self.window.truncate(remaining);
        self.window_start_frame += (drop_samples / 2) as u64;
        self.window_head_frames = 0;
    }

    /// Ensure source frame `frame` is decoded in the sliding window and return its stereo
    /// sample, or `Ok(None)` if `frame` is at/beyond stream EOF.
    pub(crate) fn ensure_frame(&mut self, frame: u64) -> Result<Option<[f32; 2]>, MediaError> {
        let readable_start = self.window_start_frame + self.window_head_frames as u64;
        if frame < self.window_start_frame {
            self.seek_to_frame(frame)?;
        } else if frame < readable_start {
            self.window_head_frames = (frame - self.window_start_frame) as usize;
        }

        while frame >= self.window_end_frame() && !self.eof_reached {
            if frame > self.window_start_frame + STREAM_WINDOW_COMPACT_FRAMES as u64 {
                self.discard_before(frame.saturating_sub(1));
            }
            if !self.decode_next_packet()? {
                break;
            }
        }
        Ok(self.frame_in_window(frame))
    }

    fn decode_next_packet(&mut self) -> Result<bool, MediaError> {
        if self.eof_reached {
            return Ok(false);
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    self.eof_reached = true;
                    if self.known_total_frames.is_none() {
                        self.known_total_frames = Some(self.window_end_frame());
                    }
                    return Ok(false);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(MediaError::AudioDecode(err.to_string())),
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    self.eof_reached = true;
                    if self.known_total_frames.is_none() {
                        self.known_total_frames = Some(self.window_end_frame());
                    }
                    return Ok(false);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(MediaError::AudioDecode(err.to_string())),
            };

            let cur_end = self.window_start_frame + (self.window.len() / 2) as u64;
            let (interleaved, channels, frames, _) =
                copy_decoded_interleaved(decoded, &mut self.sample_buf)?;
            if frames == 0 {
                continue;
            }

            let next_end = cur_end.saturating_add(frames as u64);
            if next_end > self.limits.max_frames as u64 {
                let allowed = (self.limits.max_frames as u64).saturating_sub(cur_end) as usize;
                if allowed > 0 {
                    append_interleaved_stereo(
                        &mut self.window,
                        &interleaved[..allowed * channels],
                        channels,
                        0,
                    );
                    self.maybe_capture_watched_loop_start();
                }
                self.eof_reached = true;
                if self.known_total_frames.is_none() {
                    self.known_total_frames = Some(self.window_end_frame());
                }
                return Ok(allowed > 0);
            }

            append_interleaved_stereo(&mut self.window, interleaved, channels, 0);
            self.maybe_capture_watched_loop_start();
            return Ok(true);
        }
    }

    fn reopen_at_start(&mut self) -> Result<(), MediaError> {
        let probed = probe_arc_stream(
            Arc::clone(&self.data),
            self.hint_ext.as_deref(),
            self.detected,
        )?;
        self.format = probed.format;
        self.decoder = probed.decoder;
        self.track_id = probed.track_id;
        self.window.clear();
        self.window_start_frame = 0;
        self.window_head_frames = 0;
        self.eof_reached = false;
        let _ = self.decode_next_packet()?;
        Ok(())
    }

    fn linear_seek_from_start(&mut self, target_frame: u64) -> Result<(), MediaError> {
        self.reopen_at_start()?;
        if target_frame == 0 {
            return Ok(());
        }
        while self.window_end_frame() <= target_frame && !self.eof_reached {
            // Keep memory strictly bounded while skipping forward linearly.
            let drop_to = self.window_end_frame();
            self.discard_before(drop_to);
            self.compact_window();
            if !self.decode_next_packet()? {
                break;
            }
        }
        if target_frame < self.window_end_frame() && target_frame >= self.window_start_frame {
            self.window_head_frames = (target_frame - self.window_start_frame) as usize;
        } else {
            self.window.clear();
            self.window_start_frame = target_frame;
            self.window_head_frames = 0;
        }
        Ok(())
    }

    /// Position the stream at exact source frame `target_frame` using primed accurate
    /// container seeking (matching full linear decode bit-for-bit across OGG Vorbis, MP3,
    /// and WAV), falling back to bounded linear skip if container seeking is unavailable.
    pub fn seek_to_frame(&mut self, target_frame: u64) -> Result<(), MediaError> {
        if target_frame >= self.window_start_frame && target_frame < self.window_end_frame() {
            self.window_head_frames = (target_frame - self.window_start_frame) as usize;
            self.maybe_capture_watched_loop_start();
            return Ok(());
        }
        if target_frame == 0 {
            return self.reopen_at_start();
        }
        if let Some(total) = self.known_total_frames
            && target_frame >= total
        {
            self.window.clear();
            self.window_start_frame = target_frame;
            self.window_head_frames = 0;
            self.eof_reached = true;
            return Ok(());
        }

        // Prime Vorbis MDCT overlap-add & MP3 bit reservoir/synthesis filterbank by seeking
        // STREAM_SEEK_PRIMING_FRAMES earlier and discarding pre-roll frames up to target_frame.
        let seek_ts = self
            .ts_origin
            .saturating_add(target_frame)
            .saturating_sub(STREAM_SEEK_PRIMING_FRAMES);
        let seek_ok = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::TimeStamp {
                    ts: seek_ts,
                    track_id: self.track_id,
                },
            )
            .is_ok();

        if !seek_ok {
            return self.linear_seek_from_start(target_frame);
        }

        self.decoder.reset();
        self.window.clear();
        self.window_head_frames = 0;
        self.eof_reached = false;

        let mut running_frame: Option<u64> = None;
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    // Reached EOF before target_frame; verify exact total frames linearly if unknown.
                    if self.known_total_frames.is_none() {
                        return self.linear_seek_from_start(target_frame);
                    }
                    self.window.clear();
                    self.window_start_frame = target_frame;
                    self.window_head_frames = 0;
                    self.eof_reached = true;
                    return Ok(());
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return self.linear_seek_from_start(target_frame),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let pkt_ts = packet.ts();
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    if self.known_total_frames.is_none() {
                        return self.linear_seek_from_start(target_frame);
                    }
                    self.window.clear();
                    self.window_start_frame = target_frame;
                    self.window_head_frames = 0;
                    self.eof_reached = true;
                    return Ok(());
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return self.linear_seek_from_start(target_frame),
            };

            let (interleaved, channels, frames, _) =
                copy_decoded_interleaved(decoded, &mut self.sample_buf)?;
            if frames == 0 {
                continue;
            }

            let raw_start = pkt_ts.saturating_sub(self.ts_origin);
            let pkt_start = match running_frame {
                None => {
                    if raw_start > target_frame {
                        // Container seek overshot target_frame: fall back to exact linear skip.
                        return self.linear_seek_from_start(target_frame);
                    }
                    raw_start
                }
                Some(expected) => raw_start.max(expected),
            };
            let pkt_end = pkt_start.saturating_add(frames as u64);
            running_frame = Some(pkt_end);

            if pkt_end <= target_frame {
                continue;
            }

            let skip_frames = (target_frame - pkt_start) as usize;
            self.window_start_frame = target_frame;
            append_interleaved_stereo(&mut self.window, interleaved, channels, skip_frames);
            self.maybe_capture_watched_loop_start();
            return Ok(());
        }
    }
}

/// Decode an audio buffer with an optional extension hint and explicit safety limits.
pub fn decode_audio_with_limits(
    bytes: &[u8],
    hint_ext: Option<&str>,
    limits: AudioDecodeLimits,
) -> Result<AudioClip, MediaError> {
    if bytes.len() > limits.max_input_bytes {
        return Err(MediaError::InputTooLarge {
            actual: bytes.len(),
            limit: limits.max_input_bytes,
        });
    }
    if bytes.is_empty() {
        return Err(MediaError::UnsupportedAudioFormat);
    }
    let detected = detect_audio_format(bytes);
    if detected == Some(AudioFormat::Midi) {
        return Err(MediaError::MidiRequiresSynth);
    }

    // For WAV, inspect optional `smpl` loop chunk directly before symphonia consumes the buffer.
    let wav_smpl_loop = if detected == Some(AudioFormat::Wav) {
        parse_wav_smpl_loop(bytes)
    } else {
        None
    };

    let mut probed = probe_arc_stream(Arc::from(bytes), hint_ext, detected)?;
    let mut sample_rate = probed.codec_params.sample_rate;
    let mut stereo_samples: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match probed.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                probed.decoder.reset();
                continue;
            }
            Err(err) => {
                return Err(MediaError::AudioDecode(err.to_string()));
            }
        };

        // OGG Vorbis comment header packets are delivered via format metadata revisions.
        scan_metadata(probed.format.metadata(), &mut probed.loop_tags);

        if packet.track_id() != probed.track_id {
            continue;
        }

        let decoded = match probed.decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                probed.decoder.reset();
                continue;
            }
            Err(err) => {
                return Err(MediaError::AudioDecode(err.to_string()));
            }
        };

        let (interleaved, channels, frames_in_packet, rate) =
            copy_decoded_interleaved(decoded, &mut sample_buf)?;
        if sample_rate.is_none() {
            sample_rate = Some(rate);
        }
        if frames_in_packet == 0 {
            continue;
        }

        let total_frames = (stereo_samples.len() / 2)
            .checked_add(frames_in_packet)
            .ok_or(MediaError::AudioFrameLimitExceeded {
                frames: usize::MAX,
                limit: limits.max_frames,
            })?;
        if total_frames > limits.max_frames {
            return Err(MediaError::AudioFrameLimitExceeded {
                frames: total_frames,
                limit: limits.max_frames,
            });
        }

        append_interleaved_stereo(&mut stereo_samples, interleaved, channels, 0);
    }

    // Final metadata sweep after stream completion.
    scan_metadata(probed.format.metadata(), &mut probed.loop_tags);

    let rate = sample_rate.ok_or_else(|| MediaError::AudioDecode("missing sample rate".into()))?;
    validate_sample_rate(rate)?;

    if stereo_samples.is_empty() {
        return Err(MediaError::InvalidPcm(
            "decoded audio stream contained zero frames".into(),
        ));
    }

    let (loop_start_frames, loop_length_frames) =
        finalize_loop_tags(probed.loop_tags, wav_smpl_loop);

    AudioClip::new(rate, stereo_samples, loop_start_frames, loop_length_frames)
}

#[derive(Default)]
struct LoopTags {
    loop_start: Option<u64>,
    loop_length: Option<u64>,
    loop_end: Option<u64>,
}

fn scan_metadata(mut meta: Metadata<'_>, out: &mut LoopTags) {
    loop {
        if let Some(rev) = meta.current() {
            collect_loop_tags(rev, out);
        }
        if meta.pop().is_none() {
            break;
        }
    }
}

fn collect_loop_tags(rev: &MetadataRevision, out: &mut LoopTags) {
    for tag in rev.tags() {
        let key = tag.key.trim();
        if key.eq_ignore_ascii_case("LOOPSTART") || key.eq_ignore_ascii_case("LOOP_START") {
            if let Some(v) = parse_tag_u64(&tag.value) {
                out.loop_start = Some(v);
            }
        } else if key.eq_ignore_ascii_case("LOOPLENGTH")
            || key.eq_ignore_ascii_case("LOOP_LENGTH")
        {
            if let Some(v) = parse_tag_u64(&tag.value) {
                out.loop_length = Some(v);
            }
        } else if (key.eq_ignore_ascii_case("LOOPEND") || key.eq_ignore_ascii_case("LOOP_END"))
            && let Some(v) = parse_tag_u64(&tag.value)
        {
            out.loop_end = Some(v);
        }
    }
}

fn parse_tag_u64(value: &Value) -> Option<u64> {
    match value {
        Value::UnsignedInt(v) => Some(*v),
        Value::SignedInt(v) if *v >= 0 => Some(*v as u64),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn finalize_loop_tags(
    tags: LoopTags,
    wav_smpl_loop: Option<(u64, u64)>,
) -> (Option<u64>, Option<u64>) {
    if tags.loop_start.is_some() || tags.loop_length.is_some() {
        let length = tags.loop_length.or_else(|| {
            match (tags.loop_start, tags.loop_end) {
                (Some(start), Some(end)) if end > start => Some(end - start),
                _ => None,
            }
        });
        return (tags.loop_start, length);
    }
    if let Some((start, length)) = wav_smpl_loop {
        return (Some(start), Some(length));
    }
    (None, None)
}

/// Extract the first forward loop `(start_frame, length_frames)` from a WAV `smpl` chunk, if present.
fn parse_wav_smpl_loop(bytes: &[u8]) -> Option<(u64, u64)> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    while offset.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let id = &bytes[offset..offset + 4];
        let chunk_len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        offset += 8;
        let data_end = offset.checked_add(chunk_len)?;
        if data_end > bytes.len() {
            break;
        }
        if id == b"smpl" && chunk_len >= 60 {
            let chunk = &bytes[offset..data_end];
            let num_loops = u32::from_le_bytes(chunk[28..32].try_into().ok()?);
            if num_loops > 0 {
                let start = u32::from_le_bytes(chunk[44..48].try_into().ok()?);
                let end = u32::from_le_bytes(chunk[48..52].try_into().ok()?);
                if end >= start {
                    let length = u64::from(end) - u64::from(start) + 1;
                    return Some((u64::from(start), length));
                }
            }
        }
        offset = data_end.checked_add(chunk_len % 2)?;
    }
    None
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn build_pcm_wav(
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        float_format: bool,
        data: &[u8],
        smpl_loop: Option<(u32, u32)>,
    ) -> Vec<u8> {
        let format_tag: u16 = if float_format { 3 } else { 1 };
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * u32::from(block_align);

        let mut chunks = Vec::new();
        chunks.extend_from_slice(b"fmt ");
        chunks.extend_from_slice(&16u32.to_le_bytes());
        chunks.extend_from_slice(&format_tag.to_le_bytes());
        chunks.extend_from_slice(&channels.to_le_bytes());
        chunks.extend_from_slice(&sample_rate.to_le_bytes());
        chunks.extend_from_slice(&byte_rate.to_le_bytes());
        chunks.extend_from_slice(&block_align.to_le_bytes());
        chunks.extend_from_slice(&bits_per_sample.to_le_bytes());

        chunks.extend_from_slice(b"data");
        chunks.extend_from_slice(&(data.len() as u32).to_le_bytes());
        chunks.extend_from_slice(data);
        if !data.len().is_multiple_of(2) {
            chunks.push(0);
        }

        if let Some((loop_start, loop_end)) = smpl_loop {
            let mut smpl = vec![0u8; 60];
            smpl[28..32].copy_from_slice(&1u32.to_le_bytes());
            smpl[44..48].copy_from_slice(&loop_start.to_le_bytes());
            smpl[48..52].copy_from_slice(&loop_end.to_le_bytes());
            chunks.extend_from_slice(b"smpl");
            chunks.extend_from_slice(&(smpl.len() as u32).to_le_bytes());
            chunks.extend_from_slice(&smpl);
        }

        let mut out = Vec::with_capacity(12 + chunks.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(&chunks);
        out
    }

    #[test]
    fn decode_wav_8_16_24_32_bit_pcm_and_smpl_loop() {
        // 8-bit unsigned mono
        let wav8 = build_pcm_wav(16000, 1, 8, false, &[128, 255, 0], None);
        let clip8 = decode_audio(&wav8).unwrap();
        assert_eq!(clip8.sample_rate, 16000);
        assert_eq!(clip8.frame_count(), 3);
        assert!(clip8.samples[0].abs() < 0.02);
        assert!((clip8.samples[2] - 1.0).abs() < 0.02);
        assert!((clip8.samples[4] + 1.0).abs() < 0.02);
        assert_eq!(clip8.samples[0], clip8.samples[1]);

        // 16-bit stereo with smpl loop
        let mut data16 = Vec::new();
        for s in [16384i16, -16384i16, 32767i16, -32768i16, 0i16, 0i16] {
            data16.extend_from_slice(&s.to_le_bytes());
        }
        let wav16 = build_pcm_wav(44100, 2, 16, false, &data16, Some((1, 2)));
        let clip16 = decode_audio(&wav16).unwrap();
        assert_eq!(clip16.sample_rate, 44100);
        assert_eq!(clip16.frame_count(), 3);
        assert!((clip16.samples[0] - 0.5).abs() < 0.001);
        assert!((clip16.samples[1] + 0.5).abs() < 0.001);
        assert_eq!(clip16.loop_start_frames, Some(1));
        assert_eq!(clip16.loop_length_frames, Some(2));

        // 24-bit mono
        let mut data24 = Vec::new();
        // +0x400000 = +0.5 in 24-bit signed PCM
        data24.extend_from_slice(&[0x00, 0x00, 0x40]);
        data24.extend_from_slice(&[0x00, 0x00, 0xC0]);
        let wav24 = build_pcm_wav(22050, 1, 24, false, &data24, None);
        let clip24 = decode_audio(&wav24).unwrap();
        assert_eq!(clip24.frame_count(), 2);
        assert!((clip24.samples[0] - 0.5).abs() < 0.001);
        assert!((clip24.samples[2] + 0.5).abs() < 0.001);

        // 32-bit float stereo
        let mut data32f = Vec::new();
        for s in [0.25f32, -0.75f32, 0.5f32, -0.5f32] {
            data32f.extend_from_slice(&s.to_le_bytes());
        }
        let wav32f = build_pcm_wav(48000, 2, 32, true, &data32f, None);
        let clip32f = decode_audio(&wav32f).unwrap();
        assert_eq!(clip32f.sample_rate, 48000);
        assert_eq!(clip32f.frame_count(), 2);
        assert!((clip32f.samples[0] - 0.25).abs() < 1e-6);
        assert!((clip32f.samples[1] + 0.75).abs() < 1e-6);

        // 32-bit integer mono
        let mut data32i = Vec::new();
        data32i.extend_from_slice(&(i32::MAX / 2).to_le_bytes());
        let wav32i = build_pcm_wav(48000, 1, 32, false, &data32i, None);
        let clip32i = decode_audio(&wav32i).unwrap();
        assert_eq!(clip32i.frame_count(), 1);
        assert!((clip32i.samples[0] - 0.5).abs() < 0.001);
    }

    #[test]
    fn midi_magic_detection_and_null_synth() {
        let smf = b"MThd\x00\x00\x00\x06\x00\x01\x00\x02\x01\xE0MTrk\x00\x00\x00\x04\x00\xFF\x2F\x00";
        assert!(is_midi(smf));
        assert_eq!(detect_audio_format(smf), Some(AudioFormat::Midi));
        assert!(matches!(
            decode_audio(smf),
            Err(MediaError::MidiRequiresSynth)
        ));

        let hdr = parse_midi_header(smf).unwrap();
        assert_eq!(
            hdr,
            MidiHeader {
                format: 1,
                track_count: 2,
                division: 480,
            }
        );

        let mut synth = NullMidiSynth::new();
        assert!(!synth.is_playing());
        synth.load_smf(smf, true).unwrap();
        assert!(synth.is_playing());
        assert_eq!(synth.loaded_header(), Some(hdr));
        let mut buf = [1.0f32; 8];
        synth.render_interleaved_f32(44100, &mut buf);
        assert_eq!(buf, [0.0f32; 8]);
        synth.stop();
        assert!(!synth.is_playing());
    }

    #[test]
    fn frame_limit_and_invalid_audio_rejected() {
        let wav = build_pcm_wav(8000, 1, 16, false, &[0u8; 20], None);
        let err = decode_audio_with_limits(
            &wav,
            None,
            AudioDecodeLimits {
                max_input_bytes: 1024,
                max_frames: 4,
            },
        )
        .unwrap_err();
        assert!(matches!(err, MediaError::AudioFrameLimitExceeded { .. }));
        assert!(decode_audio(b"garbage bytes").is_err());
        assert!(decode_audio(b"").is_err());
    }

    /// Construct a 100%-original minimal valid SoundFont2 (`.sf2`) with a looped 440 Hz sine wave.
    fn build_synthetic_sf2() -> Vec<u8> {
        fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len() + 1);
            out.extend_from_slice(id);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
            if !body.len().is_multiple_of(2) {
                out.push(0);
            }
            out
        }
        fn list(kind: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
            let mut body = kind.to_vec();
            for c in children {
                body.extend_from_slice(c);
            }
            chunk(b"LIST", &body)
        }
        fn fixed_name(s: &str) -> [u8; 20] {
            let mut buf = [0u8; 20];
            let n = s.len().min(19);
            buf[..n].copy_from_slice(&s.as_bytes()[..n]);
            buf
        }

        // INFO list
        let ifil = chunk(b"ifil", &[2, 0, 1, 0]);
        let isng = chunk(b"isng", b"EMU8000\0");
        let inam = chunk(b"INAM", b"TestSine\0\0");
        let info = list(b"INFO", &[ifil, isng, inam]);

        // sdta list: 1024-sample 440 Hz sine at 22050 Hz
        let mut smpl_bytes = Vec::with_capacity(1024 * 2);
        for i in 0..1024u32 {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 22050.0;
            let val = (phase.sin() * 24000.0).round() as i16;
            smpl_bytes.extend_from_slice(&val.to_le_bytes());
        }
        let sdta = list(b"sdta", &[chunk(b"smpl", &smpl_bytes)]);

        // pdta list
        let mut phdr = Vec::new();
        // Preset 0 (Bank 0, Program 0)
        phdr.extend_from_slice(&fixed_name("TestPiano"));
        phdr.extend_from_slice(&0u16.to_le_bytes()); // preset
        phdr.extend_from_slice(&0u16.to_le_bytes()); // bank
        phdr.extend_from_slice(&0u16.to_le_bytes()); // bag index
        phdr.extend_from_slice(&[0u8; 12]);
        // Terminal EOP
        phdr.extend_from_slice(&fixed_name("EOP"));
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&0u16.to_le_bytes());
        phdr.extend_from_slice(&1u16.to_le_bytes());
        phdr.extend_from_slice(&[0u8; 12]);

        let mut pbag = Vec::new();
        pbag.extend_from_slice(&0u16.to_le_bytes());
        pbag.extend_from_slice(&0u16.to_le_bytes());
        pbag.extend_from_slice(&1u16.to_le_bytes());
        pbag.extend_from_slice(&0u16.to_le_bytes());

        let pmod = vec![0u8; 10];

        let mut pgen = Vec::new();
        pgen.extend_from_slice(&41u16.to_le_bytes()); // instrument = 0
        pgen.extend_from_slice(&0u16.to_le_bytes());
        pgen.extend_from_slice(&0u32.to_le_bytes()); // terminal

        let mut inst = Vec::new();
        inst.extend_from_slice(&fixed_name("SineInst"));
        inst.extend_from_slice(&0u16.to_le_bytes());
        inst.extend_from_slice(&fixed_name("EOI"));
        inst.extend_from_slice(&1u16.to_le_bytes());

        let mut ibag = Vec::new();
        ibag.extend_from_slice(&0u16.to_le_bytes());
        ibag.extend_from_slice(&0u16.to_le_bytes());
        ibag.extend_from_slice(&2u16.to_le_bytes());
        ibag.extend_from_slice(&0u16.to_le_bytes());

        let imod = vec![0u8; 10];

        let mut igen = Vec::new();
        igen.extend_from_slice(&54u16.to_le_bytes()); // sampleModes = 1 (continuous loop)
        igen.extend_from_slice(&1u16.to_le_bytes());
        igen.extend_from_slice(&53u16.to_le_bytes()); // sampleID = 0
        igen.extend_from_slice(&0u16.to_le_bytes());
        igen.extend_from_slice(&0u32.to_le_bytes()); // terminal

        let mut shdr = Vec::new();
        shdr.extend_from_slice(&fixed_name("Sine440"));
        shdr.extend_from_slice(&0u32.to_le_bytes()); // start
        shdr.extend_from_slice(&1000u32.to_le_bytes()); // end
        shdr.extend_from_slice(&0u32.to_le_bytes()); // startLoop
        shdr.extend_from_slice(&500u32.to_le_bytes()); // endLoop
        shdr.extend_from_slice(&22050u32.to_le_bytes()); // sampleRate
        shdr.push(69); // originalPitch = A4 (440 Hz)
        shdr.push(0); // pitchCorrection
        shdr.extend_from_slice(&0u16.to_le_bytes()); // sampleLink
        shdr.extend_from_slice(&1u16.to_le_bytes()); // sampleType = monoSample
        // Terminal EOS
        shdr.extend_from_slice(&fixed_name("EOS"));
        shdr.extend_from_slice(&[0u8; 26]);

        let pdta = list(
            b"pdta",
            &[
                chunk(b"phdr", &phdr),
                chunk(b"pbag", &pbag),
                chunk(b"pmod", &pmod),
                chunk(b"pgen", &pgen),
                chunk(b"inst", &inst),
                chunk(b"ibag", &ibag),
                chunk(b"imod", &imod),
                chunk(b"igen", &igen),
                chunk(b"shdr", &shdr),
            ],
        );

        let mut sfbk = b"sfbk".to_vec();
        sfbk.extend_from_slice(&info);
        sfbk.extend_from_slice(&sdta);
        sfbk.extend_from_slice(&pdta);
        chunk(b"RIFF", &sfbk)
    }

    fn build_synthetic_smf() -> Vec<u8> {
        let mut track = Vec::new();
        // Delta 0: Program change ch 0 -> preset 0
        track.extend_from_slice(&[0x00, 0xC0, 0x00]);
        // Delta 0: Note On ch 0, A4 (69), velocity 100
        track.extend_from_slice(&[0x00, 0x90, 69, 100]);
        // Delta 240 (0x81 0x70): Note Off ch 0, A4 (69)
        track.extend_from_slice(&[0x81, 0x70, 0x80, 69, 0]);
        // Delta 0: End of Track
        track.extend_from_slice(&[0x00, 0xFF, 0x2F, 0x00]);

        let mut smf = Vec::new();
        smf.extend_from_slice(b"MThd");
        smf.extend_from_slice(&6u32.to_be_bytes());
        smf.extend_from_slice(&0u16.to_be_bytes()); // format 0
        smf.extend_from_slice(&1u16.to_be_bytes()); // 1 track
        smf.extend_from_slice(&480u16.to_be_bytes()); // 480 TPQN
        smf.extend_from_slice(b"MTrk");
        smf.extend_from_slice(&(track.len() as u32).to_be_bytes());
        smf.extend_from_slice(&track);
        smf
    }

    #[test]
    fn rustysynth_midi_synthesizes_pcm_and_falls_back_without_sf2() {
        let sf2 = build_synthetic_sf2();
        let smf = build_synthetic_smf();

        // Fallback to NullMidiSynth when no SF2 is supplied.
        let mut fallback = RustySynthMidi::from_optional_sf2(None, 44100).unwrap();
        fallback.load_smf(&smf, true).unwrap();
        assert!(fallback.is_playing());
        let mut silent = [1.0f32; 64];
        fallback.render_interleaved_f32(44100, &mut silent);
        assert!(silent.iter().all(|&s| s == 0.0));

        // Real SoundFont2 synthesis renders non-silent stereo PCM.
        let mut synth = RustySynthMidi::from_sf2_bytes(&sf2, 44100).unwrap();
        synth.load_smf(&smf, true).unwrap();
        assert!(synth.is_playing());
        let mut pcm = vec![0.0f32; 2048 * 2];
        synth.render_interleaved_f32(44100, &mut pcm);
        let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(peak > 0.05, "expected synthesized MIDI audio, got peak {peak}");

        // Pan hard left silences right channel.
        synth.set_pan(-255);
        synth.render_interleaved_f32(44100, &mut pcm);
        let right_peak = pcm
            .as_chunks::<2>().0.iter()
            .fold(0.0f32, |acc, f| acc.max(f[1].abs()));
        assert!(right_peak < 1e-6);

        // Pause outputs silence without dropping active playback state.
        synth.set_paused(true);
        synth.render_interleaved_f32(44100, &mut pcm);
        assert!(pcm.iter().all(|&s| s == 0.0));
        assert!(synth.is_playing());

        // Stop halts playback.
        synth.stop();
        assert!(!synth.is_playing());

        // Invalid SF2 is rejected cleanly.
        assert!(SoundFontBank::from_sf2_bytes(b"not an sf2").is_err());
    }
}
