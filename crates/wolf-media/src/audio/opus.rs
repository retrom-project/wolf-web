//! Pure-Rust RFC 6716 / RFC 7845 Opus decoding, `OpusHead` parsing, and Ogg granule trimming.

use std::borrow::Cow;
use std::sync::OnceLock;

use rusty_opus::multistream::{ChannelLayout as OpusChannelLayout, OpusMSDecoder};
use symphonia::core::audio::{AudioBuffer, AudioBufferRef, Channels, Signal, SignalSpec};
use symphonia::core::codecs::{
    CODEC_TYPE_OPUS, CodecDescriptor, CodecParameters, CodecRegistry, Decoder, DecoderOptions,
    FinalizeResult,
};
use symphonia::core::errors::{
    Error as SymphoniaError, Result as SymphoniaResult, decode_error, unsupported_error,
};
use symphonia::core::formats::Packet;
use symphonia::core::units::TimeBase;

use crate::MediaError;

use super::format::first_ogg_page_payload;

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
pub(super) struct OpusTrimInfo {
    /// Raw granule timestamp corresponding to playback frame 0 (`start_ts + pre_skip`).
    pub(super) start_granule: u64,
    /// Exclusive raw granule timestamp of the final playback frame (last Ogg page `absgp`), if known.
    pub(super) end_granule: Option<u64>,
}

/// Compute unreflected Ogg CRC-32 (polynomial `0x04C11DB7`) over an Ogg page with its CRC field zeroed.
pub(super) fn ogg_page_crc32(page: &[u8]) -> u32 {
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

/// Scan a tail byte slice (at most 65 KiB) backwards for the final valid CRC-checked Ogg page
/// belonging to `bos_serial` and return its granule position.
pub(super) fn parse_ogg_opus_end_granule_tail(tail: &[u8], bos_serial: u32) -> Option<u64> {
    let mut best_granule: Option<u64> = None;
    let mut pos = tail.len().saturating_sub(27);
    loop {
        if pos + 27 <= tail.len() && &tail[pos..pos + 4] == b"OggS" && tail[pos + 4] == 0 {
            let serial = u32::from_le_bytes(tail[pos + 14..pos + 18].try_into().ok()?);
            if serial == bos_serial {
                let n_segs = usize::from(tail[pos + 26]);
                let header_len = 27 + n_segs;
                if pos + header_len <= tail.len() {
                    let body_len: usize = tail[pos + 27..pos + header_len]
                        .iter()
                        .map(|&b| usize::from(b))
                        .sum();
                    if let Some(page_end) = pos
                        .checked_add(header_len)
                        .and_then(|v| v.checked_add(body_len))
                        && page_end <= tail.len()
                    {
                        let stored_crc =
                            u32::from_le_bytes(tail[pos + 22..pos + 26].try_into().ok()?);
                        if ogg_page_crc32(&tail[pos..page_end]) == stored_crc {
                            let granule =
                                u64::from_le_bytes(tail[pos + 6..pos + 14].try_into().ok()?);
                            if granule != u64::MAX && granule > 0 {
                                let is_eos = (tail[pos + 5] & 0x04) != 0;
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
        if pos == 0 {
            break;
        }
        pos -= 1;
    }
    best_granule
}

/// Extract the final valid Ogg page's granule position for the Opus BOS serial number.
///
/// Scans at most the trailing 65 KiB (the RFC 3533 maximum Ogg page size is 65,307 bytes)
/// using CRC-32 verification, falling back to a full page walk for multi-stream tails.
#[allow(dead_code)]
pub(super) fn parse_ogg_opus_end_granule(bytes: &[u8]) -> Option<u64> {
    let first_payload = first_ogg_page_payload(bytes)?;
    if !first_payload.starts_with(b"OpusHead") {
        return None;
    }
    let bos_serial = u32::from_le_bytes(bytes[14..18].try_into().ok()?);

    // Fast O(1) backward scan over the trailing 65,536 bytes.
    let scan_start = bytes.len().saturating_sub(65_536);
    if let Some(best_granule) = parse_ogg_opus_end_granule_tail(&bytes[scan_start..], bos_serial) {
        return Some(best_granule);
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

pub(super) fn trim_opus_interleaved(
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

pub(super) fn codec_registry() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_all::<PureRustOpusDecoder>();
        registry
    })
}
