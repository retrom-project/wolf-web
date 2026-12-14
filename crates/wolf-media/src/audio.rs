//! Pure-Rust audio decoding (OGG Vorbis & Ogg Opus with `LOOPSTART`/`LOOPLENGTH`,
//! FLAC with Vorbis comments, MP4/M4A carrying AAC-LC/ALAC/MP3/Opus, raw ADTS AAC,
//! MP3, WAV PCM & ADPCM) plus Standard MIDI File (`MThd`) detection and the
//! [`MidiSynth`] backend hook.

use std::borrow::Cow;
use std::io::{self, Cursor};
use std::sync::{Arc, OnceLock};

use rusty_opus::multistream::{ChannelLayout as OpusChannelLayout, OpusMSDecoder};
use rustysynth::{
    MidiFile, MidiFileLoopType, MidiFileSequencer, SoundFont, Synthesizer, SynthesizerSettings,
};
use symphonia::core::audio::{
    AudioBuffer, AudioBufferRef, Channels, SampleBuffer, Signal, SignalSpec,
};
use symphonia::core::codecs::{
    CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CodecDescriptor, CodecParameters, CodecRegistry, Decoder,
    DecoderOptions, FinalizeResult,
};
use symphonia::core::errors::{
    Error as SymphoniaError, Result as SymphoniaResult, decode_error, unsupported_error,
};
use symphonia::core::formats::{FormatOptions, FormatReader, Packet, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{Metadata, MetadataOptions, MetadataRevision, Value};
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;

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
    /// Ogg Vorbis (`.ogg`, `.oga`).
    OggVorbis,
    /// Ogg Opus (`.opus`, or `.ogg`/`.oga` carrying an `OpusHead` stream).
    OggOpus,
    /// Native FLAC (`fLaC`) or Ogg-encapsulated FLAC (`.flac`, `.oga`).
    Flac,
    /// ISO Base Media File Format audio container (`.m4a`, `.mp4`, carrying AAC-LC, ALAC, MP3, or Opus).
    Mp4,
    /// Raw ADTS AAC elementary stream (`.aac`).
    Aac,
    /// MPEG Layer III (`.mp3`), optionally preceded by an ID3v2 tag.
    Mp3,
    /// RIFF WAVE (`.wav`, PCM 8/16/24/32-bit, IEEE float, IMA/MS ADPCM).
    Wav,
    /// Standard MIDI File (`.mid`, `.midi`, `MThd`).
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

/// Resolve `(loop_start, loop_end)` within `0..=total_frames` with `loop_start < loop_end`.
pub(crate) fn resolve_loop_bounds(
    total_frames: usize,
    loop_start_frames: Option<u64>,
    loop_length_frames: Option<u64>,
) -> (usize, usize) {
    let (s, e) =
        resolve_loop_bounds_u64(total_frames as u64, loop_start_frames, loop_length_frames);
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

/// Return `true` if `bytes` matches any audio container or stream signature supported by `wolf-media`.
#[inline]
pub fn is_supported_audio(bytes: &[u8]) -> bool {
    detect_audio_format(bytes).is_some()
}

/// Return `true` if file extension `ext` (case-insensitive, optional leading `.`) is supported by `wolf-media`.
pub fn is_supported_audio_extension(ext: &str) -> bool {
    normalize_audio_extension_hint(ext).is_some()
}

/// Normalize a filename or bare extension into a canonical lowercase audio extension hint
/// (`"ogg"`, `"oga"`, `"opus"`, `"flac"`, `"m4a"`, `"mp4"`, `"aac"`, `"mp3"`, `"wav"`, `"mid"`).
pub fn normalize_audio_extension_hint(path_or_ext: &str) -> Option<&'static str> {
    let base = path_or_ext
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path_or_ext);
    let ext = match base.rsplit_once('.') {
        Some((_, suffix)) => suffix,
        None => base,
    }
    .trim();
    if ext.eq_ignore_ascii_case("ogg") {
        Some("ogg")
    } else if ext.eq_ignore_ascii_case("oga") {
        Some("oga")
    } else if ext.eq_ignore_ascii_case("opus") {
        Some("opus")
    } else if ext.eq_ignore_ascii_case("flac") {
        Some("flac")
    } else if ext.eq_ignore_ascii_case("m4a") {
        Some("m4a")
    } else if ext.eq_ignore_ascii_case("mp4") {
        Some("mp4")
    } else if ext.eq_ignore_ascii_case("aac") {
        Some("aac")
    } else if ext.eq_ignore_ascii_case("mp3") {
        Some("mp3")
    } else if ext.eq_ignore_ascii_case("wav") {
        Some("wav")
    } else if ext.eq_ignore_ascii_case("mid") || ext.eq_ignore_ascii_case("midi") {
        Some("mid")
    } else {
        None
    }
}

/// Detect audio format from leading binary signatures.
pub fn detect_audio_format(bytes: &[u8]) -> Option<AudioFormat> {
    if is_midi(bytes) {
        return Some(AudioFormat::Midi);
    }
    if bytes.starts_with(b"fLaC") {
        return Some(AudioFormat::Flac);
    }
    if bytes.starts_with(b"OggS") {
        return Some(detect_ogg_codec_format(bytes));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(AudioFormat::Wav);
    }
    if is_isomp4_audio_container(bytes) {
        return Some(AudioFormat::Mp4);
    }
    if bytes.starts_with(b"ID3") {
        if let Some(payload) = skip_id3v2_tag(bytes) {
            if payload.starts_with(b"fLaC") {
                return Some(AudioFormat::Flac);
            }
            if has_adts_aac_sync(payload) {
                return Some(AudioFormat::Aac);
            }
        }
        return Some(AudioFormat::Mp3);
    }
    if has_adts_aac_sync(bytes) {
        return Some(AudioFormat::Aac);
    }
    if has_mpeg_audio_sync(bytes) {
        return Some(AudioFormat::Mp3);
    }
    None
}

/// Inspect the first Ogg BOS page packet signature to distinguish Opus, FLAC, and Vorbis.
fn detect_ogg_codec_format(bytes: &[u8]) -> AudioFormat {
    if let Some(first_packet) = first_ogg_page_payload(bytes) {
        if first_packet.starts_with(b"OpusHead") {
            return AudioFormat::OggOpus;
        }
        if first_packet.starts_with(b"\x7fFLAC") {
            return AudioFormat::Flac;
        }
    }
    AudioFormat::OggVorbis
}

/// Return the payload bytes of the first Ogg page (slice starting right after the segment table).
fn first_ogg_page_payload(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 27 || &bytes[..4] != b"OggS" || bytes[4] != 0 {
        return None;
    }
    let page_segments = usize::from(bytes[26]);
    let header_len = 27 + page_segments;
    if bytes.len() < header_len {
        return None;
    }
    let body_len: usize = bytes[27..header_len].iter().map(|&b| usize::from(b)).sum();
    let body_end = header_len.checked_add(body_len)?.min(bytes.len());
    Some(&bytes[header_len..body_end])
}

fn is_isomp4_audio_container(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    // ISO BMFF box size is either 0 (to EOF), 1 (64-bit extended), or >= 16 bytes for `ftyp`.
    if box_size != 0 && box_size != 1 && box_size < 16 {
        return false;
    }
    let major_brand = &bytes[8..12];
    if !major_brand.iter().all(|&b| (0x20..=0x7E).contains(&b)) {
        return false;
    }
    // Exclude image-only ISO BMFF brands (AVIF / HEIF / HEIC).
    !matches!(
        major_brand,
        b"avif" | b"avis" | b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
    )
}

fn skip_id3v2_tag(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 10 || &bytes[..3] != b"ID3" {
        return None;
    }
    if bytes[3] == 0xFF || bytes[4] == 0xFF {
        return None;
    }
    let size_bytes = &bytes[6..10];
    if size_bytes.iter().any(|&b| (b & 0x80) != 0) {
        return None;
    }
    let tag_size = (usize::from(size_bytes[0]) << 21)
        | (usize::from(size_bytes[1]) << 14)
        | (usize::from(size_bytes[2]) << 7)
        | usize::from(size_bytes[3]);
    let footer_len = if (bytes[5] & 0x10) != 0 { 10 } else { 0 };
    let payload_offset = 10usize.checked_add(tag_size)?.checked_add(footer_len)?;
    bytes.get(payload_offset..)
}

fn has_adts_aac_sync(bytes: &[u8]) -> bool {
    if bytes.len() < 7 {
        return false;
    }
    let b0 = bytes[0];
    let b1 = bytes[1];
    let b2 = bytes[2];
    let b3 = bytes[3];
    let b4 = bytes[4];
    let b5 = bytes[5];
    // 12-bit sync word 0xFFF, layer bits == 00 (mutually exclusive with MP3 layer != 00).
    if b0 != 0xFF || (b1 & 0xF6) != 0xF0 {
        return false;
    }
    let sample_rate_idx = (b2 >> 2) & 0x0F;
    if sample_rate_idx > 12 {
        return false;
    }
    let header_len = if (b1 & 0x01) != 0 { 7 } else { 9 };
    let frame_len = (usize::from(b3 & 0x03) << 11) | (usize::from(b4) << 3) | usize::from(b5 >> 5);
    frame_len >= header_len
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

/// Convert a frame count and sample rate to whole milliseconds (clamped to `u32::MAX`).
#[inline]
fn frames_to_duration_ms(frames: u64, sample_rate: u32) -> u32 {
    let ms = u128::from(frames)
        .saturating_mul(1000)
        .checked_div(u128::from(sample_rate))
        .unwrap_or(0);
    ms.min(u128::from(u32::MAX)) as u32
}

/// Compute audio duration in whole milliseconds for any supported non-MIDI format.
///
/// Uses exact container metadata when available (WAV, FLAC, OGG Vorbis, Ogg Opus, MP4/M4A)
/// after validating the first decodable audio packet, and falls back to bounded packet counting
/// for headerless or VBR elementary streams (MP3, raw ADTS AAC, or FLAC with unknown sample count).
pub fn audio_duration_ms(bytes: &[u8], hint_ext: Option<&str>) -> Result<u32, MediaError> {
    let mut stream = AudioStream::open(Arc::from(bytes), hint_ext, AudioDecodeLimits::default())?;
    if stream.has_exact_header_duration()
        && let Some(total_frames) = stream.total_frames_hint()
    {
        return Ok(frames_to_duration_ms(total_frames, stream.sample_rate()));
    }
    while stream.decode_next_packet()? {
        let drop_to = stream.window_end_frame();
        stream.discard_before(drop_to);
        stream.compact_window();
    }
    let total_frames = stream
        .known_total_frames()
        .unwrap_or_else(|| stream.window_end_frame());
    Ok(frames_to_duration_ms(total_frames, stream.sample_rate()))
}

/// Maximum number of decoded samples per channel in a single RFC 6716 Opus packet (120 ms @ 48 kHz).
const OPUS_MAX_FRAME_SAMPLES: usize = 5_760;
/// Opus always decodes internally at 48,000 Hz per RFC 6716 / RFC 7845.
const OPUS_SAMPLE_RATE: u32 = 48_000;

/// Parsed RFC 7845 `OpusHead` (or ISO BMFF `dOps`) identification header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusHead {
    /// Encapsulation version (`1..=15` for Ogg Opus, `0` for MP4 `dOps`).
    pub version: u8,
    /// Output channel count (`1..=8`).
    pub channels: u8,
    /// Leading 48 kHz samples to discard at stream start (`pre-skip`).
    pub pre_skip: u16,
    /// Original input sample rate recorded by the encoder (informational; Opus outputs 48 kHz).
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB (`gain_linear = 10^(output_gain / (20 * 256))`).
    pub output_gain: i16,
    /// Channel mapping family (`0` = RTP mono/stereo, `1` = Vorbis 1..8ch, `255` = discrete).
    pub mapping_family: u8,
    /// Total number of Opus substreams.
    pub stream_count: u8,
    /// Number of coupled stereo substreams.
    pub coupled_count: u8,
    /// Per-output-channel mapping table (length == `channels`).
    pub channel_mapping: Vec<u8>,
}

/// Parse an RFC 7845 `OpusHead` packet (or ISO BMFF `dOps` payload prefixed with `OpusHead`).
pub fn parse_opus_head(bytes: &[u8]) -> Result<OpusHead, MediaError> {
    if bytes.len() < 19 || &bytes[..8] != b"OpusHead" {
        return Err(MediaError::AudioDecode(
            "invalid or truncated OpusHead".into(),
        ));
    }
    let version = bytes[8];
    let big_endian = if version == 0 {
        true
    } else if version <= 15 {
        false
    } else {
        return Err(MediaError::AudioDecode(format!(
            "unsupported OpusHead version {version}"
        )));
    };
    let channels = bytes[9];
    if channels == 0 || channels > 8 {
        return Err(MediaError::AudioDecode(format!(
            "unsupported Opus channel count {channels}"
        )));
    }
    let (pre_skip, input_sample_rate, output_gain) = if big_endian {
        (
            u16::from_be_bytes([bytes[10], bytes[11]]),
            u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            i16::from_be_bytes([bytes[16], bytes[17]]),
        )
    } else {
        (
            u16::from_le_bytes([bytes[10], bytes[11]]),
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            i16::from_le_bytes([bytes[16], bytes[17]]),
        )
    };
    let mapping_family = bytes[18];
    let (stream_count, coupled_count, channel_mapping) = if mapping_family == 0 {
        if channels > 2 {
            return Err(MediaError::AudioDecode(format!(
                "Opus mapping family 0 only allows 1 or 2 channels, got {channels}"
            )));
        }
        let coupled = u8::from(channels == 2);
        let map = if channels == 2 { vec![0, 1] } else { vec![0] };
        (1u8, coupled, map)
    } else {
        let needed = 21 + usize::from(channels);
        if bytes.len() < needed {
            return Err(MediaError::AudioDecode(
                "truncated OpusHead channel mapping table".into(),
            ));
        }
        let stream_count = bytes[19];
        let coupled_count = bytes[20];
        if stream_count == 0 || coupled_count > stream_count {
            return Err(MediaError::AudioDecode(
                "invalid OpusHead multistream counts".into(),
            ));
        }
        (stream_count, coupled_count, bytes[21..needed].to_vec())
    };
    Ok(OpusHead {
        version,
        channels,
        pre_skip,
        input_sample_rate,
        output_gain,
        mapping_family,
        stream_count,
        coupled_count,
        channel_mapping,
    })
}

#[derive(Debug, Clone, Copy)]
struct OpusTrimInfo {
    /// Raw granule timestamp corresponding to playback frame 0 (`start_ts + pre_skip`).
    start_granule: u64,
    /// Exclusive raw granule timestamp of the final playback frame (last Ogg page `absgp`), if known.
    end_granule: Option<u64>,
}

/// Compute unreflected Ogg CRC-32 (polynomial `0x04C11DB7`) over an Ogg page with its CRC field zeroed.
fn ogg_page_crc32(page: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut tbl = [0u32; 256];
        for (i, slot) in tbl.iter_mut().enumerate() {
            let mut r = (i as u32) << 24;
            for _ in 0..8 {
                if (r & 0x8000_0000) != 0 {
                    r = (r << 1) ^ 0x04C1_1DB7;
                } else {
                    r <<= 1;
                }
            }
            *slot = r;
        }
        tbl
    });
    let mut crc = 0u32;
    for (idx, &byte) in page.iter().enumerate() {
        let b = if (22..26).contains(&idx) { 0 } else { byte };
        crc = (crc << 8) ^ table[(((crc >> 24) as u8) ^ b) as usize];
    }
    crc
}

/// Extract the final valid Ogg page's granule position for the Opus BOS serial number.
///
/// Scans at most the trailing 65 KiB (the RFC 3533 maximum Ogg page size is 65,307 bytes)
/// using CRC-32 verification, falling back to a full page walk for multi-stream tails.
fn parse_ogg_opus_end_granule(bytes: &[u8]) -> Option<u64> {
    let first_payload = first_ogg_page_payload(bytes)?;
    if !first_payload.starts_with(b"OpusHead") {
        return None;
    }
    let bos_serial = u32::from_le_bytes(bytes[14..18].try_into().ok()?);

    // Fast O(1) backward scan over the trailing 65,536 bytes.
    let scan_start = bytes.len().saturating_sub(65_536);
    let mut best_granule: Option<u64> = None;
    let mut pos = bytes.len().saturating_sub(27);
    loop {
        if pos + 27 <= bytes.len() && &bytes[pos..pos + 4] == b"OggS" && bytes[pos + 4] == 0 {
            let serial = u32::from_le_bytes(bytes[pos + 14..pos + 18].try_into().ok()?);
            if serial == bos_serial {
                let n_segs = usize::from(bytes[pos + 26]);
                let header_len = 27 + n_segs;
                if pos + header_len <= bytes.len() {
                    let body_len: usize = bytes[pos + 27..pos + header_len]
                        .iter()
                        .map(|&b| usize::from(b))
                        .sum();
                    if let Some(page_end) = pos
                        .checked_add(header_len)
                        .and_then(|v| v.checked_add(body_len))
                        && page_end <= bytes.len()
                    {
                        let stored_crc =
                            u32::from_le_bytes(bytes[pos + 22..pos + 26].try_into().ok()?);
                        if ogg_page_crc32(&bytes[pos..page_end]) == stored_crc {
                            let granule =
                                u64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().ok()?);
                            if granule != u64::MAX && granule > 0 {
                                let is_eos = (bytes[pos + 5] & 0x04) != 0;
                                if is_eos {
                                    return Some(granule);
                                }
                                best_granule =
                                    Some(best_granule.map_or(granule, |g| g.max(granule)));
                            }
                        }
                    }
                }
            }
        }
        if pos <= scan_start {
            break;
        }
        pos -= 1;
    }
    if best_granule.is_some() {
        return best_granule;
    }

    // Fallback sequential Ogg page walk when the stream has large trailing non-Opus pages.
    let mut offset = 0usize;
    let mut last_granule: Option<u64> = None;
    while offset + 27 <= bytes.len() {
        if &bytes[offset..offset + 4] != b"OggS" || bytes[offset + 4] != 0 {
            break;
        }
        let n_segs = usize::from(bytes[offset + 26]);
        let header_len = 27 + n_segs;
        if offset + header_len > bytes.len() {
            break;
        }
        let body_len: usize = bytes[offset + 27..offset + header_len]
            .iter()
            .map(|&b| usize::from(b))
            .sum();
        let Some(next) = offset
            .checked_add(header_len)
            .and_then(|v| v.checked_add(body_len))
        else {
            break;
        };
        if next > bytes.len() {
            break;
        }
        let serial = u32::from_le_bytes(bytes[offset + 14..offset + 18].try_into().ok()?);
        if serial == bos_serial {
            let granule = u64::from_le_bytes(bytes[offset + 6..offset + 14].try_into().ok()?);
            if granule != u64::MAX && granule > 0 {
                last_granule = Some(granule);
            }
        }
        offset = next;
    }
    last_granule
}

