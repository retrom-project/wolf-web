//! Chunked streaming stereo `f32` audio decoder with sliding PCM window, `LOOPSTART` hot-zone
//! cache, bounded sparse seek anchor table, and primed seeking.

use std::io;
use std::sync::Arc;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::Decoder;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatReader;

use crate::MediaError;

use super::decode::{
    append_interleaved_stereo, compute_total_frames_hint, copy_decoded_interleaved,
    probe_byte_source,
};
use super::format::{AudioFormat, frames_to_duration_ms};
use super::loop_cache::LoopHotCache;
use super::loop_tags::{finalize_loop_tags, scan_metadata};
use super::opus::{OpusTrimInfo, trim_opus_interleaved};
use super::seek_anchors::{SeekAnchor, SeekAnchorTable};
use super::source::{
    AudioByteSource, detect_audio_format_from_source, parse_wav_smpl_loop_from_source,
};
use super::stream_seek::PendingLoopSeek;
use super::{AudioDecodeLimits, validate_sample_rate};

/// Threshold of consumed leading frames before compacting an [`AudioStream`]'s sliding PCM window.
const STREAM_WINDOW_COMPACT_FRAMES: usize = 4096;
/// Pre-roll frames decoded before a non-zero seek target so Vorbis MDCT overlap-add and
/// MP3 synthesis filterbank / bit reservoir converge to bit-exact linear-decode samples.
pub(super) const STREAM_SEEK_PRIMING_FRAMES: u64 = 4096;
/// Pre-roll frames for Opus seeking (256 ms @ 48 kHz ~= 13 packets): RFC 6716 CELT inter-frame
/// log-energy prediction (`alpha = 0.8` per 20 ms frame) and SILK/Hybrid LTP predictors retain
/// ~0.5 dB residual at 85 ms (4,096 frames) but converge to `< 2e-5` by 256 ms (12,288 frames),
/// eliminating amplitude steps at the `loop_start + 4096` hot-cache handoff seam.
pub(super) const OPUS_SEEK_PRIMING_FRAMES: u64 = 12_288;

/// Cumulative decoding, loop-head hot-cache, and seeking telemetry for an [`AudioStream`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioStreamStats {
    /// Total audio packets decoded through the underlying codec (sequential + seek priming).
    pub packets_decoded: u64,
    /// Total PCM frames decoded through the underlying codec (including pre-roll priming frames).
    pub frames_decoded: u64,
    /// Total stereo frame reads served directly from the `LOOPSTART` hot-zone cache.
    pub hot_cache_hits: u64,
    /// Number of random-access container seek operations performed.
    pub container_seeks: u64,
    /// Number of seeks performed via the bounded sparse seek anchor table or loop-head anchor.
    pub anchor_seeks: u64,
    /// Number of fallback linear seeks reopened from stream start (`frame 0`).
    pub linear_fallback_seeks: u64,
}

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
/// Retains only a reopenable [`Arc<dyn AudioByteSource>`], a small sliding PCM window (~64 KiB),
/// an optional bounded `LOOPSTART` hot-zone cache (<= 32 KiB), and a bounded sparse seek anchor
/// table (<= 256 entries) while supporting sample-accurate primed seeking and glitch-free loops.
pub struct AudioStream {
    pub(super) source: Arc<dyn AudioByteSource>,
    pub(super) hint_ext: Option<String>,
    pub(super) detected: Option<AudioFormat>,
    pub(super) limits: AudioDecodeLimits,
    pub(super) format: Box<dyn FormatReader>,
    pub(super) decoder: Box<dyn Decoder>,
    pub(super) track_id: u32,
    pub(super) sample_rate: u32,
    pub(super) loop_start_frames: Option<u64>,
    pub(super) loop_length_frames: Option<u64>,
    pub(super) total_frames_hint: Option<u64>,
    pub(super) known_total_frames: Option<u64>,
    pub(super) ts_origin: u64,
    pub(super) ts_matches_frames: bool,
    pub(super) opus_trim: Option<OpusTrimInfo>,
    pub(super) opus_raw_cursor: u64,
    pub(super) sample_buf: Option<SampleBuffer<f32>>,
    pub(super) window: Vec<f32>,
    pub(super) window_start_frame: u64,
    pub(super) window_head_frames: usize,
    pub(super) eof_reached: bool,
    pub(super) first_frame: [f32; 2],
    pub(super) first_packet_anchor: SeekAnchor,
    pub(super) first_packet_frames: u64,
    pub(super) loop_hot_cache: LoopHotCache,
    pub(super) seek_anchors: SeekAnchorTable,
    pub(super) pending_seek: Option<PendingLoopSeek>,
    pub(super) stats: AudioStreamStats,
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
            .field("hot_cache_frames", &self.loop_hot_cache.filled_frames())
            .field("seek_anchors", &self.seek_anchors.len())
            .field("known_total_frames", &self.known_total_frames)
            .finish()
    }
}

