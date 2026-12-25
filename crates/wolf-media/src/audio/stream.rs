//! Chunked streaming stereo `f32` audio decoder with sliding PCM window and primed seeking.

use std::io;
use std::sync::Arc;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::Decoder;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo};

use crate::MediaError;

use super::decode::{
    append_interleaved_stereo, compute_total_frames_hint, copy_decoded_interleaved,
    probe_byte_source,
};
use super::format::{AudioFormat, frames_to_duration_ms};
use super::loop_tags::{finalize_loop_tags, scan_metadata};
use super::opus::{OpusTrimInfo, trim_opus_interleaved};
use super::source::{
    AudioByteSource, detect_audio_format_from_source, parse_wav_smpl_loop_from_source,
};
use super::{AudioDecodeLimits, validate_sample_rate};

/// Threshold of consumed leading frames before compacting an [`AudioStream`]'s sliding PCM window.
const STREAM_WINDOW_COMPACT_FRAMES: usize = 4096;
/// Pre-roll frames decoded before a non-zero seek target so Vorbis MDCT overlap-add and
/// MP3 synthesis filterbank / bit reservoir converge to bit-exact linear-decode samples.
const STREAM_SEEK_PRIMING_FRAMES: u64 = 4096;

/// Compute audio duration in whole milliseconds for any supported non-MIDI format.
///
/// Uses exact container metadata when available (WAV, FLAC, OGG Vorbis, Ogg Opus, MP4/M4A)
/// after validating the first decodable audio packet, and falls back to bounded packet counting
/// for headerless or VBR elementary streams (MP3, raw ADTS AAC, or FLAC with unknown sample count).
pub fn audio_duration_ms(bytes: &[u8], hint_ext: Option<&str>) -> Result<u32, MediaError> {
    audio_duration_ms_from_source(Arc::new(bytes.to_vec()), hint_ext)
}

/// Compute audio duration in whole milliseconds from a streaming [`AudioByteSource`] without
/// loading the entire encoded track into RAM.
pub fn audio_duration_ms_from_source(
    source: Arc<dyn AudioByteSource>,
    hint_ext: Option<&str>,
) -> Result<u32, MediaError> {
    let mut stream = AudioStream::open_source(source, hint_ext, AudioDecodeLimits::default())?;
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

/// Streaming chunked stereo `f32` audio decoder backed by `symphonia` (+ pure-Rust `rusty-opus`).
///
/// Retains only a reopenable [`Arc<dyn AudioByteSource>`] and a small sliding PCM
/// window (~64 KiB) instead of materializing full compressed tracks or full-track PCM,
/// while supporting sample-accurate primed seeking and loop-point wrapping.
pub struct AudioStream {
    source: Arc<dyn AudioByteSource>,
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
            .field("compressed_bytes", &self.source.len())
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
    pub fn open(
        bytes: Arc<[u8]>,
        hint_ext: Option<&str>,
        limits: AudioDecodeLimits,
    ) -> Result<Self, MediaError> {
        Self::open_source(Arc::new(bytes), hint_ext, limits)
    }

    /// Open a streaming decoder over a reopenable random-access [`AudioByteSource`] without
    /// materializing the full encoded track in memory.
    ///
    /// Decodes only the first non-empty packet to validate sample rate and extract
    /// Vorbis / FLAC / `OpusTags` / MP4 `LOOPSTART`/`LOOPLENGTH`/`LOOPEND` comments and
    /// WAV `smpl` markers.
    pub fn open_source(
        source: Arc<dyn AudioByteSource>,
        hint_ext: Option<&str>,
        limits: AudioDecodeLimits,
    ) -> Result<Self, MediaError> {
        let source_len = source.len();
        if source_len > limits.max_input_bytes as u64 {
            return Err(MediaError::InputTooLarge {
                actual: usize::try_from(source_len).unwrap_or(usize::MAX),
                limit: limits.max_input_bytes,
            });
        }
        if source_len == 0 {
            return Err(MediaError::UnsupportedAudioFormat);
        }
        let detected = detect_audio_format_from_source(source.as_ref())
            .map_err(|err| MediaError::AudioDecode(err.to_string()))?;
        if detected == Some(AudioFormat::Midi) {
            return Err(MediaError::MidiRequiresSynth);
        }
        let wav_smpl_loop = if detected == Some(AudioFormat::Wav) {
            parse_wav_smpl_loop_from_source(source.as_ref())
        } else {
            None
        };

        let mut probed = probe_byte_source(Arc::clone(&source), hint_ext, detected)?;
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
                Err(err) => return Err(MediaError::AudioDecode(err.to_string())),
            };
            scan_metadata(probed.format.metadata(), &mut probed.loop_tags);
            if packet.track_id() != probed.track_id {
                continue;
            }
            let pkt_ts = packet.ts();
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
                    consecutive_decode_errors += 1;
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
            source,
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

    /// Logical length of the underlying encoded audio source in bytes.
    #[inline]
    pub fn compressed_len(&self) -> usize {
        usize::try_from(self.source.len()).unwrap_or(usize::MAX)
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
        self.window.capacity() * size_of::<f32>()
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

    fn mark_eof(&mut self) {
        self.eof_reached = true;
        if self.known_total_frames.is_none() {
            self.known_total_frames = Some(self.window_end_frame());
        }
    }

    fn finish_seek_at_eof(&mut self, target_frame: u64) -> Result<(), MediaError> {
        if self.known_total_frames.is_none() {
            return self.linear_seek_from_start(target_frame);
        }
        self.window.clear();
        self.window_start_frame = target_frame;
        self.window_head_frames = 0;
        self.eof_reached = true;
        Ok(())
    }

    fn decode_next_packet(&mut self) -> Result<bool, MediaError> {
        if self.eof_reached {
            return Ok(false);
        }
        let mut consecutive_decode_errors = 0u32;
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    self.mark_eof();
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
                    self.mark_eof();
                    return Ok(false);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(SymphoniaError::DecodeError(_))
                    if self.detected == Some(AudioFormat::Mp3)
                        && consecutive_decode_errors < 32 =>
                {
                    consecutive_decode_errors += 1;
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
                    self.mark_eof();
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
                self.mark_eof();
                return Ok(allowed > 0);
            }

            append_interleaved_stereo(&mut self.window, trimmed, channels, 0);
            self.maybe_capture_watched_loop_start();
            if reached_end {
                self.mark_eof();
            }
            return Ok(true);
        }
    }

    fn reopen_at_start(&mut self) -> Result<(), MediaError> {
        let probed = probe_byte_source(
            Arc::clone(&self.source),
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
                    return self.finish_seek_at_eof(target_frame);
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
                    return self.finish_seek_at_eof(target_frame);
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
                    return self.finish_seek_at_eof(target_frame);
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
                    return self.finish_seek_at_eof(target_frame);
                }
                continue;
            }

            let skip_frames = (target_frame - pkt_start) as usize;
            self.opus_raw_cursor = pkt_raw_end;
            self.window_start_frame = target_frame;
            append_interleaved_stereo(&mut self.window, trimmed, channels, skip_frames);
            self.maybe_capture_watched_loop_start();
            if reached_end {
                self.mark_eof();
            }
            return Ok(());
        }
    }
}