fn opus_channels_mask(count: u8) -> Option<Channels> {
    match count {
        1 => Some(Channels::FRONT_LEFT),
        2 => Some(Channels::FRONT_LEFT | Channels::FRONT_RIGHT),
        3 => Some(Channels::FRONT_LEFT | Channels::FRONT_CENTRE | Channels::FRONT_RIGHT),
        4 => Some(
            Channels::FRONT_LEFT
                | Channels::FRONT_RIGHT
                | Channels::REAR_LEFT
                | Channels::REAR_RIGHT,
        ),
        5 => Some(
            Channels::FRONT_LEFT
                | Channels::FRONT_CENTRE
                | Channels::FRONT_RIGHT
                | Channels::REAR_LEFT
                | Channels::REAR_RIGHT,
        ),
        6 => Some(
            Channels::FRONT_LEFT
                | Channels::FRONT_CENTRE
                | Channels::FRONT_RIGHT
                | Channels::REAR_LEFT
                | Channels::REAR_RIGHT
                | Channels::LFE1,
        ),
        7 => Some(
            Channels::FRONT_LEFT
                | Channels::FRONT_CENTRE
                | Channels::FRONT_RIGHT
                | Channels::SIDE_LEFT
                | Channels::SIDE_RIGHT
                | Channels::REAR_CENTRE
                | Channels::LFE1,
        ),
        8 => Some(
            Channels::FRONT_LEFT
                | Channels::FRONT_CENTRE
                | Channels::FRONT_RIGHT
                | Channels::SIDE_LEFT
                | Channels::SIDE_RIGHT
                | Channels::REAR_LEFT
                | Channels::REAR_RIGHT
                | Channels::LFE1,
        ),
        _ => None,
    }
}

/// Map Symphonia canonical channel bit-order to RFC 7845 / Vorbis channel order.
fn opus_vorbis_channel_order(channels: u8, mapping_family: u8) -> &'static [usize] {
    if mapping_family != 1 {
        return match channels {
            1 => &[0],
            2 => &[0, 1],
            3 => &[0, 1, 2],
            4 => &[0, 1, 2, 3],
            5 => &[0, 1, 2, 3, 4],
            6 => &[0, 1, 2, 3, 4, 5],
            7 => &[0, 1, 2, 3, 4, 5, 6],
            _ => &[0, 1, 2, 3, 4, 5, 6, 7],
        };
    }
    match channels {
        1 => &[0],
        2 => &[0, 1],
        // Vorbis: FL, FC, FR -> Symphonia: FL, FR, FC
        3 => &[0, 2, 1],
        // Vorbis: FL, FR, RL, RR
        4 => &[0, 1, 2, 3],
        // Vorbis: FL, FC, FR, RL, RR -> Symphonia: FL, FR, FC, RL, RR
        5 => &[0, 2, 1, 3, 4],
        // Vorbis: FL, FC, FR, RL, RR, LFE -> Symphonia: FL, FR, FC, LFE, RL, RR
        6 => &[0, 2, 1, 5, 3, 4],
        // Vorbis: FL, FC, FR, SL, SR, RC, LFE -> Symphonia: FL, FR, FC, LFE, RC, SL, SR
        7 => &[0, 2, 1, 6, 5, 3, 4],
        // Vorbis: FL, FC, FR, SL, SR, RL, RR, LFE -> Symphonia: FL, FR, FC, LFE, RL, RR, SL, SR
        _ => &[0, 2, 1, 7, 5, 6, 3, 4],
    }
}

enum OpusBackend {
    Single(Box<rusty_opus::OpusDecoder>),
    Multistream(Box<OpusMSDecoder>),
}

impl OpusBackend {
    fn from_head(head: &OpusHead) -> SymphoniaResult<Self> {
        if head.mapping_family == 0 && head.stream_count == 1 {
            let dec =
                rusty_opus::OpusDecoder::new(OPUS_SAMPLE_RATE as i32, usize::from(head.channels))
                    .map_err(|_| SymphoniaError::DecodeError("opus: decoder init failed"))?;
            Ok(Self::Single(Box::new(dec)))
        } else {
            let layout = OpusChannelLayout::new(
                usize::from(head.channels),
                usize::from(head.stream_count),
                usize::from(head.coupled_count),
                head.channel_mapping.clone(),
            )
            .map_err(|_| SymphoniaError::DecodeError("opus: invalid channel mapping layout"))?;
            let dec =
                OpusMSDecoder::with_layout(OPUS_SAMPLE_RATE as i32, layout).map_err(|_| {
                    SymphoniaError::DecodeError("opus: multistream decoder init failed")
                })?;
            Ok(Self::Multistream(Box::new(dec)))
        }
    }
}

/// Pure-Rust, WASM-compatible Symphonia [`Decoder`] for Opus (`CODEC_TYPE_OPUS`) backed by `rusty-opus`.
struct PureRustOpusDecoder {
    params: CodecParameters,
    head: OpusHead,
    channels: usize,
    channel_order: &'static [usize],
    output_gain_scale: f32,
    backend: OpusBackend,
    interleaved: Vec<f32>,
    buf: AudioBuffer<f32>,
}

impl Decoder for PureRustOpusDecoder {
    fn try_new(params: &CodecParameters, _options: &DecoderOptions) -> SymphoniaResult<Self> {
        if params.codec != CODEC_TYPE_OPUS {
            return unsupported_error("opus: unexpected codec type");
        }

        let head = if let Some(extra) = params.extra_data.as_deref() {
            parse_opus_head(extra)
                .map_err(|_| SymphoniaError::DecodeError("opus: invalid OpusHead header"))?
        } else {
            let channels = params.channels.map_or(2, Channels::count).clamp(1, 2) as u8;
            OpusHead {
                version: 1,
                channels,
                pre_skip: params.delay.unwrap_or(0).min(u32::from(u16::MAX)) as u16,
                input_sample_rate: OPUS_SAMPLE_RATE,
                output_gain: 0,
                mapping_family: 0,
                stream_count: 1,
                coupled_count: u8::from(channels == 2),
                channel_mapping: if channels == 2 { vec![0, 1] } else { vec![0] },
            }
        };

        let Some(channels_mask) = opus_channels_mask(head.channels) else {
            return unsupported_error("opus: unsupported channel count");
        };
        let channel_order = opus_vorbis_channel_order(head.channels, head.mapping_family);
        let output_gain_scale = if head.output_gain == 0 {
            1.0
        } else {
            10.0_f32.powf(f32::from(head.output_gain) / (20.0 * 256.0))
        };
        let backend = OpusBackend::from_head(&head)?;

        let mut updated_params = params.clone();
        updated_params
            .with_sample_rate(OPUS_SAMPLE_RATE)
            .with_channels(channels_mask);
        if updated_params.time_base.is_none() {
            updated_params.with_time_base(TimeBase::new(1, OPUS_SAMPLE_RATE));
        }

        let channels = usize::from(head.channels);
        let spec = SignalSpec::new(OPUS_SAMPLE_RATE, channels_mask);
        let buf = AudioBuffer::<f32>::new(OPUS_MAX_FRAME_SAMPLES as u64, spec);

        Ok(Self {
            params: updated_params,
            head,
            channels,
            channel_order,
            output_gain_scale,
            backend,
            interleaved: vec![0.0f32; OPUS_MAX_FRAME_SAMPLES * channels],
            buf,
        })
    }

    fn supported_codecs() -> &'static [CodecDescriptor] {
        const DESCRIPTORS: &[CodecDescriptor] = &[CodecDescriptor {
            codec: CODEC_TYPE_OPUS,
            short_name: "opus",
            long_name: "Opus (pure-Rust rusty-opus)",
            inst_func: |params, opt| Ok(Box::new(PureRustOpusDecoder::try_new(params, opt)?)),
        }];
        DESCRIPTORS
    }

    fn reset(&mut self) {
        if let Ok(fresh) = OpusBackend::from_head(&self.head) {
            self.backend = fresh;
        }
        self.buf.clear();
    }

    fn codec_params(&self) -> &CodecParameters {
        &self.params
    }

    fn decode(&mut self, packet: &Packet) -> SymphoniaResult<AudioBufferRef<'_>> {
        self.buf.clear();
        let data = packet.buf();
        if data.is_empty() {
            return Ok(AudioBufferRef::F32(Cow::Borrowed(&self.buf)));
        }

        let decoded_frames = match &mut self.backend {
            OpusBackend::Single(dec) => dec
                .decode(data, OPUS_MAX_FRAME_SAMPLES, &mut self.interleaved)
                .map_err(|_| SymphoniaError::DecodeError("opus: packet decode failed"))?,
            OpusBackend::Multistream(dec) => dec
                .decode(data, OPUS_MAX_FRAME_SAMPLES, &mut self.interleaved)
                .map_err(|_| {
                    SymphoniaError::DecodeError("opus: multistream packet decode failed")
                })?,
        };

        if decoded_frames > OPUS_MAX_FRAME_SAMPLES {
            return decode_error("opus: decoded frame exceeds maximum packet size");
        }

        let gain = self.output_gain_scale;
        self.buf.render_reserved(Some(decoded_frames));
        for (dst_ch, &src_ch) in self.channel_order.iter().enumerate() {
            let plane = self.buf.chan_mut(dst_ch);
            for (i, sample) in plane.iter_mut().enumerate().take(decoded_frames) {
                let raw = self.interleaved[i * self.channels + src_ch];
                *sample = if (gain - 1.0).abs() > f32::EPSILON {
                    (raw * gain).clamp(-1.0, 1.0)
                } else {
                    raw
                };
            }
        }
        if packet.trim_start() > 0 || packet.trim_end() > 0 {
            self.buf
                .trim(packet.trim_start() as usize, packet.trim_end() as usize);
        }

        Ok(AudioBufferRef::F32(Cow::Borrowed(&self.buf)))
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> AudioBufferRef<'_> {
        AudioBufferRef::F32(Cow::Borrowed(&self.buf))
    }
}

fn codec_registry() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_all::<PureRustOpusDecoder>();
        registry
    })
}

/// Decode an OGG Vorbis, Ogg Opus, FLAC, M4A/MP4 (AAC/ALAC/MP3/Opus), ADTS AAC, MP3, or WAV
/// audio buffer into interleaved stereo `f32` PCM.
///
/// Parses Vorbis / FLAC / `OpusTags` / MP4 `LOOPSTART` / `LOOPLENGTH` (and `LOOPEND` fallback)
/// comments as well as RIFF WAV `smpl` loop markers when present. Returns
/// [`MediaError::MidiRequiresSynth`] for Standard MIDI Files (`MThd`).
pub fn decode_audio(bytes: &[u8]) -> Result<AudioClip, MediaError> {
    decode_audio_with_limits(bytes, None, AudioDecodeLimits::default())
}

/// Decode an audio buffer with an optional file extension hint (e.g. `"ogg"`, `"opus"`, `"flac"`,
/// `"m4a"`, `"mp4"`, `"aac"`, `"mp3"`, `"wav"`).
pub fn decode_audio_with_hint(
    bytes: &[u8],
    hint_ext: Option<&str>,
) -> Result<AudioClip, MediaError> {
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
    opus_trim: Option<OpusTrimInfo>,
}

fn build_hint(bytes: &[u8], hint_ext: Option<&str>, detected: Option<AudioFormat>) -> Hint {
    let mut hint = Hint::new();
    // Prefer unambiguous binary container magic so misnamed assets still probe cleanly.
    let magic_ext = match detected {
        Some(AudioFormat::OggVorbis) => Some("ogg"),
        Some(AudioFormat::OggOpus) => Some("opus"),
        Some(AudioFormat::Flac) => {
            if bytes.starts_with(b"OggS") {
                Some("ogg")
            } else {
                Some("flac")
            }
        }
        Some(AudioFormat::Mp4) => Some("mp4"),
        Some(AudioFormat::Aac) => Some("aac"),
        Some(AudioFormat::Mp3) => Some("mp3"),
        Some(AudioFormat::Wav) => Some("wav"),
        Some(AudioFormat::Midi) | None => None,
    };
    if let Some(ext) = magic_ext {
        hint.with_extension(ext);
    } else if let Some(ext) = hint_ext {
        let trimmed = ext.trim().trim_start_matches('.');
        if !trimmed.is_empty() {
            hint.with_extension(&trimmed.to_ascii_lowercase());
        }
    }
    hint
}

