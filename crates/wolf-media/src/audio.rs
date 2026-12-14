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
mod tests;
