//! Symphonia stream probing, stereo PCM folding, and full-buffer audio decoding.

use std::io::{self, Cursor};
use std::sync::Arc;

use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{
    CODEC_TYPE_NULL, CODEC_TYPE_OPUS, CodecParameters, Decoder, DecoderOptions,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::MediaError;

use super::format::{AudioFormat, detect_audio_format};
use super::loop_tags::{LoopTags, finalize_loop_tags, parse_wav_smpl_loop, scan_metadata};
use super::opus::{
    OpusTrimInfo, codec_registry, parse_ogg_opus_end_granule, parse_opus_head,
    trim_opus_interleaved,
};
use super::{AudioClip, AudioDecodeLimits, validate_sample_rate};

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

pub(super) struct ProbedStream {
    pub(super) format: Box<dyn FormatReader>,
    pub(super) decoder: Box<dyn Decoder>,
    pub(super) track_id: u32,
    pub(super) codec_params: CodecParameters,
    pub(super) loop_tags: LoopTags,
    pub(super) opus_trim: Option<OpusTrimInfo>,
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

pub(super) fn probe_arc_stream(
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
    let source = ArcBytesSource(Cursor::new(Arc::clone(&data)));
    let mss = MediaSourceStream::new(Box::new(source), Default::default());

    let mut probed = match symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) {
        Ok(probed) => probed,
        Err(first_err) => {
            // Many legacy Windows / WOLF WAV encoders write an undersized top-level RIFF chunk
            // size (e.g. `file_len - 16` instead of `file_len - 8`, omitting the 8-byte `data`
            // chunk header) or an oversized trailing chunk size. DirectSound/DXLib tolerate this,
            // while Symphonia rejects it (`riff: chunk length exceeds parent (list) chunk length`).
            // Repair RIFF chunk sizes strictly on probe failure so valid WAVs stay zero-copy.
            if detected == Some(AudioFormat::Wav)
                && let Some(repaired) = repair_riff_wav_sizes(&data)
            {
                let repaired_src = ArcBytesSource(Cursor::new(Arc::from(repaired)));
                let repaired_mss =
                    MediaSourceStream::new(Box::new(repaired_src), Default::default());
                symphonia::default::get_probe()
                    .format(
                        &hint,
                        repaired_mss,
                        &FormatOptions::default(),
                        &MetadataOptions::default(),
                    )
                    .map_err(|err| MediaError::AudioDecode(err.to_string()))?
            } else {
                return Err(match first_err {
                    SymphoniaError::Unsupported(_) if detected.is_none() => {
                        MediaError::UnsupportedAudioFormat
                    }
                    other => MediaError::AudioDecode(other.to_string()),
                });
            }
        }
    };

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

    let Some((track_id, codec_params, decoder)) = selected else {
        return Err(match last_err {
            Some(err) => MediaError::AudioDecode(err.to_string()),
            None => MediaError::AudioDecode("no decodable audio track found".into()),
        });
    };

    let opus_trim = if codec_params.codec == CODEC_TYPE_OPUS {
        let pre_skip = codec_params
            .extra_data
            .as_deref()
            .and_then(|extra| parse_opus_head(extra).ok())
            .map_or_else(
                || u64::from(codec_params.delay.unwrap_or(0)),
                |h| u64::from(h.pre_skip),
            );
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

pub(super) fn compute_total_frames_hint(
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

pub(super) fn copy_decoded_interleaved<'a>(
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
    if sample_buf
        .as_ref()
        .is_some_and(|buf| buf.capacity() < needed_samples)
    {
        *sample_buf = None;
    }
    let buf =
        sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
    buf.copy_interleaved_ref(decoded);
    Ok((buf.samples(), channels, frames, spec.rate))
}

pub(super) fn append_interleaved_stereo(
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
    let mut consecutive_decode_errors = 0u32;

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
            Ok(decoded) => {
                consecutive_decode_errors = 0;
                decoded
            }
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                probed.decoder.reset();
                continue;
            }
            Err(SymphoniaError::DecodeError(_))
                if detected == Some(AudioFormat::Mp3) && consecutive_decode_errors < 32 =>
            {
                // Spliced or leading-reservoir MP3 frames (`mpa: invalid main_data offset`) are
                // skipped by native DirectShow/DXLib/mpg123; tolerate bounded bad MP3 packets.
                consecutive_decode_errors += 1;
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

/// Repairs undersized top-level `RIFF` size headers or oversized trailing child chunk sizes
/// in legacy Windows WAV files so `symphonia-format-riff` can probe them without rejecting
/// `chunk length exceeds parent (list) chunk length`.
fn repair_riff_wav_sizes(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let actual_riff_size = u32::try_from(bytes.len() - 8).ok()?;
    let declared_riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let mut out = bytes.to_vec();
    let mut changed = false;
    if declared_riff_size != actual_riff_size {
        out[4..8].copy_from_slice(&actual_riff_size.to_le_bytes());
        changed = true;
    }
    let mut off = 12usize;
    while off + 8 <= out.len() {
        let sz =
            u32::from_le_bytes([out[off + 4], out[off + 5], out[off + 6], out[off + 7]]) as usize;
        let max_payload = out.len() - (off + 8);
        if sz > max_payload {
            let clamped = u32::try_from(max_payload).ok()?;
            out[off + 4..off + 8].copy_from_slice(&clamped.to_le_bytes());
            changed = true;
            break;
        }
        let step = 8usize.saturating_add(sz).saturating_add(sz & 1);
        if step == 0 {
            break;
        }
        off = off.saturating_add(step);
    }
    changed.then_some(out)
}