fn probe_arc_stream(
    data: Arc<[u8]>,
    hint_ext: Option<&str>,
    detected: Option<AudioFormat>,
) -> Result<ProbedStream, MediaError> {
    let hint = build_hint(&data, hint_ext, detected);
    let ogg_opus_end = if detected == Some(AudioFormat::OggOpus) {
        parse_ogg_opus_end_granule(&data)
    } else {
        None
    };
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

    let codecs = codec_registry();
    let mut selected: Option<(u32, CodecParameters, Box<dyn Decoder>)> = None;
    let mut last_err: Option<SymphoniaError> = None;

    // Prefer `default_track()` when decodable, otherwise fall back to the first decodable
    // audio track (handles `.mp4` files whose track 0 is non-audio cover art or video).
    if let Some(track) = probed.format.default_track()
        && track.codec_params.codec != CODEC_TYPE_NULL
    {
        match codecs.make(&track.codec_params, &DecoderOptions::default()) {
            Ok(decoder) => {
                selected = Some((track.id, track.codec_params.clone(), decoder));
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    if selected.is_none() {
        let default_id = probed.format.default_track().map(|t| t.id);
        for track in probed.format.tracks() {
            if Some(track.id) == default_id || track.codec_params.codec == CODEC_TYPE_NULL {
                continue;
            }
            match codecs.make(&track.codec_params, &DecoderOptions::default()) {
                Ok(decoder) => {
                    selected = Some((track.id, track.codec_params.clone(), decoder));
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
    }

    let (track_id, codec_params, decoder) = match selected {
        Some(triple) => triple,
        None => {
            return Err(match last_err {
                Some(err) => MediaError::AudioDecode(err.to_string()),
                None => MediaError::AudioDecode("no decodable audio track found".into()),
            });
        }
    };

    let opus_trim = if codec_params.codec == CODEC_TYPE_OPUS {
        let pre_skip = codec_params
            .extra_data
            .as_deref()
            .and_then(|extra| parse_opus_head(extra).ok())
            .map(|h| u64::from(h.pre_skip))
            .unwrap_or_else(|| u64::from(codec_params.delay.unwrap_or(0)));
        Some(OpusTrimInfo {
            start_granule: codec_params.start_ts.saturating_add(pre_skip),
            end_granule: ogg_opus_end,
        })
    } else {
        None
    };

    Ok(ProbedStream {
        format: probed.format,
        decoder,
        track_id,
        codec_params,
        loop_tags,
        opus_trim,
    })
}

fn trim_opus_interleaved(
    interleaved: &[f32],
    channels: usize,
    frames: usize,
    pkt_ts: u64,
    opus_trim: Option<OpusTrimInfo>,
) -> (&[f32], usize, usize, bool) {
    let Some(trim) = opus_trim else {
        return (interleaved, 0, frames, false);
    };
    let frames_u64 = frames as u64;
    let trim_front = trim.start_granule.saturating_sub(pkt_ts).min(frames_u64) as usize;
    let remaining_after_front = frames.saturating_sub(trim_front);
    let raw_end = pkt_ts.saturating_add(frames_u64);
    let (trim_back, reached_end) = match trim.end_granule {
        Some(end) if raw_end >= end => {
            let excess = raw_end
                .saturating_sub(end)
                .min(remaining_after_front as u64) as usize;
            (excess, true)
        }
        _ => (0, false),
    };
    let effective = remaining_after_front.saturating_sub(trim_back);
    let start_sample = trim_front * channels;
    let end_sample = (trim_front + effective) * channels;
    let slice = interleaved.get(start_sample..end_sample).unwrap_or(&[]);
    (slice, trim_front, effective, reached_end)
}

fn compute_total_frames_hint(
    codec_params: &CodecParameters,
    sample_rate: u32,
    opus_trim: Option<OpusTrimInfo>,
) -> Option<u64> {
    if let Some(trim) = opus_trim
        && let Some(end) = trim.end_granule
    {
        return Some(end.saturating_sub(trim.start_granule));
    }
    let n_frames = codec_params.n_frames?;
    if n_frames == 0 {
        return None;
    }
    if let Some(tb) = codec_params.time_base {
        if tb.numer == 1 && tb.denom == sample_rate {
            return Some(n_frames);
        }
        if tb.denom > 0 {
            let scaled = u128::from(n_frames)
                .saturating_mul(u128::from(tb.numer))
                .saturating_mul(u128::from(sample_rate))
                / u128::from(tb.denom);
            return u64::try_from(scaled).ok().filter(|&v| v > 0);
        }
    }
    Some(n_frames)
}

fn copy_decoded_interleaved<'a>(
    decoded: AudioBufferRef<'_>,
    sample_buf: &'a mut Option<SampleBuffer<f32>>,
) -> Result<(&'a [f32], usize, usize, u32), MediaError> {
    let spec = *decoded.spec();
    let channels = spec.channels.count();
    if channels == 0 {
        return Err(MediaError::AudioDecode(
            "audio packet has 0 channels".into(),
        ));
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

/// Streaming chunked stereo `f32` audio decoder backed by `symphonia` (+ pure-Rust `rusty-opus`).
///
/// Retains only the compressed audio payload (`Arc<[u8]>`) and a small sliding PCM
/// window (~64 KiB) instead of expanding multi-minute OGG/Opus/FLAC/M4A/MP3/WAV tracks
/// into full-track PCM, while supporting sample-accurate primed seeking and loop-point wrapping.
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
    ts_matches_frames: bool,
    opus_trim: Option<OpusTrimInfo>,
    opus_raw_cursor: u64,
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
    /// Open a streaming decoder over shared compressed audio bytes (OGG Vorbis, Ogg Opus,
    /// FLAC, M4A/MP4, ADTS AAC, MP3, or WAV).
    ///
    /// Decodes only the first non-empty packet to validate sample rate and extract
    /// Vorbis / FLAC / `OpusTags` / MP4 `LOOPSTART`/`LOOPLENGTH`/`LOOPEND` comments and
    /// WAV `smpl` markers.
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
        let opus_trim = probed.opus_trim;
        let mut opus_raw_cursor = probed.codec_params.start_ts;
        let mut sample_rate = probed.codec_params.sample_rate;
        let mut sample_buf: Option<SampleBuffer<f32>> = None;
        let mut window: Vec<f32> = Vec::with_capacity(STREAM_WINDOW_COMPACT_FRAMES * 4);
        let mut ts_origin: Option<u64> = opus_trim.map(|t| t.start_granule);
        let mut eof_reached = false;
        let mut known_total_frames: Option<u64> = None;

        // Decode only until the first non-empty audio packet so sample rate & OGG/Opus comment
        // metadata headers are guaranteed to be observed without decoding the whole file.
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
                Err(err) => return Err(MediaError::AudioDecode(err.to_string())),
            };
            scan_metadata(probed.format.metadata(), &mut probed.loop_tags);
            if packet.track_id() != probed.track_id {
                continue;
            }
            let pkt_ts = packet.ts();
            let decoded = match probed.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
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
            let pkt_raw_start = opus_raw_cursor;
            opus_raw_cursor = opus_raw_cursor.saturating_add(frames as u64);
            let (trimmed, _trim_front, effective_frames, reached_end) =
                trim_opus_interleaved(interleaved, channels, frames, pkt_raw_start, opus_trim);
            if effective_frames == 0 {
                if reached_end {
                    eof_reached = true;
                    break;
                }
                continue;
            }
            if effective_frames > limits.max_frames {
                return Err(MediaError::AudioFrameLimitExceeded {
                    frames: effective_frames,
                    limit: limits.max_frames,
                });
            }
            if ts_origin.is_none() {
                ts_origin = Some(pkt_ts);
            }
            append_interleaved_stereo(&mut window, trimmed, channels, 0);
            if reached_end {
                eof_reached = true;
                known_total_frames = Some(effective_frames as u64);
            }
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

        let total_frames_hint = compute_total_frames_hint(&probed.codec_params, rate, opus_trim);
        let ts_matches_frames = probed
            .codec_params
            .time_base
            .is_none_or(|tb| tb.numer == 1 && tb.denom == rate);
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
            known_total_frames,
            ts_origin: ts_origin.unwrap_or(0),
            ts_matches_frames,
            opus_trim,
            opus_raw_cursor,
            sample_buf,
            window,
            window_start_frame: 0,
            window_head_frames: 0,
            eof_reached,
            first_frame,
            watched_loop_start: None,
            cached_loop_start: None,
        })
    }

    /// Return `true` when `total_frames_hint` comes from an exact container sample count
    /// (rather than a bitrate estimate as in raw MP3/ADTS elementary streams).
    #[inline]
    fn has_exact_header_duration(&self) -> bool {
        matches!(
            self.detected,
            Some(
                AudioFormat::Wav
                    | AudioFormat::Flac
                    | AudioFormat::OggVorbis
                    | AudioFormat::OggOpus
                    | AudioFormat::Mp4
            )
        )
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
        let advance =
            (keep_from_frame - self.window_start_frame).min(self.window_frames() as u64) as usize;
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
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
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
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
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
            let pkt_raw_start = self.opus_raw_cursor;
            self.opus_raw_cursor = self.opus_raw_cursor.saturating_add(frames as u64);
            let (trimmed, _trim_front, effective_frames, reached_end) =
                trim_opus_interleaved(interleaved, channels, frames, pkt_raw_start, self.opus_trim);
            if effective_frames == 0 {
                if reached_end {
                    self.eof_reached = true;
                    if self.known_total_frames.is_none() {
                        self.known_total_frames = Some(self.window_end_frame());
                    }
                    return Ok(false);
                }
                continue;
            }

            let next_end = cur_end.saturating_add(effective_frames as u64);
            if next_end > self.limits.max_frames as u64 {
                let allowed = (self.limits.max_frames as u64).saturating_sub(cur_end) as usize;
                if allowed > 0 {
                    append_interleaved_stereo(
                        &mut self.window,
                        &trimmed[..allowed * channels],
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

            append_interleaved_stereo(&mut self.window, trimmed, channels, 0);
            self.maybe_capture_watched_loop_start();
            if reached_end {
                self.eof_reached = true;
                if self.known_total_frames.is_none() {
                    self.known_total_frames = Some(self.window_end_frame());
                }
            }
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
        self.opus_raw_cursor = probed.codec_params.start_ts;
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

        if !self.ts_matches_frames {
            return self.linear_seek_from_start(target_frame);
        }

        // Prime Vorbis/AAC/Opus MDCT overlap-add & MP3 bit reservoir/synthesis filterbank by seeking
        // STREAM_SEEK_PRIMING_FRAMES earlier and discarding pre-roll frames up to target_frame.
        let seek_ts = self
            .ts_origin
            .saturating_add(target_frame)
            .saturating_sub(STREAM_SEEK_PRIMING_FRAMES);
        if self.opus_trim.is_some() && seek_ts <= self.ts_origin {
            return self.linear_seek_from_start(target_frame);
        }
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
        let mut running_raw: Option<u64> = None;
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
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
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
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
            let pkt_raw_start = running_raw.unwrap_or(pkt_ts);
            let pkt_raw_end = pkt_raw_start.saturating_add(frames as u64);
            running_raw = Some(pkt_raw_end);
            let (trimmed, trim_front, effective_frames, reached_end) =
                trim_opus_interleaved(interleaved, channels, frames, pkt_raw_start, self.opus_trim);
            if effective_frames == 0 {
                if reached_end {
                    if self.known_total_frames.is_none() {
                        return self.linear_seek_from_start(target_frame);
                    }
                    self.window.clear();
                    self.window_start_frame = target_frame;
                    self.window_head_frames = 0;
                    self.eof_reached = true;
                    return Ok(());
                }
                continue;
            }

            let raw_start = pkt_raw_start
                .saturating_add(trim_front as u64)
                .saturating_sub(self.ts_origin);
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
            let pkt_end = pkt_start.saturating_add(effective_frames as u64);
            running_frame = Some(pkt_end);

            if pkt_end <= target_frame {
                if reached_end {
                    if self.known_total_frames.is_none() {
                        return self.linear_seek_from_start(target_frame);
                    }
                    self.window.clear();
                    self.window_start_frame = target_frame;
                    self.window_head_frames = 0;
                    self.eof_reached = true;
                    return Ok(());
                }
                continue;
            }

            let skip_frames = (target_frame - pkt_start) as usize;
            self.opus_raw_cursor = pkt_raw_end;
            self.window_start_frame = target_frame;
            append_interleaved_stereo(&mut self.window, trimmed, channels, skip_frames);
            self.maybe_capture_watched_loop_start();
            if reached_end {
                self.eof_reached = true;
                if self.known_total_frames.is_none() {
                    self.known_total_frames = Some(self.window_end_frame());
                }
            }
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
    let opus_trim = probed.opus_trim;
    let mut opus_raw_cursor = probed.codec_params.start_ts;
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

        // OGG Vorbis / Ogg Opus comment header packets are delivered via format metadata revisions.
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
        let pkt_raw_start = opus_raw_cursor;
        opus_raw_cursor = opus_raw_cursor.saturating_add(frames_in_packet as u64);
        let (trimmed, _trim_front, effective_frames, reached_end) = trim_opus_interleaved(
            interleaved,
            channels,
            frames_in_packet,
            pkt_raw_start,
            opus_trim,
        );
        if effective_frames == 0 {
            if reached_end {
                break;
            }
            continue;
        }

        let total_frames = (stereo_samples.len() / 2)
            .checked_add(effective_frames)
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

        append_interleaved_stereo(&mut stereo_samples, trimmed, channels, 0);
        if reached_end {
            break;
        }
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
        let raw_key = tag.key.trim();
        // Handle plain Vorbis/FLAC/OpusTags keys (`LOOPSTART`) as well as qualified
        // MP4/iTunes freeform (`com.apple.iTunes:LOOPSTART`) and ID3v2 `TXXX:LOOPSTART`.
        let key = raw_key.rsplit(':').next().unwrap_or(raw_key).trim();
        if key.eq_ignore_ascii_case("LOOPSTART") || key.eq_ignore_ascii_case("LOOP_START") {
            if let Some(v) = parse_tag_u64(&tag.value) {
                out.loop_start = Some(v);
            }
        } else if key.eq_ignore_ascii_case("LOOPLENGTH") || key.eq_ignore_ascii_case("LOOP_LENGTH")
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
        let length = tags
            .loop_length
            .or_else(|| match (tags.loop_start, tags.loop_end) {
                (Some(start), Some(end)) if end > start => Some(end - start),
                _ => None,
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
        let smf =
            b"MThd\x00\x00\x00\x06\x00\x01\x00\x02\x01\xE0MTrk\x00\x00\x00\x04\x00\xFF\x2F\x00";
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
        assert!(
            peak > 0.05,
            "expected synthesized MIDI audio, got peak {peak}"
        );

        // Pan hard left silences right channel.
        synth.set_pan(-255);
        synth.render_interleaved_f32(44100, &mut pcm);
        let right_peak = pcm
            .as_chunks::<2>()
            .0
            .iter()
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

    fn flac_crc8(data: &[u8]) -> u8 {
        let mut crc = 0u8;
        for &b in data {
            crc ^= b;
            for _ in 0..8 {
                if (crc & 0x80) != 0 {
                    crc = (crc << 1) ^ 0x07;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn flac_crc16(data: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &b in data {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                if (crc & 0x8000) != 0 {
                    crc = (crc << 1) ^ 0x8005;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn push_flac_utf8_u32(out: &mut Vec<u8>, value: u32) {
        if value < 0x80 {
            out.push(value as u8);
        } else if value < 0x800 {
            out.push(0xC0 | ((value >> 6) as u8));
            out.push(0x80 | ((value & 0x3F) as u8));
        } else {
            out.push(0xE0 | ((value >> 12) as u8));
            out.push(0x80 | (((value >> 6) & 0x3F) as u8));
            out.push(0x80 | ((value & 0x3F) as u8));
        }
    }

    /// Programmatically synthesize a valid RFC 9639 native FLAC (`fLaC`) stream with
    /// 16-bit verbatim PCM subframes and optional `VORBIS_COMMENT` metadata tags.
    fn build_programmatic_flac(
        sample_rate: u32,
        channels: u8,
        total_frames: usize,
        block_size: usize,
        comments: &[(&str, &str)],
    ) -> Vec<u8> {
        assert!((1..=2).contains(&channels));
        assert!((16..=65_535).contains(&block_size));
        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");

        // STREAMINFO metadata block (type 0, 34 bytes).
        let has_comments = !comments.is_empty();
        let streaminfo_header: u8 = if has_comments { 0x00 } else { 0x80 };
        out.push(streaminfo_header);
        out.extend_from_slice(&[0x00, 0x00, 0x22]); // length = 34
        let min_bs = (total_frames.min(block_size)) as u16;
        let max_bs = block_size as u16;
        out.extend_from_slice(&min_bs.to_be_bytes());
        out.extend_from_slice(&max_bs.to_be_bytes());
        out.extend_from_slice(&[0u8; 6]); // min/max frame size unknown
        let packed: u64 = (u64::from(sample_rate & 0xF_FFFF) << 44)
            | (u64::from((channels - 1) & 0x07) << 41)
            | (u64::from(16u8 - 1) << 36)
            | (total_frames as u64 & 0x0F_FFFF_FFFF);
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0u8; 16]); // unset MD5

        if has_comments {
            let vendor = b"wolf-media-test";
            let mut body = Vec::new();
            body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            body.extend_from_slice(vendor);
            body.extend_from_slice(&(comments.len() as u32).to_le_bytes());
            for &(k, v) in comments {
                let entry = format!("{k}={v}");
                body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
                body.extend_from_slice(entry.as_bytes());
            }
            let len = body.len() as u32;
            out.push(0x80 | 0x04); // is_last = true, type = VORBIS_COMMENT (4)
            out.push(((len >> 16) & 0xFF) as u8);
            out.push(((len >> 8) & 0xFF) as u8);
            out.push((len & 0xFF) as u8);
            out.extend_from_slice(&body);
        }

        let mut offset = 0usize;
        let mut frame_idx = 0u32;
        while offset < total_frames {
            let n = (total_frames - offset).min(block_size);
            let frame_start = out.len();
            // Fixed-blocksize sync (0xFFF8)
            out.push(0xFF);
            out.push(0xF8);
            // Blocksize = explicit 16-bit (0b0111), sample rate = from STREAMINFO (0b0000)
            out.push(0x70);
            // Independent channels ((channels - 1) << 4) | 16-bit bps (0b100 << 1)
            out.push(((channels - 1) << 4) | (0b100 << 1));
            push_flac_utf8_u32(&mut out, frame_idx);
            out.extend_from_slice(&((n - 1) as u16).to_be_bytes());
            let crc8 = flac_crc8(&out[frame_start..]);
            out.push(crc8);

            for ch in 0..channels {
                // VERBATIM subframe header: 0 (pad) | 000001 (verbatim) | 0 (no wasted bits)
                out.push(0x02);
                let freq = if ch == 0 { 440.0 } else { 660.0 };
                for i in 0..n {
                    let t = (offset + i) as f32 / sample_rate as f32;
                    let sample =
                        ((2.0 * std::f32::consts::PI * freq * t).sin() * 20_000.0).round() as i16;
                    out.extend_from_slice(&sample.to_be_bytes());
                }
            }
            let crc16 = flac_crc16(&out[frame_start..]);
            out.extend_from_slice(&crc16.to_be_bytes());

            offset += n;
            frame_idx += 1;
        }
        out
    }

    fn peak_amp(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()))
    }

    fn assert_stream_matches_clip_in_mixer(
        encoded: Arc<[u8]>,
        hint_ext: Option<&str>,
        clip: Arc<AudioClip>,
        mixer_rate: u32,
        params: crate::mixer::PlayParams,
        total_output_frames: usize,
        tolerance: f32,
    ) {
        let mut clip_mixer = crate::mixer::SoftwareMixer::new(mixer_rate).unwrap();
        let mut stream_mixer = crate::mixer::SoftwareMixer::new(mixer_rate).unwrap();
        clip_mixer.play(clip, params).unwrap();
        let stream = AudioStream::open(encoded, hint_ext, AudioDecodeLimits::default())
            .expect("open stream");
        stream_mixer.play_stream(stream, params).unwrap();

        let mut rendered = 0usize;
        let mut clip_buf = vec![0.0f32; 256 * 2];
        let mut stream_buf = vec![0.0f32; 256 * 2];
        while rendered < total_output_frames {
            let n = (total_output_frames - rendered).min(256);
            clip_mixer.render_interleaved_f32(&mut clip_buf[..n * 2]);
            stream_mixer.render_interleaved_f32(&mut stream_buf[..n * 2]);
            for i in 0..n * 2 {
                let diff = (clip_buf[i] - stream_buf[i]).abs();
                assert!(
                    diff <= tolerance,
                    "mixer mismatch at frame {} ch {}: clip={} stream={} diff={}",
                    rendered + i / 2,
                    i % 2,
                    clip_buf[i],
                    stream_buf[i],
                    diff
                );
            }
            rendered += n;
        }
    }

    // 100%-original synthetic mathematical 440/880 Hz sine waves generated specifically for tests.
    const SYNTHETIC_OGG_FLAC_LOOPED: &[u8] = &[
        0x4F, 0x67, 0x67, 0x53, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x69,
        0x2B, 0x6C, 0x1C, 0x00, 0x00, 0x00, 0x00, 0xF4, 0xE0, 0x1B, 0x4C, 0x01, 0x33, 0x7F, 0x46,
        0x4C, 0x41, 0x43, 0x01, 0x00, 0x00, 0x01, 0x66, 0x4C, 0x61, 0x43, 0x00, 0x00, 0x00, 0x22,
        0x09, 0x00, 0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x15, 0x05, 0x62, 0x20, 0xF0, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x69, 0x2B, 0x6C, 0x1C, 0x01, 0x00, 0x00, 0x00, 0x16, 0x71, 0x19, 0x4C,
        0x01, 0x56, 0x84, 0x00, 0x00, 0x52, 0x0C, 0x00, 0x00, 0x00, 0x4C, 0x61, 0x76, 0x66, 0x36,
        0x31, 0x2E, 0x37, 0x2E, 0x31, 0x30, 0x33, 0x03, 0x00, 0x00, 0x00, 0x1A, 0x00, 0x00, 0x00,
        0x65, 0x6E, 0x63, 0x6F, 0x64, 0x65, 0x72, 0x3D, 0x4C, 0x61, 0x76, 0x63, 0x36, 0x31, 0x2E,
        0x31, 0x39, 0x2E, 0x31, 0x30, 0x31, 0x20, 0x66, 0x6C, 0x61, 0x63, 0x0D, 0x00, 0x00, 0x00,
        0x4C, 0x4F, 0x4F, 0x50, 0x53, 0x54, 0x41, 0x52, 0x54, 0x3D, 0x31, 0x30, 0x30, 0x0B, 0x00,
        0x00, 0x00, 0x4C, 0x4F, 0x4F, 0x50, 0x45, 0x4E, 0x44, 0x3D, 0x36, 0x30, 0x30, 0x4F, 0x67,
        0x67, 0x53, 0x00, 0x04, 0x72, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x69, 0x2B, 0x6C,
        0x1C, 0x02, 0x00, 0x00, 0x00, 0xFF, 0xE6, 0x97, 0xE4, 0x02, 0xFF, 0x6B, 0xFF, 0xF8, 0x76,
        0x08, 0x00, 0x03, 0x71, 0x3E, 0x48, 0x00, 0x00, 0x01, 0xFF, 0x03, 0xF8, 0x05, 0xE0, 0x07,
        0xB0, 0xE6, 0x2B, 0xD0, 0xB0, 0x02, 0x3A, 0x03, 0xDA, 0xA8, 0x25, 0x30, 0x00, 0x33, 0x0A,
        0x12, 0x4C, 0x0A, 0x43, 0x21, 0x43, 0x84, 0x42, 0x86, 0x84, 0x42, 0x24, 0xB3, 0x42, 0x20,
        0x44, 0x27, 0x0A, 0x05, 0x09, 0x42, 0x50, 0x93, 0x21, 0x10, 0x08, 0x81, 0x10, 0x99, 0x32,
        0x98, 0x44, 0x25, 0x26, 0x90, 0x89, 0x25, 0x33, 0x24, 0x99, 0x30, 0xA1, 0x33, 0x02, 0x08,
        0x04, 0x40, 0xE6, 0x66, 0x87, 0x9C, 0xA1, 0x43, 0x43, 0x2C, 0x38, 0x4A, 0x18, 0x50, 0xE1,
        0x94, 0x24, 0xA0, 0x44, 0x0A, 0x50, 0xE4, 0x88, 0x11, 0x0A, 0x1A, 0x4B, 0x08, 0x93, 0x24,
        0xA4, 0x38, 0x14, 0x99, 0x99, 0x43, 0x84, 0x43, 0x86, 0x81, 0x04, 0x08, 0x85, 0x0A, 0x4B,
        0x26, 0x85, 0x02, 0x08, 0x78, 0x11, 0x0A, 0x14, 0x30, 0xC9, 0x28, 0x14, 0x93, 0x27, 0x33,
        0x40, 0x89, 0x2E, 0x74, 0x2C, 0xE6, 0x14, 0x28, 0x66, 0x61, 0x85, 0x09, 0x49, 0x85, 0x25,
        0x33, 0x40, 0xA9, 0x22, 0x14, 0xA5, 0x92, 0xC0, 0x88, 0x11, 0x0E, 0x42, 0xC2, 0x70, 0xC9,
        0x40, 0xC3, 0x90, 0xA1, 0xC2, 0x99, 0xC8, 0x85, 0x92, 0x85, 0x0F, 0x39, 0x85, 0x81, 0x10,
        0x28, 0x49, 0x30, 0x28, 0x11, 0x08, 0x44, 0x29, 0x34, 0x94, 0xBC, 0x88, 0x59, 0x9C, 0x33,
        0x29, 0x25, 0x02, 0x81, 0x40, 0xA1, 0x81, 0x60, 0x52, 0x14, 0x22, 0x18, 0x44, 0x28, 0x53,
        0xE4, 0x40, 0x88, 0x53, 0x98, 0x66, 0x42, 0x20, 0x14, 0x28, 0x1C, 0x30, 0xE4, 0x92, 0x21,
        0x43, 0x24, 0xB2, 0x9A, 0x1A, 0x64, 0xF0, 0xCC, 0xC9, 0x85, 0x09, 0x98, 0x4A, 0x14, 0x25,
        0x08, 0x81, 0x49, 0x08, 0x24, 0xD0, 0xB0, 0x88, 0x11, 0x21, 0x10, 0x88, 0x69, 0xC0, 0x82,
        0x01, 0xC0, 0x88, 0x14, 0x26, 0x49, 0xCC, 0x33, 0x39, 0x49, 0x94, 0xCC, 0x91, 0x02, 0x30,
        0x88, 0x68, 0x04, 0x48, 0x50, 0xE0, 0x68, 0x14, 0x26, 0x11, 0x03, 0x38, 0x68, 0x14, 0x39,
        0xA4, 0xCC, 0xC2, 0xCB, 0x0D, 0x24, 0xA1, 0xC2, 0x98, 0x70, 0xCC, 0x28, 0x05, 0x24, 0x22,
        0x06, 0x50, 0xF9, 0x9A, 0x11, 0x0A, 0x85, 0x25, 0x08, 0x87, 0x26, 0x64, 0x33, 0x26, 0x14,
        0x85, 0x24, 0x85, 0x33, 0x92, 0xC2, 0x21, 0x12, 0x94, 0x22, 0x04, 0x40, 0x88, 0x70, 0xA4,
        0x29, 0x86, 0x12, 0x14, 0x32, 0x61, 0xC8, 0x50, 0xB0, 0xA5, 0x08, 0x85, 0x94, 0xE7, 0x24,
        0xA0, 0x59, 0x26, 0x61, 0x81, 0x42, 0x14, 0x30, 0xC9, 0x94, 0x30, 0x80, 0xAD, 0xEE,
    ];

    const SYNTHETIC_M4A_AAC_LOOPED: &[u8] = &[
        0x00, 0x00, 0x00, 0x1C, 0x66, 0x74, 0x79, 0x70, 0x4D, 0x34, 0x41, 0x20, 0x00, 0x00, 0x02,
        0x00, 0x4D, 0x34, 0x41, 0x20, 0x69, 0x73, 0x6F, 0x6D, 0x69, 0x73, 0x6F, 0x32, 0x00, 0x00,
        0x00, 0x08, 0x66, 0x72, 0x65, 0x65, 0x00, 0x00, 0x03, 0x6D, 0x6D, 0x64, 0x61, 0x74, 0xDE,
        0x02, 0x00, 0x4C, 0x61, 0x76, 0x63, 0x36, 0x31, 0x2E, 0x31, 0x39, 0x2E, 0x31, 0x30, 0x31,
        0x00, 0x42, 0x4E, 0x1F, 0xFF, 0xFF, 0xF0, 0x9F, 0xA4, 0x24, 0x34, 0x64, 0x15, 0xE4, 0xE6,
        0xB5, 0x67, 0x5B, 0xB9, 0x25, 0xAE, 0x5A, 0x47, 0x4C, 0x9C, 0x02, 0x8C, 0xAA, 0x6A, 0x69,
        0x4B, 0xD5, 0x2D, 0x4B, 0x50, 0xFF, 0x1E, 0x97, 0x53, 0x87, 0x83, 0x97, 0xF7, 0xE0, 0x6F,
        0xAB, 0x7D, 0x59, 0x12, 0x23, 0x66, 0xCD, 0x83, 0x03, 0x50, 0x45, 0x29, 0xB3, 0x66, 0xCD,
        0xA2, 0x44, 0x8A, 0x53, 0x66, 0xCD, 0x83, 0x22, 0x44, 0x8A, 0x59, 0x4D, 0x9B, 0x37, 0x2A,
        0x24, 0x52, 0xCB, 0x2C, 0xB1, 0x45, 0x14, 0x51, 0x45, 0x14, 0xF8, 0xE3, 0x47, 0xE1, 0x5E,
        0x4E, 0x6B, 0x56, 0x75, 0xBB, 0x92, 0x5A, 0xE5, 0xA4, 0x74, 0xC8, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x0E, 0x21, 0x48, 0x6C, 0xFE, 0x7E, 0x7E, 0x7E, 0x4D, 0x59, 0x1B, 0xAA, 0xCA,
        0x71, 0x65, 0x38, 0xB2, 0x5C, 0x39, 0xFE, 0x7D, 0xB5, 0xC3, 0x67, 0x8F, 0x9F, 0xFA, 0x7E,
        0xFD, 0x71, 0xAE, 0x35, 0xF6, 0xFF, 0xC7, 0xF3, 0xE7, 0x8D, 0x71, 0xAF, 0x5F, 0xFE, 0x1F,
        0xCF, 0x9E, 0x35, 0xD6, 0x83, 0x7F, 0xAD, 0xA3, 0xA3, 0xD9, 0x18, 0xB3, 0xAC, 0x02, 0x19,
        0xE8, 0xF3, 0xA4, 0x72, 0x38, 0x2A, 0x59, 0xD8, 0xA4, 0xF5, 0x88, 0x53, 0xAC, 0xDE, 0x53,
        0x1B, 0x73, 0x80, 0xCE, 0x70, 0x18, 0x19, 0xDC, 0x26, 0x60, 0x60, 0x67, 0x70, 0x90, 0x90,
        0x60, 0x67, 0x70, 0x90, 0x9A, 0x86, 0x91, 0x28, 0x37, 0xA5, 0xD0, 0x5A, 0x9C, 0x07, 0x06,
        0xA4, 0x4E, 0x1D, 0xE7, 0x53, 0xE7, 0x2E, 0x57, 0xA5, 0x2B, 0x7A, 0x50, 0x9B, 0xD9, 0x9B,
        0x94, 0x24, 0xA9, 0x2C, 0xC1, 0xA5, 0x09, 0x09, 0x25, 0x78, 0x1A, 0x50, 0x90, 0x92, 0x66,
        0x84, 0x4B, 0xA7, 0xCE, 0x35, 0x14, 0x51, 0x41, 0xA8, 0xA2, 0x8A, 0x26, 0x87, 0x6A, 0x1D,
        0xE8, 0x77, 0xA1, 0xDE, 0x9C, 0xFF, 0x3E, 0xDA, 0xE1, 0xB3, 0xC7, 0xCF, 0xFD, 0x3F, 0x7E,
        0xB8, 0xD1, 0xBF, 0xFC, 0x7F, 0x3E, 0x78, 0xD0, 0xFF, 0xF0, 0xFE, 0x7C, 0xF1, 0xA0, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x21, 0x77, 0x8F, 0xFF, 0xFF, 0xF8, 0x13, 0x45,
        0x8D, 0x19, 0x07, 0x44, 0xF1, 0xCF, 0x7F, 0xB3, 0xF7, 0xF6, 0xF8, 0xB7, 0x96, 0x9A, 0x5C,
        0x4B, 0x91, 0xC9, 0x27, 0x9B, 0x81, 0xDF, 0x7F, 0x7F, 0x74, 0xDD, 0x9B, 0x33, 0x7E, 0xFE,
        0xF0, 0x97, 0xC7, 0xC3, 0x63, 0xDF, 0xDE, 0x11, 0xF1, 0xF0, 0xDA, 0x7D, 0xFD, 0xE1, 0x1F,
        0x1F, 0x06, 0x1E, 0xFE, 0xE4, 0x3E, 0x3E, 0x0C, 0x3D, 0xFD, 0xC8, 0x7C, 0x7C, 0x18, 0x7B,
        0x93, 0xFE, 0x3F, 0x06, 0x4C, 0xD0, 0xE3, 0x47, 0xE1, 0xD1, 0x3C, 0x73, 0xDF, 0xEC, 0xFD,
        0xFD, 0xBE, 0x2D, 0xE5, 0xA6, 0x97, 0x12, 0xE4, 0x72, 0x48, 0xB8, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x1C, 0x21, 0x17, 0x8F, 0xFF, 0xFF, 0xF8, 0x0F, 0xF2, 0x62, 0x96, 0x8C, 0x43,
        0xA2, 0x65, 0x7E, 0x7F, 0xF8, 0xE7, 0xEF, 0xFF, 0x9E, 0xAF, 0x57, 0xA9, 0x57, 0x5C, 0x7B,
        0xFB, 0x3D, 0x7D, 0x6D, 0xE1, 0x4A, 0x94, 0x32, 0x89, 0x89, 0x84, 0xB8, 0x9F, 0x39, 0xD8,
        0x54, 0x51, 0x45, 0x14, 0x51, 0x45, 0x0C, 0xA1, 0x74, 0x19, 0x66, 0x58, 0x03, 0x75, 0xC0,
        0x26, 0xE0, 0x07, 0x70, 0x50, 0x07, 0xBB, 0x0F, 0xC9, 0xFA, 0xB1, 0x74, 0xD4, 0x3D, 0x24,
        0xDF, 0xC7, 0x1A, 0x3F, 0x0E, 0x89, 0x95, 0xF9, 0xFF, 0xE3, 0x9F, 0xBF, 0xFE, 0x7A, 0xBD,
        0x5E, 0xA5, 0x5D, 0x71, 0xEF, 0xEC, 0xF5, 0xF5, 0xB7, 0x85, 0x12, 0x80, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x03, 0x80, 0x21, 0x17, 0x8F, 0xFF, 0xFF, 0xF8, 0x0F, 0xAC, 0x4B, 0x19, 0x47,
        0x46, 0x21, 0xD1, 0x0E, 0x7F, 0xFE, 0x2E, 0xFF, 0xFB, 0xCD, 0x71, 0x77, 0xC6, 0x38, 0xAA,
        0xEF, 0xDA, 0xBB, 0xF6, 0xC7, 0x99, 0x55, 0xA0, 0xED, 0x5D, 0x35, 0xB1, 0xFB, 0x9E, 0xAB,
        0x83, 0xEB, 0x93, 0x5C, 0x26, 0x4F, 0x3C, 0xF3, 0xCF, 0xCD, 0x3C, 0xF3, 0xAA, 0x79, 0xCE,
        0xA8, 0xA1, 0xA9, 0x53, 0x9E, 0x10, 0x07, 0x19, 0x03, 0x3D, 0x47, 0x20, 0x04, 0xCF, 0xE8,
        0x63, 0xF7, 0x00, 0xBB, 0xDA, 0x1F, 0x47, 0x1A, 0x3F, 0x0E, 0x88, 0x73, 0xFF, 0xF1, 0x77,
        0xFF, 0xDE, 0x6B, 0x8B, 0xBE, 0x31, 0xC5, 0x57, 0x7E, 0xD5, 0xDF, 0xB6, 0x3C, 0xC5, 0x68,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38, 0x21, 0x27, 0x8F, 0xFF, 0xFF, 0xF8, 0x13, 0x76,
        0xB4, 0x6E, 0x8D, 0x03, 0xA2, 0x3F, 0x1B, 0xFE, 0x9E, 0xBF, 0xF6, 0xAB, 0xBB, 0xCA, 0x69,
        0x71, 0x72, 0x48, 0xE2, 0x8F, 0x3A, 0x01, 0xC7, 0x1C, 0x77, 0x5A, 0xD8, 0xCE, 0x46, 0x55,
        0xF6, 0x4B, 0x1F, 0x1F, 0x8B, 0xEF, 0xFC, 0x5F, 0x98, 0xF4, 0x7D, 0x37, 0x17, 0x5B, 0x2D,
        0x03, 0x43, 0x47, 0xFC, 0x0D, 0x01, 0x68, 0x78, 0x7B, 0x76, 0x00, 0x00, 0x31, 0x68, 0x78,
        0x7B, 0x6E, 0x20, 0x01, 0x4E, 0x1E, 0x1E, 0xDB, 0x80, 0x00, 0x30, 0xE1, 0xE1, 0xED, 0xB8,
        0x00, 0x02, 0x9C, 0x3C, 0x3D, 0xC0, 0x00, 0x24, 0xB4, 0x3C, 0x3E, 0x6C, 0x71, 0xA3, 0xF0,
        0xE8, 0x8F, 0xC6, 0xFF, 0xA7, 0xAF, 0xFD, 0xAA, 0xEE, 0xF2, 0x9A, 0x5C, 0x5C, 0x92, 0x38,
        0xA1, 0xA0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x21, 0x48, 0xC6, 0xFF, 0x7E, 0x7F,
        0x00, 0x4A, 0xD9, 0x62, 0x5A, 0xCA, 0x5D, 0x56, 0x93, 0x07, 0x2A, 0xD7, 0x5C, 0x6B, 0x8E,
        0x3D, 0x7F, 0xAF, 0x12, 0x47, 0x9C, 0xF6, 0xFD, 0x2C, 0x2C, 0x73, 0xCF, 0xF4, 0x9D, 0x32,
        0xE3, 0xBB, 0x1B, 0xCA, 0xEE, 0x3F, 0x6A, 0x52, 0x4A, 0x89, 0x8A, 0x89, 0x8A, 0x89, 0xE5,
        0x0E, 0x31, 0x73, 0xB1, 0x43, 0xE5, 0x17, 0x3B, 0xD3, 0x8F, 0x97, 0xCB, 0xE9, 0xF4, 0x27,
        0x30, 0xA4, 0xBA, 0x64, 0xDD, 0x1E, 0x20, 0x7C, 0x11, 0xA4, 0x57, 0xC8, 0x22, 0x55, 0x4D,
        0xA2, 0x76, 0xA6, 0x8D, 0x1D, 0x35, 0x54, 0x68, 0xA9, 0x51, 0xE3, 0xC8, 0xED, 0x43, 0xC7,
        0x90, 0xE5, 0x5A, 0xEB, 0x8D, 0x70, 0xDF, 0xFA, 0xF1, 0x24, 0x79, 0xCF, 0x6F, 0xD2, 0xC0,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x21, 0x40, 0xDA, 0x46, 0x08, 0xC1, 0xC0, 0x00, 0x00,
        0x03, 0x91, 0x6D, 0x6F, 0x6F, 0x76, 0x00, 0x00, 0x00, 0x6C, 0x6D, 0x76, 0x68, 0x64, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xE8,
        0x00, 0x00, 0x00, 0x8C, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x02, 0x45, 0x74, 0x72,
        0x61, 0x6B, 0x00, 0x00, 0x00, 0x5C, 0x74, 0x6B, 0x68, 0x64, 0x00, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x8C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x65, 0x64, 0x74, 0x73, 0x00, 0x00, 0x00,
        0x1C, 0x65, 0x6C, 0x73, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x8C, 0x00, 0x00, 0x04, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0xBD, 0x6D,
        0x64, 0x69, 0x61, 0x00, 0x00, 0x00, 0x20, 0x6D, 0x64, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xAC, 0x44, 0x00, 0x00, 0x1C,
        0x1E, 0x55, 0xC4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2D, 0x68, 0x64, 0x6C, 0x72, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x73, 0x6F, 0x75, 0x6E, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x53, 0x6F, 0x75, 0x6E, 0x64, 0x48, 0x61, 0x6E,
        0x64, 0x6C, 0x65, 0x72, 0x00, 0x00, 0x00, 0x01, 0x68, 0x6D, 0x69, 0x6E, 0x66, 0x00, 0x00,
        0x00, 0x10, 0x73, 0x6D, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x24, 0x64, 0x69, 0x6E, 0x66, 0x00, 0x00, 0x00, 0x1C, 0x64, 0x72, 0x65, 0x66,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0C, 0x75, 0x72, 0x6C,
        0x20, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x2C, 0x73, 0x74, 0x62, 0x6C, 0x00, 0x00,
        0x00, 0x6A, 0x73, 0x74, 0x73, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x5A, 0x6D, 0x70, 0x34, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x10, 0x00, 0x00, 0x00,
        0x00, 0xAC, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x36, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00,
        0x00, 0x00, 0x03, 0x80, 0x80, 0x80, 0x25, 0x00, 0x01, 0x00, 0x04, 0x80, 0x80, 0x80, 0x17,
        0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x00, 0xBB, 0x80, 0x00, 0x00, 0xA6, 0x60, 0x05, 0x80,
        0x80, 0x80, 0x05, 0x12, 0x10, 0x56, 0xE5, 0x00, 0x06, 0x80, 0x80, 0x80, 0x01, 0x02, 0x00,
        0x00, 0x00, 0x20, 0x73, 0x74, 0x74, 0x73, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
        0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x1E, 0x00, 0x00, 0x00, 0x1C, 0x73, 0x74, 0x73, 0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x34, 0x73, 0x74, 0x73, 0x7A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x7C, 0x00, 0x00, 0x00, 0xB8, 0x00, 0x00, 0x00,
        0x65, 0x00, 0x00, 0x00, 0x6A, 0x00, 0x00, 0x00, 0x6C, 0x00, 0x00, 0x00, 0x7A, 0x00, 0x00,
        0x00, 0x75, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x14, 0x73, 0x74, 0x63, 0x6F, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x1A,
        0x73, 0x67, 0x70, 0x64, 0x01, 0x00, 0x00, 0x00, 0x72, 0x6F, 0x6C, 0x6C, 0x00, 0x00, 0x00,
        0x02, 0x00, 0x00, 0x00, 0x01, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x1C, 0x73, 0x62, 0x67, 0x70,
        0x00, 0x00, 0x00, 0x00, 0x72, 0x6F, 0x6C, 0x6C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xD8, 0x75, 0x64, 0x74, 0x61, 0x00, 0x00,
        0x00, 0xD0, 0x6D, 0x65, 0x74, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x68,
        0x64, 0x6C, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6D, 0x64, 0x69, 0x72,
        0x61, 0x70, 0x70, 0x6C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xA3, 0x69, 0x6C, 0x73, 0x74, 0x00, 0x00, 0x00, 0x4D, 0x2D, 0x2D, 0x2D, 0x2D, 0x00,
        0x00, 0x00, 0x1C, 0x6D, 0x65, 0x61, 0x6E, 0x00, 0x00, 0x00, 0x00, 0x63, 0x6F, 0x6D, 0x2E,
        0x61, 0x70, 0x70, 0x6C, 0x65, 0x2E, 0x69, 0x54, 0x75, 0x6E, 0x65, 0x73, 0x00, 0x00, 0x00,
        0x15, 0x6E, 0x61, 0x6D, 0x65, 0x00, 0x00, 0x00, 0x00, 0x4C, 0x4F, 0x4F, 0x50, 0x53, 0x54,
        0x41, 0x52, 0x54, 0x00, 0x00, 0x00, 0x14, 0x64, 0x61, 0x74, 0x61, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x31, 0x30, 0x30, 0x30, 0x00, 0x00, 0x00, 0x4E, 0x2D, 0x2D, 0x2D,
        0x2D, 0x00, 0x00, 0x00, 0x1C, 0x6D, 0x65, 0x61, 0x6E, 0x00, 0x00, 0x00, 0x00, 0x63, 0x6F,
        0x6D, 0x2E, 0x61, 0x70, 0x70, 0x6C, 0x65, 0x2E, 0x69, 0x54, 0x75, 0x6E, 0x65, 0x73, 0x00,
        0x00, 0x00, 0x16, 0x6E, 0x61, 0x6D, 0x65, 0x00, 0x00, 0x00, 0x00, 0x4C, 0x4F, 0x4F, 0x50,
        0x4C, 0x45, 0x4E, 0x47, 0x54, 0x48, 0x00, 0x00, 0x00, 0x14, 0x64, 0x61, 0x74, 0x61, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x32, 0x30, 0x30, 0x30,
    ];

    const SYNTHETIC_M4A_ALAC_MONO: &[u8] = &[
        0x00, 0x00, 0x00, 0x1C, 0x66, 0x74, 0x79, 0x70, 0x4D, 0x34, 0x41, 0x20, 0x00, 0x00, 0x02,
        0x00, 0x4D, 0x34, 0x41, 0x20, 0x69, 0x73, 0x6F, 0x6D, 0x69, 0x73, 0x6F, 0x32, 0x00, 0x00,
        0x02, 0xAA, 0x6D, 0x6F, 0x6F, 0x76, 0x00, 0x00, 0x00, 0x6C, 0x6D, 0x76, 0x68, 0x64, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xE8,
        0x00, 0x00, 0x00, 0x33, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, 0xD5, 0x74, 0x72,
        0x61, 0x6B, 0x00, 0x00, 0x00, 0x5C, 0x74, 0x6B, 0x68, 0x64, 0x00, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x65, 0x64, 0x74, 0x73, 0x00, 0x00, 0x00,
        0x1C, 0x65, 0x6C, 0x73, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x4D, 0x6D,
        0x64, 0x69, 0x61, 0x00, 0x00, 0x00, 0x20, 0x6D, 0x64, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x56, 0x22, 0x00, 0x00, 0x04,
        0x4F, 0x55, 0xC4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2D, 0x68, 0x64, 0x6C, 0x72, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x73, 0x6F, 0x75, 0x6E, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x53, 0x6F, 0x75, 0x6E, 0x64, 0x48, 0x61, 0x6E,
        0x64, 0x6C, 0x65, 0x72, 0x00, 0x00, 0x00, 0x00, 0xF8, 0x6D, 0x69, 0x6E, 0x66, 0x00, 0x00,
        0x00, 0x10, 0x73, 0x6D, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x24, 0x64, 0x69, 0x6E, 0x66, 0x00, 0x00, 0x00, 0x1C, 0x64, 0x72, 0x65, 0x66,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0C, 0x75, 0x72, 0x6C,
        0x20, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xBC, 0x73, 0x74, 0x62, 0x6C, 0x00, 0x00,
        0x00, 0x58, 0x73, 0x74, 0x73, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x48, 0x61, 0x6C, 0x61, 0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x10, 0x00, 0x00, 0x00,
        0x00, 0x56, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x61, 0x6C, 0x61, 0x63, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x10, 0x28, 0x0A, 0x0E, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x20, 0x04, 0x00, 0x05, 0x62, 0x20, 0x00, 0x00, 0x56, 0x22, 0x00, 0x00, 0x00, 0x18,
        0x73, 0x74, 0x74, 0x73, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x04, 0x4F, 0x00, 0x00, 0x00, 0x1C, 0x73, 0x74, 0x73, 0x63, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x14, 0x73, 0x74, 0x73, 0x7A, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x02, 0x37, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x14, 0x73, 0x74, 0x63,
        0x6F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x02, 0xD6, 0x00, 0x00,
        0x00, 0x61, 0x75, 0x64, 0x74, 0x61, 0x00, 0x00, 0x00, 0x59, 0x6D, 0x65, 0x74, 0x61, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x68, 0x64, 0x6C, 0x72, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x6D, 0x64, 0x69, 0x72, 0x61, 0x70, 0x70, 0x6C, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x69, 0x6C, 0x73, 0x74, 0x00,
        0x00, 0x00, 0x24, 0xA9, 0x74, 0x6F, 0x6F, 0x00, 0x00, 0x00, 0x1C, 0x64, 0x61, 0x74, 0x61,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x4C, 0x61, 0x76, 0x66, 0x36, 0x31, 0x2E,
        0x37, 0x2E, 0x31, 0x30, 0x33, 0x00, 0x00, 0x00, 0x08, 0x66, 0x72, 0x65, 0x65, 0x00, 0x00,
        0x02, 0x3F, 0x6D, 0x64, 0x61, 0x74, 0x00, 0x00, 0x10, 0x00, 0x00, 0x08, 0x9E, 0x00, 0x00,
        0x0F, 0x0C, 0x01, 0x22, 0x00, 0x5B, 0xFF, 0xE3, 0xFF, 0xAF, 0xFF, 0xC8, 0x00, 0x24, 0x0F,
        0xF8, 0x1F, 0xEF, 0xFC, 0x0F, 0xCB, 0xFA, 0xC7, 0xF2, 0x8E, 0x68, 0xE1, 0xC0, 0x10, 0x70,
        0x44, 0x2E, 0x14, 0x15, 0x19, 0x21, 0x2A, 0x3A, 0x4A, 0xEE, 0xF9, 0x86, 0x89, 0x96, 0x59,
        0x64, 0x28, 0x00, 0x83, 0xE5, 0x62, 0xA2, 0xE2, 0xA2, 0xA4, 0xC6, 0x8D, 0x16, 0x44, 0xA9,
        0xF4, 0x6B, 0xDE, 0xD0, 0x65, 0xF7, 0x7C, 0x16, 0x5E, 0x99, 0x88, 0x52, 0x44, 0x07, 0x06,
        0x1C, 0x01, 0xC1, 0x08, 0x50, 0x0A, 0x21, 0x04, 0x96, 0x72, 0x6E, 0x77, 0x0F, 0x3A, 0x78,
        0xC7, 0x9A, 0x38, 0xC3, 0x8E, 0x30, 0x28, 0x14, 0xE0, 0x73, 0x94, 0xA9, 0x95, 0xB7, 0x89,
        0x2C, 0x01, 0x1B, 0x1C, 0x00, 0x0E, 0x76, 0x9D, 0x21, 0x00, 0x04, 0x4B, 0x91, 0xB0, 0x5B,
        0xF5, 0xBF, 0x92, 0xD2, 0x95, 0xA5, 0x65, 0x39, 0x21, 0x28, 0x50, 0x40, 0x09, 0x8F, 0x41,
        0x37, 0xF3, 0x7E, 0x9C, 0x8C, 0x04, 0x04, 0x71, 0xD8, 0xB7, 0xEB, 0xAF, 0x5E, 0x65, 0x2B,
        0xB8, 0x32, 0x01, 0xF3, 0x47, 0x7B, 0x03, 0x58, 0xA8, 0x77, 0x52, 0x81, 0x83, 0xAB, 0x4E,
        0xF3, 0x5B, 0xD7, 0x5A, 0x7A, 0x7C, 0x77, 0x52, 0xA3, 0x1A, 0x74, 0x93, 0x29, 0x35, 0x93,
        0xAF, 0x9B, 0x05, 0xBE, 0x75, 0xAC, 0x46, 0xAA, 0x4C, 0x4D, 0x52, 0xC0, 0x76, 0x54, 0x69,
        0xCA, 0x06, 0x62, 0x42, 0x60, 0x02, 0xDA, 0xC5, 0x8B, 0x39, 0x9A, 0x6C, 0x77, 0x18, 0xB3,
        0xD5, 0x0E, 0xC7, 0x02, 0xAE, 0x93, 0x54, 0x38, 0xE2, 0xCF, 0x5B, 0xF5, 0x8B, 0x17, 0x5F,
        0x1C, 0x9C, 0x2A, 0x07, 0x13, 0x49, 0x31, 0x6F, 0xD6, 0x3B, 0x07, 0x6E, 0x0D, 0x05, 0x68,
        0x1B, 0x4D, 0x62, 0xC5, 0xD7, 0xAC, 0x7A, 0x71, 0xAA, 0xB6, 0xE3, 0xB6, 0xD5, 0x0B, 0x7E,
        0xB0, 0x77, 0x51, 0xC6, 0x2A, 0x4E, 0x20, 0x1A, 0xA5, 0x8B, 0x07, 0xCF, 0xAD, 0x39, 0x51,
        0xAA, 0x7C, 0x29, 0x66, 0xBA, 0xE7, 0x93, 0xD6, 0x0D, 0x95, 0x14, 0x9C, 0x34, 0xE9, 0xC5,
        0x49, 0x8D, 0x62, 0xA5, 0xBF, 0xBE, 0xBB, 0xB5, 0x69, 0x12, 0x23, 0x35, 0x66, 0x51, 0x5E,
        0x8D, 0x1C, 0x0E, 0x3B, 0x73, 0x05, 0x4D, 0x37, 0xA6, 0x91, 0x9A, 0xF3, 0x9E, 0x73, 0x10,
        0x0D, 0x8E, 0x34, 0xCA, 0x4F, 0x46, 0xD9, 0x28, 0x0A, 0xD0, 0x39, 0x91, 0xA6, 0x05, 0x6A,
        0x51, 0x5A, 0xCE, 0x6E, 0xD6, 0x0B, 0xAF, 0x5B, 0xEE, 0x88, 0x68, 0x6E, 0xA4, 0x63, 0x4D,
        0x60, 0xF4, 0x54, 0xA8, 0xE5, 0x2C, 0x4A, 0xAF, 0x40, 0xDD, 0xD2, 0x62, 0xDF, 0xAC, 0x2A,
        0xEA, 0x36, 0xA9, 0x54, 0x11, 0x4F, 0x5E, 0xF4, 0x3B, 0x1E, 0x87, 0x29, 0x35, 0x49, 0xDA,
        0x5B, 0x4D, 0x52, 0xA5, 0x8B, 0xAF, 0x5B, 0xEF, 0xA8, 0x92, 0x18, 0x74, 0xAA, 0x26, 0x2D,
        0xFA, 0xDF, 0xC9, 0x65, 0x4B, 0xCA, 0xB4, 0x62, 0x0A, 0x86, 0xA8, 0xA4, 0xE9, 0x67, 0xC5,
        0x2D, 0xE5, 0x4C, 0xA5, 0x94, 0xA7, 0x46, 0x23, 0x30, 0xA8, 0x92, 0x06, 0xA9, 0xDA, 0xC1,
        0xDB, 0x8E, 0xEA, 0x50, 0x15, 0x6A, 0x57, 0x37, 0xCE, 0xB9, 0x88, 0x05, 0x4B, 0xCA, 0xB4,
        0x80, 0x15, 0x94, 0xC8, 0x6D, 0x26, 0x15, 0x6B, 0xAF, 0x5B, 0xF5, 0x4A, 0xCA, 0x1D, 0x00,
        0x0E, 0xE5, 0xE5, 0x8B, 0x15, 0x2D, 0x8F, 0x4B, 0x16, 0x6A, 0x90, 0x14, 0x93, 0x80, 0x34,
        0xF9, 0xE6, 0xAA, 0xC2, 0x53, 0x82, 0x51, 0xC8, 0xA8, 0x58, 0xB0, 0x16, 0xFD, 0x62, 0xCB,
        0x4C, 0x55, 0x73, 0x20, 0xF4, 0x0F, 0x40, 0x38, 0x3B, 0x69, 0xA0, 0xAB, 0x00, 0x07, 0xCF,
        0x7A, 0x5B, 0xF9, 0x8A, 0x95, 0x26, 0x09, 0x00, 0xED, 0x53, 0xD5, 0x68, 0x7A, 0x1C, 0x69,
        0x52, 0x7C, 0x94, 0xB2, 0x14, 0x4C, 0x5B, 0xF5, 0xE7, 0x3A, 0x9D, 0x10, 0xC1, 0x65, 0x2B,
        0xA0, 0x8E, 0x6F, 0xBC, 0x76, 0x15, 0x75, 0x1C, 0xA5, 0x83, 0xE6, 0x80, 0x62, 0x6B, 0x7E,
        0xB6, 0x00, 0xD5, 0x0D, 0x3B, 0xE0, 0x36, 0x4D, 0xFD, 0xE3, 0x85, 0x4C, 0x25, 0x34, 0xDB,
        0x96, 0xD3, 0x0E,
    ];

    const SYNTHETIC_ADTS_AAC_MONO: &[u8] = &[
        0xFF, 0xF1, 0x50, 0x40, 0x1B, 0x5F, 0xFC, 0xDE, 0x02, 0x00, 0x4C, 0x61, 0x76, 0x63, 0x36,
        0x31, 0x2E, 0x31, 0x39, 0x2E, 0x31, 0x30, 0x31, 0x00, 0x02, 0x3C, 0xA9, 0x5B, 0x29, 0x4C,
        0x52, 0x1E, 0xAD, 0x45, 0x77, 0xAE, 0x35, 0x9D, 0x37, 0x12, 0x5E, 0xEF, 0x35, 0x52, 0xA3,
        0x28, 0xF5, 0x91, 0x22, 0x00, 0x48, 0xE0, 0x22, 0x13, 0x92, 0x20, 0x48, 0x88, 0x64, 0x86,
        0x72, 0x2A, 0x09, 0x20, 0xC4, 0xBB, 0x65, 0x60, 0xD8, 0x1C, 0x79, 0x9D, 0x27, 0x7B, 0x19,
        0x45, 0xCF, 0xB4, 0xE1, 0x4C, 0xEE, 0xA8, 0xE0, 0xD0, 0xEE, 0x93, 0x5D, 0x45, 0x33, 0xE9,
        0x3F, 0x6A, 0xC7, 0xA5, 0xCE, 0xC4, 0xAC, 0x4B, 0x75, 0x0A, 0x89, 0x1F, 0xD8, 0xBF, 0x0B,
        0xEB, 0xDD, 0x57, 0x86, 0xE0, 0x77, 0xAE, 0x07, 0x7A, 0xCE, 0x72, 0xAC, 0x6E, 0x2A, 0xE3,
        0x66, 0xD0, 0x6C, 0xD8, 0xDB, 0x16, 0x26, 0xE5, 0x65, 0xB9, 0x67, 0x3A, 0xF6, 0x27, 0x1D,
        0x8D, 0xC5, 0x3E, 0xB6, 0x7D, 0x6C, 0xFA, 0xAA, 0x35, 0xF9, 0xAB, 0xF3, 0x57, 0xE3, 0x2A,
        0x94, 0x9A, 0x5A, 0x69, 0xF5, 0xB3, 0xEA, 0xA5, 0x2A, 0x9A, 0xAE, 0xC3, 0x46, 0x1E, 0x12,
        0x63, 0xAB, 0x1D, 0x58, 0xEA, 0xC7, 0x0D, 0x18, 0x68, 0xC3, 0x44, 0x93, 0x49, 0x34, 0x8D,
        0x24, 0xD2, 0x4D, 0x24, 0xD2, 0x4D, 0x24, 0xD2, 0x4D, 0x24, 0xD2, 0x34, 0x8D, 0x24, 0xD2,
        0x4C, 0xF4, 0x3D, 0x0F, 0x36, 0x5C, 0xB9, 0x62, 0x8B, 0x8F, 0x18, 0xA2, 0x8A, 0x28, 0xA2,
        0x8A, 0x28, 0xA2, 0x8A, 0x28, 0xA2, 0x8B, 0x80, 0xFF, 0xF1, 0x50, 0x40, 0x1A, 0x5F, 0xFC,
        0x01, 0x38, 0x98, 0xDA, 0xCA, 0x5D, 0xD6, 0x53, 0xCB, 0x29, 0xD8, 0x9B, 0x29, 0xDE, 0x97,
        0x3F, 0xCF, 0xB7, 0x5C, 0x36, 0x78, 0xD5, 0xDD, 0x7F, 0xE9, 0xEB, 0xF7, 0xEB, 0x8D, 0x71,
        0xAB, 0xD5, 0xEB, 0xFF, 0xEC, 0x78, 0xFE, 0x7C, 0xF1, 0xAE, 0x35, 0x7A, 0xB9, 0xFF, 0xF6,
        0xFD, 0xFF, 0x9F, 0x3C, 0x6B, 0xAD, 0x6A, 0xF8, 0xEC, 0x37, 0xFA, 0xD9, 0x6D, 0x9E, 0x3C,
        0x79, 0x70, 0x1F, 0x64, 0xD3, 0xBB, 0x05, 0x8A, 0x5F, 0x0A, 0x9D, 0x66, 0xF2, 0x98, 0xDB,
        0x9C, 0x06, 0x73, 0x80, 0xC0, 0xCE, 0xE1, 0x33, 0x03, 0x03, 0x3B, 0x84, 0x84, 0x83, 0x03,
        0x3B, 0x84, 0x84, 0x83, 0x03, 0x03, 0x3B, 0xB8, 0x48, 0x4A, 0xC1, 0x81, 0x81, 0x9D, 0xDC,
        0x24, 0x24, 0xE0, 0x30, 0xE6, 0x5D, 0xDC, 0x24, 0xE3, 0x40, 0xCC, 0x83, 0x66, 0xF6, 0xBB,
        0x84, 0x84, 0xE4, 0xB8, 0x4D, 0x84, 0xBB, 0xFC, 0x21, 0x56, 0x1B, 0xA9, 0xF3, 0x97, 0x2B,
        0xD2, 0x95, 0xBD, 0x28, 0x4D, 0xEC, 0xCD, 0xCA, 0x12, 0x54, 0x96, 0x60, 0xD2, 0x84, 0x84,
        0x92, 0xBC, 0x0D, 0x28, 0x48, 0x49, 0x2B, 0xCE, 0x0C, 0x6E, 0x50, 0x90, 0x92, 0xA4, 0xB3,
        0x70, 0x60, 0x63, 0x61, 0x21, 0x25, 0x6F, 0x63, 0x9A, 0x29, 0x65, 0x09, 0x2B, 0x76, 0x02,
        0x08, 0x32, 0xF0, 0xE1, 0x66, 0x39, 0x78, 0x8B, 0x9A, 0x69, 0xA6, 0x5C, 0xD3, 0x4D, 0x31,
        0xC4, 0xAB, 0x6A, 0x65, 0x84, 0xA5, 0x2B, 0xC0, 0xFF, 0xF1, 0x50, 0x40, 0x0F, 0x3F, 0xFC,
        0x01, 0x40, 0xF5, 0x2C, 0xA4, 0x5A, 0x09, 0x37, 0x46, 0x41, 0xD2, 0x88, 0x74, 0x22, 0x1D,
        0x08, 0x95, 0xDF, 0xEF, 0x9F, 0x6F, 0xFC, 0x7E, 0xFE, 0x7E, 0xAF, 0xF9, 0xF4, 0xD3, 0x4B,
        0xD5, 0x4B, 0x91, 0xC1, 0x27, 0x17, 0x24, 0x75, 0x25, 0xC5, 0x80, 0x0D, 0x01, 0x63, 0x1C,
        0x47, 0x11, 0xE6, 0x17, 0x6F, 0xAA, 0xB0, 0xC6, 0x33, 0xB3, 0xB3, 0xAD, 0x4C, 0x8C, 0x9F,
        0x06, 0x19, 0xFD, 0xC0, 0xC9, 0xF0, 0x61, 0x9F, 0xDE, 0x11, 0xF1, 0xF0, 0x61, 0x9F, 0xDC,
        0x0E, 0x1F, 0x00, 0x67, 0xF7, 0x03, 0x27, 0xC0, 0x1E, 0xE4, 0x29, 0xCC, 0x05, 0xAD, 0x72,
        0xB8, 0xCB, 0xC2, 0xEA, 0xE1, 0x24, 0x82, 0x71, 0x18, 0x09, 0xA3, 0x0E, 0xA8, 0xD5, 0x8E,
        0x3B, 0x05, 0x29, 0x3B, 0xBB, 0xF7, 0x55, 0x86, 0x7C, 0xFF, 0xF1, 0x50, 0x40, 0x0D, 0x3F,
        0xFC, 0x01, 0x24, 0x55, 0x2D, 0x2C, 0x74, 0x46, 0xC5, 0x42, 0xE6, 0x73, 0xDF, 0xE7, 0xEF,
        0xED, 0xE7, 0x3D, 0xB7, 0xC3, 0x45, 0xD2, 0xD2, 0x3A, 0xD2, 0x59, 0xAA, 0xB4, 0x4C, 0x93,
        0xFC, 0x06, 0x87, 0x63, 0x03, 0x44, 0x61, 0x4E, 0x41, 0x20, 0x8F, 0x0F, 0xCD, 0xF2, 0xB9,
        0x22, 0x48, 0x23, 0xA3, 0x14, 0xA6, 0x3C, 0x73, 0xE8, 0xF9, 0x79, 0x72, 0xCB, 0x28, 0x80,
        0x5C, 0xF3, 0xCE, 0x55, 0x52, 0x8B, 0xB2, 0xCA, 0x78, 0x58, 0x07, 0xFC, 0x00, 0x0B, 0x47,
        0x87, 0x9F, 0x70, 0x00, 0x03, 0x0E, 0x1E, 0x1E, 0x7D, 0xC4, 0x00, 0x30, 0xE1, 0xE1, 0xED,
        0xB8, 0x80, 0x0E, 0xB1, 0x05, 0xE8, 0x4E, 0xE9, 0xC0, 0xFF, 0xF1, 0x50, 0x40, 0x17, 0xDF,
        0xFC, 0x01, 0x2E, 0x99, 0xB2, 0xD2, 0x74, 0x26, 0xCC, 0x31, 0xE6, 0xB2, 0x3D, 0x61, 0xEB,
        0x5E, 0xD7, 0xA6, 0xB5, 0xAB, 0xBB, 0xFF, 0xFB, 0x5D, 0x7E, 0xA3, 0x5A, 0xBD, 0x5D, 0xFF,
        0xFD, 0xEF, 0xAF, 0xC4, 0x08, 0xE8, 0x90, 0x76, 0x37, 0xA9, 0xBB, 0xE5, 0x67, 0x6E, 0x5C,
        0x00, 0x0C, 0x42, 0xC7, 0xEB, 0x9D, 0x23, 0x6A, 0x9E, 0xAB, 0xE2, 0xC1, 0x33, 0x03, 0x04,
        0xCC, 0x0C, 0x13, 0x76, 0x65, 0x83, 0x03, 0x04, 0xE5, 0x33, 0x83, 0x03, 0x04, 0x95, 0x5B,
        0x83, 0x03, 0x04, 0x84, 0xDD, 0x9A, 0x67, 0x06, 0x06, 0x06, 0x09, 0xC3, 0x25, 0xBB, 0x83,
        0x03, 0x03, 0x04, 0xD4, 0xB6, 0x67, 0x70, 0x64, 0x40, 0xD8, 0x70, 0xEC, 0x44, 0x7F, 0x3A,
        0xA1, 0x1C, 0x50, 0x24, 0xA5, 0xAB, 0x31, 0x64, 0x7A, 0x98, 0x19, 0x83, 0xD7, 0x13, 0x6E,
        0x0B, 0x42, 0xF7, 0x55, 0x34, 0xD0, 0x01, 0xDA, 0x65, 0x6A, 0xD5, 0xFC, 0xAE, 0x7F, 0x2F,
        0xE4, 0x1F, 0xCB, 0xF9, 0x07, 0xF2, 0xFE, 0x40, 0xFE, 0x5F, 0xCB, 0xF9, 0x01, 0xFC, 0xBF,
        0x97, 0xA8, 0x0F, 0xE5, 0xFC, 0xB2, 0x80, 0xFE, 0x5F, 0xCB, 0x2C, 0x43, 0x61, 0xD7, 0x60,
        0x07, 0xE3, 0x98, 0xFB, 0x85, 0x5E, 0x16, 0x19, 0x49, 0xA3, 0x23, 0x7F, 0xA8, 0x30, 0xF4,
        0xC1, 0x37, 0x6E, 0xF0, 0xFF, 0xF1, 0x50, 0x40, 0x01, 0x9F, 0xFC, 0x01, 0x18, 0x81, 0xB4,
        0x70,
    ];

    const SYNTHETIC_OGG_OPUS_LOOPED: &[u8] = &[
        0x4F, 0x67, 0x67, 0x53, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x82,
        0xBF, 0x3A, 0xE1, 0x00, 0x00, 0x00, 0x00, 0xB4, 0x8F, 0x0E, 0x87, 0x01, 0x13, 0x4F, 0x70,
        0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x01, 0x02, 0x38, 0x01, 0x80, 0xBB, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x82, 0xBF, 0x3A, 0xE1, 0x01, 0x00, 0x00, 0x00, 0xF8, 0x39, 0x62, 0x92, 0x01, 0x62,
        0x4F, 0x70, 0x75, 0x73, 0x54, 0x61, 0x67, 0x73, 0x0C, 0x00, 0x00, 0x00, 0x4C, 0x61, 0x76,
        0x66, 0x36, 0x31, 0x2E, 0x37, 0x2E, 0x31, 0x30, 0x33, 0x03, 0x00, 0x00, 0x00, 0x1D, 0x00,
        0x00, 0x00, 0x65, 0x6E, 0x63, 0x6F, 0x64, 0x65, 0x72, 0x3D, 0x4C, 0x61, 0x76, 0x63, 0x36,
        0x31, 0x2E, 0x31, 0x39, 0x2E, 0x31, 0x30, 0x31, 0x20, 0x6C, 0x69, 0x62, 0x6F, 0x70, 0x75,
        0x73, 0x0E, 0x00, 0x00, 0x00, 0x4C, 0x4F, 0x4F, 0x50, 0x53, 0x54, 0x41, 0x52, 0x54, 0x3D,
        0x32, 0x34, 0x30, 0x30, 0x0F, 0x00, 0x00, 0x00, 0x4C, 0x4F, 0x4F, 0x50, 0x4C, 0x45, 0x4E,
        0x47, 0x54, 0x48, 0x3D, 0x39, 0x36, 0x30, 0x30, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x00, 0xC0,
        0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x82, 0xBF, 0x3A, 0xE1, 0x02, 0x00, 0x00, 0x00,
        0xA7, 0x7E, 0xF9, 0x6F, 0x05, 0x54, 0x4F, 0x45, 0x45, 0x43, 0x7C, 0x87, 0xFC, 0xB4, 0xB5,
        0x63, 0x7B, 0x83, 0xF5, 0xB0, 0x00, 0x29, 0xAA, 0x30, 0x22, 0xDD, 0x42, 0x76, 0x2D, 0x8F,
        0xE6, 0xC9, 0xF6, 0x35, 0x06, 0xF0, 0xBA, 0x31, 0x27, 0xF8, 0x17, 0x8C, 0x1F, 0xFC, 0x90,
        0x4F, 0xBF, 0x80, 0x70, 0xA7, 0x47, 0x09, 0x63, 0x49, 0xE9, 0x3E, 0x91, 0x31, 0x3B, 0x97,
        0xA8, 0x29, 0x91, 0xCE, 0xD6, 0x10, 0xDD, 0x94, 0xED, 0xC2, 0xA2, 0xF0, 0x8E, 0x26, 0xC1,
        0x99, 0x88, 0xAB, 0x11, 0x9E, 0x4C, 0xE7, 0x8E, 0xD3, 0x78, 0x93, 0xD0, 0xF3, 0x46, 0x72,
        0xB4, 0x66, 0x0E, 0xD0, 0x7C, 0x87, 0xFF, 0x32, 0xBF, 0x15, 0x42, 0xD6, 0x50, 0xEF, 0xB7,
        0x3B, 0x6C, 0x26, 0x83, 0x0C, 0xD3, 0xE5, 0x80, 0x80, 0xDF, 0xCF, 0xC3, 0x01, 0x35, 0xF7,
        0xA3, 0x7E, 0x57, 0x7E, 0x15, 0x3C, 0x41, 0xD0, 0xDF, 0x74, 0x37, 0xB2, 0xFE, 0x41, 0x9B,
        0xD8, 0x24, 0x79, 0x39, 0xCA, 0xF2, 0x7F, 0x2C, 0xCA, 0x7A, 0xB5, 0x6A, 0xBB, 0xE7, 0x44,
        0xD9, 0xAA, 0x49, 0x1D, 0xBD, 0x8A, 0x66, 0xA2, 0xDB, 0x24, 0x4D, 0xA2, 0x31, 0x2D, 0x3D,
        0xE2, 0xE3, 0x3B, 0x29, 0x9D, 0x24, 0x7E, 0x45, 0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x78,
        0x65, 0xEC, 0x87, 0x05, 0x35, 0x28, 0xFF, 0xE7, 0xA2, 0x12, 0xDC, 0x03, 0x5E, 0x6B, 0x6C,
        0xB6, 0x67, 0x48, 0xB0, 0xA7, 0x64, 0x14, 0xC0, 0xBA, 0x1D, 0x4A, 0x4C, 0xDF, 0x44, 0x75,
        0xF0, 0x78, 0xDC, 0x32, 0x7B, 0x60, 0xA2, 0x99, 0xBD, 0x48, 0x89, 0x99, 0xB1, 0x4D, 0x66,
        0xE3, 0x6F, 0xFA, 0x65, 0xBF, 0x42, 0x03, 0xC5, 0x5A, 0x0B, 0xDD, 0x06, 0x3A, 0x18, 0x4F,
        0x0C, 0x9A, 0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x78, 0x65, 0xEC, 0x82, 0xD7, 0xFA, 0xF5,
        0x86, 0x59, 0x60, 0x8C, 0x0B, 0xAA, 0xFE, 0x56, 0x1D, 0xEE, 0xDE, 0x0A, 0x75, 0x2B, 0x26,
        0x75, 0xA4, 0x69, 0xAA, 0xF6, 0x4B, 0x48, 0xC1, 0x68, 0x42, 0xE4, 0x74, 0xD7, 0x30, 0x22,
        0x5A, 0x84, 0x6B, 0x67, 0x5A, 0xCF, 0xCC, 0xD4, 0xC2, 0x5D, 0x3A, 0xA6, 0x74, 0x21, 0x35,
        0x9B, 0x1D, 0x83, 0xC4, 0x09, 0xA9, 0x11, 0xA0, 0x10, 0x4D, 0x2F, 0x7C, 0x88, 0x02, 0x61,
        0xFB, 0x07, 0x76, 0x79, 0x18, 0x16, 0x97, 0xF6, 0x28, 0x80, 0x37, 0x62, 0xE1, 0x97, 0xE9,
        0x00, 0x58, 0x6D, 0x21, 0x42, 0xC0, 0x9B, 0x70, 0x9C, 0xCC, 0x86, 0x07, 0x45, 0x21, 0xA7,
        0x82, 0xD1, 0x70, 0x30, 0xB3, 0x62, 0x8E, 0xF4, 0xBA, 0xB4, 0x79, 0xE9, 0x5D, 0x3B, 0x61,
        0x35, 0x9F, 0xE1, 0xDF, 0x9A, 0x77, 0x7D, 0x08, 0x3D, 0xBE, 0xF5, 0x23, 0xF4, 0x28, 0x47,
        0x66, 0xCC, 0x9A, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x00, 0x80, 0x25, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x82, 0xBF, 0x3A, 0xE1, 0x03, 0x00, 0x00, 0x00, 0xA8, 0x8F, 0x55, 0x76, 0x05,
        0x49, 0x43, 0x41, 0x4A, 0x32, 0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x78, 0x62, 0x36, 0x1D,
        0x89, 0x8E, 0x4F, 0x01, 0x5F, 0xC0, 0xBE, 0x24, 0xC6, 0x29, 0xF7, 0xD4, 0x77, 0xBB, 0x3D,
        0x32, 0x11, 0x55, 0x9E, 0x7B, 0x43, 0x4E, 0x45, 0xB9, 0xC0, 0x55, 0xCB, 0x34, 0xE3, 0x69,
        0x12, 0x9F, 0x94, 0x7D, 0x9C, 0x0C, 0xD7, 0x06, 0x53, 0x3D, 0x48, 0xC2, 0xAA, 0x13, 0x10,
        0x56, 0x19, 0x5A, 0x4E, 0x82, 0x29, 0x58, 0x8B, 0x36, 0x94, 0x61, 0x0C, 0xBF, 0x60, 0xE2,
        0x83, 0x81, 0x2F, 0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x76, 0x79, 0x18, 0x19, 0x7E, 0xF6,
        0x75, 0xA4, 0x7C, 0xF0, 0x45, 0x3F, 0x7F, 0x3A, 0xEE, 0x47, 0x63, 0x52, 0xE8, 0x2A, 0x70,
        0x93, 0xB3, 0xBD, 0x92, 0xC6, 0x25, 0x5B, 0x29, 0x36, 0xD2, 0xF3, 0x65, 0xF1, 0xF1, 0x6D,
        0xD3, 0x77, 0x95, 0x22, 0xA5, 0xF3, 0xA1, 0xD0, 0x4D, 0xA0, 0x7A, 0x54, 0x4D, 0xD5, 0xEF,
        0x08, 0x52, 0x0C, 0x7D, 0x3B, 0x29, 0x8A, 0x73, 0x0C, 0x9F, 0x7C, 0x88, 0x02, 0x61, 0xFB,
        0x07, 0x76, 0x79, 0x18, 0x1B, 0x07, 0x37, 0x5D, 0x5C, 0x4F, 0xCE, 0xA9, 0xC4, 0x04, 0x74,
        0x06, 0xE5, 0x22, 0x75, 0x2F, 0x0B, 0x5C, 0xA9, 0x9B, 0xD6, 0x2E, 0xDB, 0x31, 0x79, 0xB4,
        0x10, 0xB9, 0x13, 0x95, 0x6D, 0x77, 0xDD, 0x7A, 0x8A, 0x44, 0x47, 0xE6, 0x79, 0x5A, 0x7B,
        0x57, 0xF8, 0x51, 0x37, 0xD0, 0x5C, 0xB0, 0xEF, 0x81, 0x0D, 0x33, 0xCB, 0xE8, 0xCC, 0x9A,
        0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x76, 0x79, 0x18, 0x19, 0x7E, 0x1D, 0xD0, 0x41, 0xC3,
        0xCC, 0xBD, 0x8C, 0xE3, 0x7A, 0xB4, 0x07, 0x08, 0x4D, 0x9A, 0x4E, 0x37, 0xDB, 0x19, 0xA3,
        0xD2, 0xDE, 0x8D, 0xA2, 0x61, 0xE5, 0x06, 0x49, 0x21, 0xB4, 0x81, 0xC8, 0x1B, 0xDC, 0xB8,
        0x0F, 0xD4, 0x6A, 0x7C, 0xE6, 0x99, 0x34, 0xD5, 0x34, 0x4D, 0xCA, 0x59, 0xA0, 0x4A, 0x28,
        0xC0, 0xFB, 0xAF, 0x72, 0x39, 0x08, 0x30, 0x2B, 0x98, 0xB1, 0xE6, 0xDF, 0x00, 0x9F, 0x4C,
        0x88, 0x02, 0x61, 0x9B, 0xEE, 0x36, 0x79, 0x18, 0x19, 0x50, 0x07, 0xA7, 0xBD, 0x2C, 0xFB,
        0x13, 0x60, 0x92, 0x7C, 0xF2, 0xC4, 0x76, 0xB1, 0xA9, 0xC7, 0xD1, 0xA4, 0xA6, 0xCC, 0xFD,
        0x06, 0x49, 0x15, 0x24, 0x0F, 0x9B, 0xE8, 0xBB, 0x0E, 0xC5, 0xA7, 0xC1, 0x0F, 0xDC, 0x3F,
        0x33, 0x6E, 0x4D, 0x39, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x00, 0x40, 0x38, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x82, 0xBF, 0x3A, 0xE1, 0x04, 0x00, 0x00, 0x00, 0xD1, 0xF4, 0xD7, 0xD5,
        0x05, 0x31, 0x38, 0x33, 0x32, 0x34, 0x4C, 0x88, 0x02, 0x61, 0x3C, 0xD4, 0xF8, 0x65, 0xEC,
        0x87, 0x1B, 0x02, 0xB2, 0x62, 0xB5, 0xD5, 0xBC, 0xF7, 0x4A, 0x3F, 0xB7, 0xD4, 0x51, 0x2B,
        0x4C, 0x10, 0x73, 0x77, 0x1B, 0x77, 0xCA, 0x4D, 0x7D, 0x00, 0x00, 0x1A, 0xD7, 0xFB, 0x7C,
        0x82, 0xCC, 0xAA, 0x53, 0xAD, 0xDD, 0xAD, 0xC6, 0x28, 0xD3, 0x4C, 0x88, 0x02, 0x61, 0x3C,
        0xD4, 0xF6, 0x75, 0x61, 0xAD, 0x4B, 0xA5, 0xB5, 0xF7, 0xAA, 0x01, 0x23, 0xC2, 0x4E, 0x3D,
        0xD0, 0x9A, 0x66, 0x5E, 0x0C, 0xF5, 0x29, 0x08, 0xCF, 0x69, 0x4A, 0x18, 0xB1, 0x52, 0xD4,
        0x60, 0x8C, 0x85, 0xBD, 0x6F, 0xFC, 0x0F, 0xA0, 0xE7, 0x5D, 0x3E, 0x31, 0xC2, 0x62, 0x8C,
        0xB6, 0xE4, 0xDD, 0xF7, 0x9A, 0x80, 0x4C, 0x88, 0x02, 0x61, 0x3C, 0xD4, 0xF6, 0x79, 0x18,
        0x1B, 0x07, 0x37, 0x62, 0x82, 0xDB, 0x32, 0x26, 0x3C, 0xD0, 0x1B, 0x1E, 0x74, 0x5E, 0xC1,
        0x25, 0xCD, 0x8D, 0xDC, 0x3A, 0xAA, 0x02, 0x4A, 0x3B, 0x53, 0xDA, 0x13, 0x86, 0x6E, 0x9F,
        0xDD, 0xC9, 0x21, 0x75, 0x72, 0x05, 0x29, 0x82, 0x8F, 0xDA, 0x27, 0x30, 0x4C, 0x88, 0x02,
        0x61, 0x3C, 0xD4, 0xF6, 0x79, 0x18, 0x16, 0xD6, 0xBC, 0x46, 0xE2, 0xBC, 0xFF, 0x15, 0xF7,
        0xFA, 0xD8, 0x78, 0x55, 0x4A, 0x99, 0x7F, 0x19, 0xD1, 0x0E, 0x8C, 0xAA, 0x60, 0x43, 0x9C,
        0xFF, 0x55, 0xC2, 0xC8, 0xC9, 0x6A, 0x50, 0x15, 0x23, 0x28, 0xBA, 0xCC, 0x79, 0x03, 0xDB,
        0x9C, 0x68, 0x4C, 0x88, 0x02, 0x61, 0x3C, 0xD4, 0xF6, 0x79, 0x18, 0x16, 0xBF, 0xB2, 0x01,
        0xFA, 0x96, 0x90, 0x23, 0xA7, 0xE6, 0xA2, 0x15, 0x74, 0xA6, 0x57, 0xEB, 0x99, 0xA3, 0xBB,
        0x69, 0xAE, 0xE9, 0xF0, 0x32, 0x36, 0xDB, 0xCA, 0x76, 0x35, 0x57, 0x0B, 0xAC, 0x85, 0x3C,
        0xB0, 0x89, 0x39, 0x7C, 0xF8, 0x90, 0x42, 0xAD, 0xC0, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x04,
        0xD8, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x82, 0xBF, 0x3A, 0xE1, 0x05, 0x00, 0x00,
        0x00, 0xAD, 0x24, 0x77, 0xDB, 0x03, 0x31, 0x2B, 0x6B, 0x4C, 0x88, 0x02, 0x61, 0x3C, 0xD4,
        0xF8, 0x65, 0xEC, 0x87, 0x06, 0x7F, 0xC7, 0xF5, 0x9A, 0x94, 0x7D, 0x34, 0x23, 0x72, 0x72,
        0x84, 0xD1, 0xAB, 0xEE, 0x4F, 0xDF, 0x2F, 0x10, 0x6E, 0xFE, 0xCE, 0x93, 0x0F, 0xBC, 0x78,
        0xA8, 0x49, 0x50, 0x32, 0x45, 0xF5, 0x95, 0xBE, 0x1D, 0x54, 0x07, 0xDC, 0x80, 0x4C, 0x88,
        0x02, 0x61, 0x3C, 0xD4, 0xF6, 0x79, 0x18, 0x16, 0xD8, 0xBC, 0x81, 0x95, 0xBF, 0xE4, 0x15,
        0x94, 0xF7, 0x1F, 0x6D, 0x4B, 0x17, 0x7C, 0x48, 0xB0, 0x6E, 0x3B, 0xB7, 0x1E, 0xF7, 0x4B,
        0xEE, 0x4E, 0xBE, 0xF2, 0x0A, 0x8F, 0x96, 0xE6, 0x07, 0xCD, 0x80, 0x4C, 0x88, 0x02, 0x61,
        0xAF, 0x0F, 0x8D, 0xEB, 0x6D, 0x75, 0xB5, 0xC5, 0x5D, 0xD6, 0xA5, 0x21, 0xE8, 0x19, 0xED,
        0xCA, 0xE5, 0x55, 0x51, 0xCC, 0x57, 0x8F, 0x35, 0x65, 0xAC, 0x8B, 0x01, 0x86, 0x09, 0xD4,
        0xFC, 0xE5, 0xA8, 0xE4, 0xFC, 0x72, 0xCA, 0xF8, 0x66, 0xEF, 0xD0, 0xEA, 0x64, 0xFD, 0x11,
        0xB4, 0x75, 0xD0, 0xC3, 0x6F, 0x19, 0x1D, 0x9C, 0x81, 0xF8, 0x9A, 0x70, 0x61, 0x80, 0x7E,
        0xD0, 0x24, 0x07, 0x9C, 0xEE, 0x6E, 0xD1, 0x21, 0x9F, 0x4B, 0x2E, 0xE7, 0xB7, 0x7E, 0xEB,
        0x39, 0x01, 0xCD, 0xE2, 0x19, 0x2C, 0x66, 0x86, 0x5C, 0xFD, 0x12, 0x3E, 0xC9, 0x63, 0x77,
        0x23, 0xE2, 0x9C, 0xE3, 0xFE, 0x9A, 0x0D, 0x36, 0x3D, 0x86, 0x30, 0xC0, 0x3F,
    ];

    const SYNTHETIC_OGG_OPUS_SHORT_MONO: &[u8] = &[
        0x4F, 0x67, 0x67, 0x53, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x52,
        0x8E, 0x28, 0xF9, 0x00, 0x00, 0x00, 0x00, 0x54, 0x2A, 0xD2, 0xCF, 0x01, 0x13, 0x4F, 0x70,
        0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x01, 0x01, 0x38, 0x01, 0x80, 0xBB, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x52, 0x8E, 0x28, 0xF9, 0x01, 0x00, 0x00, 0x00, 0x47, 0xFB, 0x66, 0x2F, 0x01, 0x3D,
        0x4F, 0x70, 0x75, 0x73, 0x54, 0x61, 0x67, 0x73, 0x0C, 0x00, 0x00, 0x00, 0x4C, 0x61, 0x76,
        0x66, 0x36, 0x31, 0x2E, 0x37, 0x2E, 0x31, 0x30, 0x33, 0x01, 0x00, 0x00, 0x00, 0x1D, 0x00,
        0x00, 0x00, 0x65, 0x6E, 0x63, 0x6F, 0x64, 0x65, 0x72, 0x3D, 0x4C, 0x61, 0x76, 0x63, 0x36,
        0x31, 0x2E, 0x31, 0x39, 0x2E, 0x31, 0x30, 0x31, 0x20, 0x6C, 0x69, 0x62, 0x6F, 0x70, 0x75,
        0x73, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x04, 0x98, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x52, 0x8E, 0x28, 0xF9, 0x02, 0x00, 0x00, 0x00, 0x52, 0x8D, 0x66, 0xDA, 0x03, 0x50, 0x3A,
        0x42, 0x78, 0x82, 0x5A, 0x52, 0x81, 0x8B, 0xCF, 0xBC, 0x87, 0xE6, 0x02, 0x63, 0x7B, 0x9A,
        0x93, 0x02, 0x30, 0x8F, 0x7D, 0x87, 0xF2, 0x08, 0xFC, 0x53, 0x22, 0x63, 0x08, 0x0E, 0xC6,
        0x42, 0x9B, 0xA8, 0xEF, 0xD8, 0xA8, 0x16, 0x35, 0x50, 0xBC, 0x66, 0xAE, 0x64, 0x07, 0x03,
        0x27, 0x87, 0x75, 0x37, 0xF2, 0xEB, 0x82, 0xF9, 0xC8, 0xF1, 0xBA, 0xCF, 0x69, 0x5B, 0x67,
        0xCA, 0xF5, 0x01, 0xD7, 0x9F, 0x16, 0x65, 0x27, 0x7F, 0x40, 0x95, 0xCC, 0xD8, 0xA4, 0x1F,
        0x2D, 0x20, 0x20, 0x2D, 0xB0, 0x54, 0x78, 0x9C, 0x5F, 0x14, 0x08, 0xBA, 0xC2, 0x33, 0xF9,
        0x83, 0xA6, 0x1A, 0xDC, 0x72, 0x95, 0xB2, 0x0D, 0x0D, 0x5F, 0x1D, 0x52, 0xB3, 0x8C, 0xCA,
        0x30, 0x4A, 0x14, 0xE5, 0xB9, 0xE4, 0x6F, 0x4D, 0x2B, 0x97, 0xD6, 0x9D, 0xA9, 0x60, 0xC1,
        0xCD, 0xA0, 0xCC, 0xAB, 0x73, 0x5D, 0xE7, 0x23, 0x00, 0x3F, 0x7B, 0x82, 0xA1, 0x18, 0xC7,
        0x88, 0x7C, 0x23, 0x9F, 0x78, 0x9B, 0x44, 0xCE, 0x4F, 0x45, 0x14, 0xA4, 0x30, 0x9A, 0xDE,
        0x49, 0xAD, 0x84, 0x2C, 0xC5, 0xC0, 0x76, 0xFC, 0xD3, 0x7D, 0xB6, 0x53, 0xA0, 0x47, 0xAA,
        0xBD, 0xFF, 0x58, 0x1E, 0xFC, 0x8D, 0x4C, 0x95, 0x66, 0x7A, 0xAC, 0x69, 0xF7, 0x3F, 0x58,
        0x69, 0x63, 0x12, 0x73, 0x2C, 0x2A, 0x68, 0x19, 0x9E, 0x29, 0xE6, 0x3F, 0x32, 0xE2, 0x94,
        0x12, 0xFF, 0x5A, 0x7E, 0xC2, 0xA7, 0x78, 0xC0, 0xA6, 0x55,
    ];

    const SYNTHETIC_OGG_OPUS_51: &[u8] = &[
        0x4F, 0x67, 0x67, 0x53, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8A,
        0xAA, 0x5A, 0x24, 0x00, 0x00, 0x00, 0x00, 0x36, 0x14, 0xC4, 0x72, 0x01, 0x1B, 0x4F, 0x70,
        0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x01, 0x06, 0x38, 0x01, 0x80, 0xBB, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x04, 0x02, 0x00, 0x04, 0x01, 0x02, 0x03, 0x05, 0x4F, 0x67, 0x67, 0x53, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8A, 0xAA, 0x5A, 0x24, 0x01, 0x00,
        0x00, 0x00, 0xCD, 0xA8, 0x1B, 0xCC, 0x01, 0x3D, 0x4F, 0x70, 0x75, 0x73, 0x54, 0x61, 0x67,
        0x73, 0x0C, 0x00, 0x00, 0x00, 0x4C, 0x61, 0x76, 0x66, 0x36, 0x31, 0x2E, 0x37, 0x2E, 0x31,
        0x30, 0x33, 0x01, 0x00, 0x00, 0x00, 0x1D, 0x00, 0x00, 0x00, 0x65, 0x6E, 0x63, 0x6F, 0x64,
        0x65, 0x72, 0x3D, 0x4C, 0x61, 0x76, 0x63, 0x36, 0x31, 0x2E, 0x31, 0x39, 0x2E, 0x31, 0x30,
        0x31, 0x20, 0x6C, 0x69, 0x62, 0x6F, 0x70, 0x75, 0x73, 0x4F, 0x67, 0x67, 0x53, 0x00, 0x04,
        0x78, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8A, 0xAA, 0x5A, 0x24, 0x02, 0x00, 0x00,
        0x00, 0x5E, 0xD0, 0x8C, 0x38, 0x04, 0x4A, 0x46, 0x40, 0x2D, 0xFC, 0x02, 0xFF, 0xFE, 0xFC,
        0x02, 0xFF, 0xFE, 0x48, 0x32, 0x82, 0x2E, 0xB7, 0x6C, 0x56, 0xB7, 0xF4, 0x00, 0x01, 0xE5,
        0xCD, 0x9D, 0xED, 0x1A, 0xA6, 0xE9, 0x05, 0xEA, 0x15, 0x90, 0x67, 0x62, 0xA4, 0x0B, 0x92,
        0x9B, 0x5C, 0x4C, 0x95, 0x37, 0x10, 0x43, 0xEB, 0xC8, 0x65, 0x2C, 0xF0, 0xFC, 0x83, 0x30,
        0xD8, 0x87, 0xDB, 0x59, 0x08, 0x9D, 0x7E, 0x24, 0x12, 0xA0, 0x68, 0x0B, 0xE4, 0xC1, 0x36,
        0xEC, 0xC5, 0x8D, 0x8C, 0x49, 0x48, 0x42, 0x6C, 0xD0, 0xFC, 0x02, 0xFF, 0xFE, 0xFC, 0x02,
        0xFF, 0xFE, 0x48, 0x2C, 0xA4, 0x88, 0x57, 0xAC, 0x98, 0x85, 0x03, 0x5C, 0x26, 0x09, 0x93,
        0xE7, 0xD2, 0x30, 0x08, 0x05, 0x11, 0xBD, 0x80, 0x59, 0x87, 0xC8, 0x80, 0xB0, 0x2B, 0x47,
        0xEC, 0x58, 0x26, 0x8A, 0xAB, 0xCD, 0x9D, 0x19, 0x49, 0x76, 0xB3, 0xA6, 0x93, 0x7A, 0xF8,
        0x28, 0x7A, 0x98, 0x68, 0x07, 0xC9, 0x72, 0x27, 0xE1, 0x44, 0xEA, 0x55, 0xF1, 0xF0, 0xC0,
        0xD1, 0x32, 0x29, 0x30, 0xFC, 0x02, 0xFF, 0xFE, 0xFC, 0x02, 0xFF, 0xFE, 0x48, 0x27, 0x9C,
        0x1B, 0x52, 0x51, 0x45, 0x00, 0xAC, 0xE3, 0x0F, 0xC5, 0xB8, 0x9F, 0xC9, 0x26, 0x7C, 0x7C,
        0xBB, 0xB8, 0xD3, 0x65, 0x2B, 0xD5, 0x9C, 0x58, 0x60, 0x36, 0xD4, 0x4A, 0x20, 0x67, 0xCD,
        0xDF, 0xBF, 0xCF, 0x2B, 0xAF, 0x6C, 0x5B, 0xD9, 0x68, 0x07, 0xC9, 0x79, 0xC8, 0xC9, 0x57,
        0xC0, 0xA2, 0x12, 0x23, 0xFA, 0x59, 0x20, 0x70, 0xFC, 0x02, 0xFF, 0xFE, 0xFC, 0x02, 0xFF,
        0xFE, 0x48, 0x14, 0x06, 0x57, 0x66, 0x81, 0x31, 0x48, 0xD2, 0x7A, 0xA5, 0xE8, 0xDC, 0x45,
        0x19, 0xA9, 0x6E, 0x69, 0x64, 0xFA, 0x64, 0x42, 0x68, 0x07, 0xC9, 0x79, 0xC8, 0xC9, 0x57,
        0xC0, 0xA2, 0x12, 0x23, 0xFA, 0x59, 0x20, 0x70,
    ];

    const SYNTHETIC_MP4_OPUS_STEREO: &[u8] = &[
        0x00, 0x00, 0x00, 0x1C, 0x66, 0x74, 0x79, 0x70, 0x69, 0x73, 0x6F, 0x6D, 0x00, 0x00, 0x02,
        0x00, 0x69, 0x73, 0x6F, 0x6D, 0x69, 0x73, 0x6F, 0x32, 0x6D, 0x70, 0x34, 0x31, 0x00, 0x00,
        0x03, 0x07, 0x6D, 0x6F, 0x6F, 0x76, 0x00, 0x00, 0x00, 0x6C, 0x6D, 0x76, 0x68, 0x64, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0xE8,
        0x00, 0x00, 0x00, 0x50, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x02, 0x32, 0x74, 0x72,
        0x61, 0x6B, 0x00, 0x00, 0x00, 0x5C, 0x74, 0x6B, 0x68, 0x64, 0x00, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x50, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x65, 0x64, 0x74, 0x73, 0x00, 0x00, 0x00,
        0x1C, 0x65, 0x6C, 0x73, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x50, 0x00, 0x00, 0x01, 0x38, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0xAA, 0x6D,
        0x64, 0x69, 0x61, 0x00, 0x00, 0x00, 0x20, 0x6D, 0x64, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xBB, 0x80, 0x00, 0x00, 0x10,
        0x38, 0x55, 0xC4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2D, 0x68, 0x64, 0x6C, 0x72, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x73, 0x6F, 0x75, 0x6E, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x53, 0x6F, 0x75, 0x6E, 0x64, 0x48, 0x61, 0x6E,
        0x64, 0x6C, 0x65, 0x72, 0x00, 0x00, 0x00, 0x01, 0x55, 0x6D, 0x69, 0x6E, 0x66, 0x00, 0x00,
        0x00, 0x10, 0x73, 0x6D, 0x68, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x24, 0x64, 0x69, 0x6E, 0x66, 0x00, 0x00, 0x00, 0x1C, 0x64, 0x72, 0x65, 0x66,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x0C, 0x75, 0x72, 0x6C,
        0x20, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x19, 0x73, 0x74, 0x62, 0x6C, 0x00, 0x00,
        0x00, 0x5B, 0x73, 0x74, 0x73, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x4B, 0x4F, 0x70, 0x75, 0x73, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x10, 0x00, 0x00, 0x00,
        0x00, 0xBB, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x13, 0x64, 0x4F, 0x70, 0x73, 0x00, 0x02,
        0x01, 0x38, 0x00, 0x00, 0xBB, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x62, 0x74,
        0x72, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x9C, 0x00, 0x00, 0x80, 0x9C, 0x00,
        0x00, 0x00, 0x20, 0x73, 0x74, 0x74, 0x73, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
        0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x03, 0xC0, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01,
        0x38, 0x00, 0x00, 0x00, 0x1C, 0x73, 0x74, 0x73, 0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, 0x28, 0x73, 0x74, 0x73, 0x7A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x54, 0x00, 0x00, 0x00, 0x4F, 0x00, 0x00, 0x00,
        0x45, 0x00, 0x00, 0x00, 0x45, 0x00, 0x00, 0x00, 0x37, 0x00, 0x00, 0x00, 0x14, 0x73, 0x74,
        0x63, 0x6F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x03, 0x33, 0x00,
        0x00, 0x00, 0x1A, 0x73, 0x67, 0x70, 0x64, 0x01, 0x00, 0x00, 0x00, 0x72, 0x6F, 0x6C, 0x6C,
        0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0xFF, 0xFC, 0x00, 0x00, 0x00, 0x24, 0x73,
        0x62, 0x67, 0x70, 0x00, 0x00, 0x00, 0x00, 0x72, 0x6F, 0x6C, 0x6C, 0x00, 0x00, 0x00, 0x02,
        0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x61, 0x75, 0x64, 0x74, 0x61, 0x00, 0x00, 0x00, 0x59, 0x6D, 0x65,
        0x74, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x68, 0x64, 0x6C, 0x72, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6D, 0x64, 0x69, 0x72, 0x61, 0x70, 0x70, 0x6C,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2C, 0x69, 0x6C,
        0x73, 0x74, 0x00, 0x00, 0x00, 0x24, 0xA9, 0x74, 0x6F, 0x6F, 0x00, 0x00, 0x00, 0x1C, 0x64,
        0x61, 0x74, 0x61, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x4C, 0x61, 0x76, 0x66,
        0x36, 0x31, 0x2E, 0x37, 0x2E, 0x31, 0x30, 0x33, 0x00, 0x00, 0x00, 0x08, 0x66, 0x72, 0x65,
        0x65, 0x00, 0x00, 0x01, 0x6C, 0x6D, 0x64, 0x61, 0x74, 0x7C, 0x87, 0xFC, 0xB4, 0xB5, 0x63,
        0x7B, 0x83, 0xF5, 0xB0, 0x00, 0x29, 0xAA, 0x30, 0x22, 0xDD, 0x42, 0x76, 0x2D, 0x8F, 0xE6,
        0xC9, 0xF6, 0x35, 0x06, 0xF0, 0xBA, 0x31, 0x27, 0xF8, 0x17, 0x8C, 0x1F, 0xFC, 0x90, 0x4F,
        0xBF, 0x80, 0x70, 0xA7, 0x47, 0x09, 0x63, 0x49, 0xE9, 0x3E, 0x91, 0x31, 0x3B, 0x97, 0xA8,
        0x29, 0x91, 0xCE, 0xD6, 0x10, 0xDD, 0x94, 0xED, 0xC2, 0xA2, 0xF0, 0x8E, 0x26, 0xC1, 0x99,
        0x88, 0xAB, 0x11, 0x9E, 0x4C, 0xE7, 0x8E, 0xD3, 0x78, 0x93, 0xD0, 0xF3, 0x46, 0x72, 0xB4,
        0x66, 0x0E, 0xD0, 0x7C, 0x87, 0xFF, 0x32, 0xBF, 0x15, 0x42, 0xD6, 0x50, 0xEF, 0xB7, 0x3B,
        0x6C, 0x26, 0x83, 0x0C, 0xD3, 0xE5, 0x80, 0x80, 0xDF, 0xCF, 0xC3, 0x01, 0x35, 0xF7, 0xA3,
        0x7E, 0x57, 0x7E, 0x15, 0x3C, 0x41, 0xD0, 0xDF, 0x74, 0x37, 0xB2, 0xFE, 0x41, 0x9B, 0xD8,
        0x24, 0x79, 0x39, 0xCA, 0xF2, 0x7F, 0x2C, 0xCA, 0x7A, 0xB5, 0x6A, 0xBB, 0xE7, 0x44, 0xD9,
        0xAA, 0x49, 0x1D, 0xBD, 0x8A, 0x66, 0xA2, 0xDB, 0x24, 0x4D, 0xA2, 0x31, 0x2D, 0x3D, 0xE2,
        0xE3, 0x3B, 0x29, 0x9D, 0x24, 0x7E, 0x45, 0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x78, 0x65,
        0xEC, 0x87, 0x05, 0x35, 0x28, 0xFF, 0xE7, 0xA2, 0x12, 0xDC, 0x03, 0x5E, 0x6B, 0x6C, 0xB6,
        0x67, 0x48, 0xB0, 0xA7, 0x64, 0x14, 0xC0, 0xBA, 0x1D, 0x4A, 0x4C, 0xDF, 0x44, 0x75, 0xF0,
        0x78, 0xDC, 0x32, 0x7B, 0x60, 0xA2, 0x99, 0xBD, 0x48, 0x89, 0x99, 0xB1, 0x4D, 0x66, 0xE3,
        0x6F, 0xFA, 0x65, 0xBF, 0x42, 0x03, 0xC5, 0x5A, 0x0B, 0xDD, 0x06, 0x3A, 0x18, 0x4F, 0x0C,
        0x9A, 0x7C, 0x88, 0x02, 0x61, 0xFB, 0x07, 0x78, 0x65, 0xEC, 0x82, 0xD7, 0xFA, 0xF5, 0x86,
        0x59, 0x60, 0x8C, 0x0B, 0xAA, 0xFE, 0x56, 0x1D, 0xEE, 0xDE, 0x0A, 0x75, 0x2B, 0x26, 0x75,
        0xA4, 0x69, 0xAA, 0xF6, 0x4B, 0x48, 0xC1, 0x68, 0x42, 0xE4, 0x74, 0xD7, 0x30, 0x22, 0x5A,
        0x84, 0x6B, 0x67, 0x5A, 0xCF, 0xCC, 0xD4, 0xC2, 0x5D, 0x3A, 0xA6, 0x74, 0x21, 0x35, 0x9B,
        0x1D, 0x83, 0xC4, 0x09, 0xA9, 0x11, 0xA0, 0x10, 0x4D, 0x2F, 0x7C, 0x08, 0x01, 0xE0, 0xD2,
        0x36, 0x62, 0x1E, 0xC9, 0x10, 0x2D, 0x43, 0xA1, 0xC2, 0x1E, 0x4D, 0xF9, 0x1F, 0xE7, 0x27,
        0x21, 0xF6, 0xFD, 0xF7, 0x49, 0xB1, 0xE5, 0x3A, 0x0A, 0x50, 0xC6, 0xA6, 0x84, 0x58, 0xA4,
        0xEF, 0xBA, 0x46, 0x33, 0x46, 0x63, 0x41, 0x19, 0xDC, 0xDE, 0x78, 0x3D, 0x3B, 0x45, 0xDE,
        0x22, 0x10, 0xCE, 0x42, 0xD5,
    ];

    #[test]
    fn flac_programmatic_decode_loop_tags_duration_and_stream_seek_parity() {
        // Native FLAC with LOOPSTART + LOOPLENGTH Vorbis comments and multi-block length (16,000 frames)
        // to exercise sliding-window compaction and primed container seeking on loop wrap.
        let flac = build_programmatic_flac(
            22_050,
            2,
            16_000,
            1024,
            &[("LOOPSTART", "1000"), ("LOOPLENGTH", "10000")],
        );
        assert_eq!(detect_audio_format(&flac), Some(AudioFormat::Flac));
        assert!(is_supported_audio(&flac));

        let clip = Arc::new(decode_audio(&flac).expect("native FLAC decode"));
        assert_eq!(clip.sample_rate, 22_050);
        assert_eq!(clip.frame_count(), 16_000);
        assert_eq!(clip.loop_start_frames, Some(1000));
        assert_eq!(clip.loop_length_frames, Some(10_000));
        assert_eq!(clip.effective_loop_bounds(), (1000, 11_000));
        assert!(peak_amp(&clip.samples) > 0.55);
        assert_eq!(
            audio_duration_ms(&flac, Some("flac")).unwrap(),
            clip.duration_ms()
        );
        assert_eq!(audio_duration_ms(&flac, None).unwrap(), 725);

        let stream = AudioStream::open(
            Arc::from(flac.as_slice()),
            None,
            AudioDecodeLimits::default(),
        )
        .expect("open FLAC stream");
        assert_eq!(stream.format(), Some(AudioFormat::Flac));
        assert_eq!(stream.loop_start_frames(), Some(1000));
        assert_eq!(stream.loop_length_frames(), Some(10_000));
        assert_eq!(stream.total_frames_hint(), Some(16_000));
        drop(stream);

        assert_stream_matches_clip_in_mixer(
            Arc::from(flac.as_slice()),
            Some("flac"),
            clip,
            44_100,
            crate::mixer::PlayParams::bgm().with_pitch(1.15),
            24_000,
            1e-5,
        );

        // Native FLAC with LOOPSTART + LOOPEND fallback.
        let flac_end = build_programmatic_flac(
            44_100,
            1,
            4410,
            512,
            &[("LOOPSTART", "500"), ("LOOPEND", "2500")],
        );
        let clip_end = decode_audio(&flac_end).expect("FLAC LOOPEND decode");
        assert_eq!(clip_end.frame_count(), 4410);
        assert_eq!(clip_end.loop_start_frames, Some(500));
        assert_eq!(clip_end.loop_length_frames, Some(2000));
        assert_eq!(audio_duration_ms(&flac_end, None).unwrap(), 100);

        // Ogg-encapsulated FLAC (`OggS` + `\x7fFLAC`) with LOOPSTART + LOOPEND.
        assert_eq!(
            detect_audio_format(SYNTHETIC_OGG_FLAC_LOOPED),
            Some(AudioFormat::Flac)
        );
        let ogg_flac = decode_audio(SYNTHETIC_OGG_FLAC_LOOPED).expect("Ogg FLAC decode");
        assert_eq!(ogg_flac.sample_rate, 22_050);
        assert!(ogg_flac.frame_count() >= 800);
        assert_eq!(ogg_flac.loop_start_frames, Some(100));
        assert_eq!(ogg_flac.loop_length_frames, Some(500));
        assert!(peak_amp(&ogg_flac.samples) > 0.08);
        assert_eq!(
            audio_duration_ms(SYNTHETIC_OGG_FLAC_LOOPED, Some("oga")).unwrap(),
            ogg_flac.duration_ms()
        );

        // Truncated FLAC fails cleanly.
        assert!(decode_audio(&flac[..12]).is_err());
    }

    #[test]
    fn mp4_aac_alac_opus_and_raw_adts_decode_duration_and_streaming() {
        // M4A AAC-LC with standard iTunes freeform LOOPSTART/LOOPLENGTH atoms.
        assert_eq!(
            detect_audio_format(SYNTHETIC_M4A_AAC_LOOPED),
            Some(AudioFormat::Mp4)
        );
        let aac_clip = Arc::new(
            decode_audio(SYNTHETIC_M4A_AAC_LOOPED).expect("M4A AAC-LC decode without ext hint"),
        );
        assert_eq!(aac_clip.sample_rate, 44_100);
        assert!(aac_clip.frame_count() >= 5_000);
        assert_eq!(aac_clip.loop_start_frames, Some(1000));
        assert_eq!(aac_clip.loop_length_frames, Some(2000));
        assert!(peak_amp(&aac_clip.samples) > 0.08);
        let aac_ms = audio_duration_ms(SYNTHETIC_M4A_AAC_LOOPED, Some("m4a")).unwrap();
        assert!(
            aac_ms.abs_diff(aac_clip.duration_ms()) <= 30,
            "M4A AAC duration_ms={aac_ms} vs clip={}",
            aac_clip.duration_ms()
        );
        assert_stream_matches_clip_in_mixer(
            Arc::from(SYNTHETIC_M4A_AAC_LOOPED),
            Some("m4a"),
            aac_clip,
            48_000,
            crate::mixer::PlayParams::bgm().with_pitch(1.1),
            8_000,
            1e-4,
        );

        // M4A ALAC (lossless mono -> symmetric stereo).
        assert_eq!(
            detect_audio_format(SYNTHETIC_M4A_ALAC_MONO),
            Some(AudioFormat::Mp4)
        );
        let alac_clip = Arc::new(
            decode_audio_with_hint(SYNTHETIC_M4A_ALAC_MONO, Some("m4a")).expect("M4A ALAC decode"),
        );
        assert_eq!(alac_clip.sample_rate, 22_050);
        assert_eq!(alac_clip.frame_count(), 1103);
        assert!(peak_amp(&alac_clip.samples) > 0.08);
        for frame in alac_clip.samples.as_chunks::<2>().0 {
            assert!((frame[0] - frame[1]).abs() < 1e-6);
        }
        assert_eq!(
            audio_duration_ms(SYNTHETIC_M4A_ALAC_MONO, None).unwrap(),
            alac_clip.duration_ms()
        );
        assert_stream_matches_clip_in_mixer(
            Arc::from(SYNTHETIC_M4A_ALAC_MONO),
            Some("m4a"),
            alac_clip,
            22_050,
            crate::mixer::PlayParams::bgm(),
            3_000,
            1e-5,
        );

        // Raw ADTS AAC elementary stream (`.aac`).
        assert_eq!(
            detect_audio_format(SYNTHETIC_ADTS_AAC_MONO),
            Some(AudioFormat::Aac)
        );
        let adts_clip = Arc::new(
            decode_audio(SYNTHETIC_ADTS_AAC_MONO).expect("raw ADTS AAC decode without ext hint"),
        );
        assert_eq!(adts_clip.sample_rate, 44_100);
        assert!(adts_clip.frame_count() >= 4_000);
        assert!(peak_amp(&adts_clip.samples) > 0.08);
        assert_eq!(
            audio_duration_ms(SYNTHETIC_ADTS_AAC_MONO, Some("aac")).unwrap(),
            adts_clip.duration_ms()
        );
        assert_stream_matches_clip_in_mixer(
            Arc::from(SYNTHETIC_ADTS_AAC_MONO),
            None,
            adts_clip,
            44_100,
            crate::mixer::PlayParams::bgm(),
            9_000,
            1e-4,
        );

        // MP4 carrying Opus (`dOps` atom with version 0 big-endian OpusHead).
        assert_eq!(
            detect_audio_format(SYNTHETIC_MP4_OPUS_STEREO),
            Some(AudioFormat::Mp4)
        );
        let mp4_opus = decode_audio_with_hint(SYNTHETIC_MP4_OPUS_STEREO, Some("mp4"))
            .expect("MP4 Opus decode");
        assert_eq!(mp4_opus.sample_rate, 48_000);
        assert!(mp4_opus.frame_count() >= 3_000);
        assert!(peak_amp(&mp4_opus.samples) > 0.05);

        // Truncated MP4 / ADTS fail cleanly.
        assert!(decode_audio(&SYNTHETIC_M4A_AAC_LOOPED[..16]).is_err());
        assert!(decode_audio(&SYNTHETIC_ADTS_AAC_MONO[..6]).is_err());
    }

    #[test]
    fn ogg_opus_decode_loop_tags_pre_skip_multistream_gain_and_stream_parity() {
        // Multi-page stereo Ogg Opus (0.35s @ 48 kHz = 16,800 frames) with LOOPSTART/LOOPLENGTH.
        assert_eq!(
            detect_audio_format(SYNTHETIC_OGG_OPUS_LOOPED),
            Some(AudioFormat::OggOpus)
        );
        let head = parse_opus_head(first_ogg_page_payload(SYNTHETIC_OGG_OPUS_LOOPED).unwrap())
            .expect("parse OpusHead");
        assert_eq!(head.version, 1);
        assert_eq!(head.channels, 2);
        assert_eq!(head.pre_skip, 312);
        assert_eq!(head.mapping_family, 0);

        let opus_clip = Arc::new(
            decode_audio(SYNTHETIC_OGG_OPUS_LOOPED).expect("Ogg Opus decode without ext hint"),
        );
        // Also works when an Opus stream is stored with a `.ogg` filename extension!
        let opus_as_ogg = decode_audio_with_hint(SYNTHETIC_OGG_OPUS_LOOPED, Some("ogg"))
            .expect("Ogg Opus decode with .ogg hint");
        assert_eq!(opus_clip.frame_count(), opus_as_ogg.frame_count());
        assert_eq!(opus_clip.sample_rate, 48_000);
        assert_eq!(opus_clip.frame_count(), 16_800);
        assert_eq!(opus_clip.loop_start_frames, Some(2400));
        assert_eq!(opus_clip.loop_length_frames, Some(9600));
        assert_eq!(opus_clip.effective_loop_bounds(), (2400, 12_000));
        assert!(peak_amp(&opus_clip.samples) > 0.08);
        assert_eq!(
            audio_duration_ms(SYNTHETIC_OGG_OPUS_LOOPED, Some("opus")).unwrap(),
            350
        );
        assert_eq!(opus_clip.duration_ms(), 350);

        // Verify streaming + loop wrapping + primed container seek + 44.1 kHz resampling parity.
        let stream = AudioStream::open(
            Arc::from(SYNTHETIC_OGG_OPUS_LOOPED),
            Some("opus"),
            AudioDecodeLimits::default(),
        )
        .expect("open Ogg Opus stream");
        assert_eq!(stream.format(), Some(AudioFormat::OggOpus));
        assert_eq!(stream.sample_rate(), 48_000);
        assert_eq!(stream.total_frames_hint(), Some(16_800));
        assert_eq!(stream.loop_start_frames(), Some(2400));
        assert_eq!(stream.loop_length_frames(), Some(9600));
        drop(stream);

        assert_stream_matches_clip_in_mixer(
            Arc::from(SYNTHETIC_OGG_OPUS_LOOPED),
            Some("opus"),
            Arc::clone(&opus_clip),
            48_000,
            crate::mixer::PlayParams::bgm(),
            26_000,
            1e-3,
        );
        assert_stream_matches_clip_in_mixer(
            Arc::from(SYNTHETIC_OGG_OPUS_LOOPED),
            Some("ogg"),
            opus_clip,
            44_100,
            crate::mixer::PlayParams::bgm().with_pitch(1.2),
            20_000,
            1e-3,
        );

        // Single-page short mono Ogg Opus SFX (exact 2,400 frames = 50 ms after pre_skip & end trim).
        assert_eq!(
            detect_audio_format(SYNTHETIC_OGG_OPUS_SHORT_MONO),
            Some(AudioFormat::OggOpus)
        );
        let short_clip = Arc::new(
            decode_audio(SYNTHETIC_OGG_OPUS_SHORT_MONO).expect("short mono Ogg Opus decode"),
        );
        assert_eq!(short_clip.sample_rate, 48_000);
        assert_eq!(short_clip.frame_count(), 2400);
        assert_eq!(
            audio_duration_ms(SYNTHETIC_OGG_OPUS_SHORT_MONO, None).unwrap(),
            50
        );
        assert!(peak_amp(&short_clip.samples) > 0.08);
        for frame in short_clip.samples.as_chunks::<2>().0 {
            assert!((frame[0] - frame[1]).abs() < 1e-6);
        }
        assert_stream_matches_clip_in_mixer(
            Arc::from(SYNTHETIC_OGG_OPUS_SHORT_MONO),
            None,
            Arc::clone(&short_clip),
            48_000,
            crate::mixer::PlayParams::se(),
            3_000,
            1e-5,
        );

        // Verify RFC 7845 `output_gain` (Q7.8 dB) scaling on page 0 OpusHead (-6 dB halves amplitude).
        let mut attenuated = SYNTHETIC_OGG_OPUS_SHORT_MONO.to_vec();
        let page0_len = 27 + 1 + 19; // header(27) + 1 seg + 19-byte OpusHead
        let gain_offset = 28 + 16; // OpusHead bytes 16..18
        let neg_6db: i16 = -6 * 256;
        attenuated[gain_offset..gain_offset + 2].copy_from_slice(&neg_6db.to_le_bytes());
        let crc = ogg_page_crc32(&attenuated[..page0_len]);
        attenuated[22..26].copy_from_slice(&crc.to_le_bytes());
        let quiet_clip = decode_audio(&attenuated).expect("attenuated Ogg Opus decode");
        let ratio = peak_amp(&quiet_clip.samples) / peak_amp(&short_clip.samples);
        assert!(
            (ratio - 0.501).abs() < 0.05,
            "expected -6 dB output_gain ratio ~0.501, got {ratio}"
        );

        // 5.1 surround multistream Ogg Opus (mapping_family = 1, 6 channels -> stereo folddown).
        let head51 = parse_opus_head(first_ogg_page_payload(SYNTHETIC_OGG_OPUS_51).unwrap())
            .expect("parse 5.1 OpusHead");
        assert_eq!(head51.channels, 6);
        assert_eq!(head51.mapping_family, 1);
        assert_eq!(head51.stream_count, 4);
        assert_eq!(head51.coupled_count, 2);
        let clip51 = decode_audio(SYNTHETIC_OGG_OPUS_51).expect("5.1 multistream Ogg Opus decode");
        assert_eq!(clip51.sample_rate, 48_000);
        assert_eq!(clip51.frame_count(), 2880);
        assert!(peak_amp(&clip51.samples) > 0.05);

        // Truncated Ogg Opus fails cleanly.
        assert!(decode_audio(&SYNTHETIC_OGG_OPUS_LOOPED[..32]).is_err());
    }

    #[test]
    fn audio_magic_and_extension_probing_matrix() {
        for ext in [
            "ogg",
            ".OGG",
            "oga",
            "opus",
            ".OPUS",
            "flac",
            "BGM/boss.FLAC",
            "m4a",
            "Data\\bgm.M4A",
            "mp4",
            "aac",
            "mp3",
            "wav",
            "mid",
            "MIDI",
        ] {
            assert!(
                is_supported_audio_extension(ext),
                "expected supported audio extension: {ext}"
            );
            assert!(normalize_audio_extension_hint(ext).is_some());
        }
        for ext in ["", ".", "png", "txt", "wma", "wolf", "exe"] {
            assert!(
                !is_supported_audio_extension(ext),
                "expected unsupported extension: {ext}"
            );
        }

        // Image-only ISO BMFF containers (AVIF / HEIC / HEIF) must not match AudioFormat::Mp4.
        assert_eq!(
            detect_audio_format(b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00"),
            None
        );
        assert_eq!(
            detect_audio_format(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"),
            None
        );
        assert_eq!(
            detect_audio_format(b"\x00\x00\x00\x18ftypmif1\x00\x00\x00\x00"),
            None
        );
        assert_eq!(
            detect_audio_format(b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00"),
            Some(AudioFormat::Mp4)
        );

        // ID3v2-prefixed FLAC and ADTS AAC detect the wrapped audio stream cleanly.
        let mut id3_flac = vec![b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 0];
        id3_flac.extend_from_slice(b"fLaC");
        assert_eq!(detect_audio_format(&id3_flac), Some(AudioFormat::Flac));

        let mut id3_aac = vec![b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 0];
        id3_aac.extend_from_slice(&SYNTHETIC_ADTS_AAC_MONO[..16]);
        assert_eq!(detect_audio_format(&id3_aac), Some(AudioFormat::Aac));

        // MIDI returns MidiRequiresSynth from audio_duration_ms.
        let smf = build_synthetic_smf();
        assert!(matches!(
            audio_duration_ms(&smf, Some("mid")),
            Err(MediaError::MidiRequiresSynth)
        ));
    }
}