struct FirstPacketInit {
    opus_raw_cursor: u64,
    sample_rate: Option<u32>,
    sample_buf: Option<SampleBuffer<f32>>,
    window: Vec<f32>,
    ts_origin: Option<u64>,
    eof_reached: bool,
    known_total_frames: Option<u64>,
    first_packet_anchor: SeekAnchor,
    first_packet_frames: u64,
    stats: AudioStreamStats,
}

fn decode_first_packet(
    probed: &mut super::decode::ProbedStream,
    detected: Option<AudioFormat>,
    limits: AudioDecodeLimits,
) -> Result<FirstPacketInit, MediaError> {
    let opus_trim = probed.opus_trim;
    let mut init = FirstPacketInit {
        opus_raw_cursor: probed.codec_params.start_ts,
        sample_rate: probed.codec_params.sample_rate,
        sample_buf: None,
        window: Vec::with_capacity(STREAM_WINDOW_COMPACT_FRAMES * 4),
        ts_origin: opus_trim.map(|t| t.start_granule),
        eof_reached: false,
        known_total_frames: None,
        first_packet_anchor: SeekAnchor {
            packet_ts: probed.codec_params.start_ts,
            exact_pcm_frame: 0,
            raw_cursor: probed.codec_params.start_ts,
        },
        first_packet_frames: 0,
        stats: AudioStreamStats::default(),
    };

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
            copy_decoded_interleaved(decoded, &mut init.sample_buf)?;
        if init.sample_rate.is_none() {
            init.sample_rate = Some(rate);
        }
        if frames == 0 {
            continue;
        }
        init.stats.packets_decoded = init.stats.packets_decoded.saturating_add(1);
        init.stats.frames_decoded = init.stats.frames_decoded.saturating_add(frames as u64);
        let pkt_raw_start = init.opus_raw_cursor;
        init.opus_raw_cursor = init.opus_raw_cursor.saturating_add(frames as u64);
        let (trimmed, _trim_front, effective_frames, reached_end) =
            trim_opus_interleaved(interleaved, channels, frames, pkt_raw_start, opus_trim);
        if effective_frames == 0 {
            if reached_end {
                init.eof_reached = true;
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
        if init.ts_origin.is_none() {
            init.ts_origin = Some(pkt_ts);
        }
        init.first_packet_anchor = SeekAnchor {
            packet_ts: pkt_ts,
            exact_pcm_frame: 0,
            raw_cursor: pkt_raw_start,
        };
        init.first_packet_frames = effective_frames as u64;
        append_interleaved_stereo(&mut init.window, trimmed, channels, 0);
        if reached_end {
            init.eof_reached = true;
            init.known_total_frames = Some(effective_frames as u64);
        }
        break;
    }

    Ok(init)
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
        let init = decode_first_packet(&mut probed, detected, limits)?;

        scan_metadata(probed.format.metadata(), &mut probed.loop_tags);
        let rate = init
            .sample_rate
            .ok_or_else(|| MediaError::AudioDecode("missing sample rate".into()))?;
        validate_sample_rate(rate)?;
        if init.window.is_empty() {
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
        let first_frame = [init.window[0], init.window[1]];

        let mut seek_anchors = SeekAnchorTable::new();
        if !ts_matches_frames || !matches!(detected, Some(AudioFormat::Wav)) {
            seek_anchors.maybe_record(
                init.first_packet_anchor.packet_ts,
                0,
                init.first_packet_anchor.raw_cursor,
            );
        }

        let mut loop_hot_cache = LoopHotCache::default();
        if let Some(tag_start) = loop_start_frames {
            let tag_end = loop_length_frames
                .filter(|&len| len > 0)
                .map(|len| tag_start.saturating_add(len));
            loop_hot_cache.configure(tag_start, tag_end, init.known_total_frames);
            loop_hot_cache.maybe_record_start_anchor(
                0,
                init.first_packet_frames,
                init.first_packet_anchor,
            );
            loop_hot_cache.capture_from_window(0, &init.window);
        }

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
            known_total_frames: init.known_total_frames,
            ts_origin: init.ts_origin.unwrap_or(0),
            ts_matches_frames,
            opus_trim,
            opus_raw_cursor: init.opus_raw_cursor,
            sample_buf: init.sample_buf,
            window: init.window,
            window_start_frame: 0,
            window_head_frames: 0,
            eof_reached: init.eof_reached,
            first_frame,
            first_packet_anchor: init.first_packet_anchor,
            first_packet_frames: init.first_packet_frames,
            loop_hot_cache,
            seek_anchors,
            pending_seek: None,
            stats: init.stats,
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

    #[inline]
    fn should_record_seek_anchors(&self) -> bool {
        !self.ts_matches_frames || !matches!(self.detected, Some(AudioFormat::Wav))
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

    /// Cumulative decoding, hot-cache, and seeking statistics for this stream.
    #[inline]
    pub fn stats(&self) -> AudioStreamStats {
        self.stats
    }

    /// Number of stereo frames currently populated in the `LOOPSTART` hot-zone cache (`<= 4096`).
    #[inline]
    pub fn loop_hot_cache_frames(&self) -> usize {
        self.loop_hot_cache.filled_frames()
    }

    /// Current heap allocation size of the `LOOPSTART` hot-zone cache in bytes (`<= 32 KiB`).
    #[inline]
    pub fn loop_hot_cache_bytes(&self) -> usize {
        self.loop_hot_cache.allocated_bytes()
    }

    /// Number of checkpoints currently held in the bounded sparse seek anchor table (`<= 256`).
    #[inline]
    pub fn seek_anchor_count(&self) -> usize {
        self.seek_anchors.len()
    }

    /// Current effective stride (in PCM frames) of the bounded sparse seek anchor table.
    #[inline]
    pub fn seek_anchor_stride(&self) -> u64 {
        self.seek_anchors.stride()
    }

    /// Configure (or tighten) the active loop region `[loop_start, loop_end)` for the bounded
    /// `LOOPSTART` hot-zone cache (at most 4,096 stereo frames / 32 KiB).
    ///
    /// Calling with an unchanged `loop_start` preserves already-captured frames.
    pub fn set_loop_region(&mut self, loop_start: u64, loop_end: Option<u64>) {
        if self.loop_hot_cache.loop_start() != Some(loop_start) {
            self.pending_seek = None;
        }
        self.loop_hot_cache
            .configure(loop_start, loop_end, self.known_total_frames);
        self.loop_hot_cache.maybe_record_start_anchor(
            0,
            self.first_packet_frames,
            self.first_packet_anchor,
        );
        if self.pending_seek.is_none() {
            self.capture_hot_cache_from_window();
        }
    }

    /// Disable the `LOOPSTART` hot-zone cache and release its sample buffer (e.g. for one-shot SE).
    pub fn clear_loop_region(&mut self) {
        self.loop_hot_cache.clear();
        self.pending_seek = None;
    }

    #[inline]
    pub(super) fn window_frames(&self) -> usize {
        self.window.len() / 2
    }

    #[inline]
    pub(super) fn window_end_frame(&self) -> u64 {
        self.window_start_frame + self.window_frames() as u64
    }

    #[inline]
    pub(crate) fn cached_loop_start_sample(&self, frame: u64) -> Option<[f32; 2]> {
        if frame == 0 {
            return Some(self.first_frame);
        }
        self.loop_hot_cache.get_frame(frame)
    }

    #[inline]
    fn frame_in_window(&self, frame: u64) -> Option<[f32; 2]> {
        if frame < self.window_start_frame || frame >= self.window_end_frame() {
            return None;
        }
        let idx = ((frame - self.window_start_frame) as usize) * 2;
        Some([self.window[idx], self.window[idx + 1]])
    }

    #[inline]
    pub(super) fn capture_hot_cache_from_window(&mut self) {
        self.loop_hot_cache
            .capture_from_window(self.window_start_frame, &self.window);
    }

    /// Discard already-consumed frames prior to `keep_from_frame` and compact the sliding
    /// window in place once consumed slack reaches [`STREAM_WINDOW_COMPACT_FRAMES`].
    pub(crate) fn discard_before(&mut self, keep_from_frame: u64) {
        if self.pending_seek.is_some() {
            return;
        }
        self.discard_before_unchecked(keep_from_frame);
    }

    pub(super) fn discard_before_unchecked(&mut self, keep_from_frame: u64) {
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

    pub(super) fn compact_window(&mut self) {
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

    /// Ensure source frame `frame` is decoded and return its stereo sample, or `Ok(None)` if
    /// `frame` is at/beyond stream EOF.
    ///
    /// Serves directly from the `LOOPSTART` hot-zone cache when `frame` is outside the active
    /// sequential sliding window (e.g. immediately after a loop wrap).
    pub(crate) fn ensure_frame(&mut self, frame: u64) -> Result<Option<[f32; 2]>, MediaError> {
        let readable_start = self.window_start_frame + self.window_head_frames as u64;
        if self.pending_seek.is_none() && frame >= readable_start && frame < self.window_end_frame()
        {
            return Ok(self.frame_in_window(frame));
        }

        if let Some(sample) = self.loop_hot_cache.get_frame(frame) {
            self.stats.hot_cache_hits = self.stats.hot_cache_hits.saturating_add(1);
            return Ok(Some(sample));
        }

        if let Some(pending_target) = self.pending_seek.as_ref().map(|p| p.target_frame) {
            if frame >= pending_target
                && frame < pending_target.saturating_add(STREAM_WINDOW_COMPACT_FRAMES as u64)
            {
                self.finish_pending_loop_seek()?;
            } else {
                self.pending_seek = None;
                self.seek_to_frame(frame)?;
            }
        }

        let readable_start = self.window_start_frame + self.window_head_frames as u64;
        if frame < self.window_start_frame {
            self.seek_to_frame(frame)?;
        } else if frame < readable_start {
            self.window_head_frames = (frame - self.window_start_frame) as usize;
            self.capture_hot_cache_from_window();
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

    pub(super) fn mark_eof(&mut self) {
        self.eof_reached = true;
        if self.known_total_frames.is_none() {
            let total = self.window_end_frame();
            self.known_total_frames = Some(total);
            self.loop_hot_cache.clamp_total_frames(total);
        }
    }

    pub(super) fn decode_next_packet(&mut self) -> Result<bool, MediaError> {
        if self.eof_reached {
            return Ok(false);
        }
        let record_anchors = self.should_record_seek_anchors();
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
            let pkt_ts = packet.ts();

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
            self.stats.packets_decoded = self.stats.packets_decoded.saturating_add(1);
            self.stats.frames_decoded = self.stats.frames_decoded.saturating_add(frames as u64);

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

            let anchor = SeekAnchor {
                packet_ts: pkt_ts,
                exact_pcm_frame: cur_end,
                raw_cursor: pkt_raw_start,
            };
            if record_anchors {
                self.seek_anchors
                    .maybe_record(pkt_ts, cur_end, pkt_raw_start);
            }
            self.loop_hot_cache.maybe_record_start_anchor(
                cur_end,
                cur_end.saturating_add(effective_frames as u64),
                anchor,
            );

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
                    self.capture_hot_cache_from_window();
                }
                self.mark_eof();
                return Ok(allowed > 0);
            }

            append_interleaved_stereo(&mut self.window, trimmed, channels, 0);
            self.capture_hot_cache_from_window();
            if reached_end {
                self.mark_eof();
            }
            return Ok(true);
        }
    }

    pub(super) fn reopen_at_start(&mut self) -> Result<(), MediaError> {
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

    /// Position the stream at exact source frame `target_frame`.
    ///
    /// When `target_frame` falls inside the populated `LOOPSTART` hot-zone cache, returns
    /// immediately with zero synchronous seek latency while arming an incremental seek for
    /// `loop_start + 4096` onward (or doing nothing when the entire loop fits in the hot cache).
    /// Otherwise uses primed accurate container seeking with sparse seek anchor recovery and
    /// bounded linear fallback only when the container supports zero random packet seeking.
    pub fn seek_to_frame(&mut self, target_frame: u64) -> Result<(), MediaError> {
        if self.loop_hot_cache.contains_frame(target_frame) {
            if let Some(resume_target) = self.loop_hot_cache.resume_frame_after_cache() {
                self.arm_loop_resume_seek(resume_target);
            } else {
                self.pending_seek = None;
            }
            return Ok(());
        }

        if self.pending_seek.is_none()
            && target_frame >= self.window_start_frame
            && target_frame < self.window_end_frame()
        {
            self.window_head_frames = (target_frame - self.window_start_frame) as usize;
            self.capture_hot_cache_from_window();
            return Ok(());
        }

        self.pending_seek = None;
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

        self.run_sync_seek(target_frame)
    }
}
