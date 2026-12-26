//! Incremental streaming Ogg Theora + optional Vorbis decoder with bounded sliding window,
//! sparse keyframe/audio anchor tables, and loop/seek reload handshaking.

mod anchors;
mod seek;

use std::mem::size_of;

use symphonia::core::codecs::Decoder;
use symphonia::core::formats::Packet as SymphoniaPacket;
use theora_rs::{
    Colorspace, DecoderContext, HeaderParser, Info, OggPacket, PixelFmt, th_decode_packetin,
    th_decode_ycbcr_ref, th_granule_frame,
};

pub use anchors::{KeyframeAnchor, MAX_KEYFRAME_ANCHORS, SparseKeyframeTable};

use anchors::{TheoraStreamIndexer, VorbisStreamIndexer};
use seek::PendingSeekReload;

use crate::ogg::{DemuxedPacket, IncrementalOggParser, OwnedOggPage, StreamingPacketQueue};
use crate::player::{
    DecodeVideoResult, VideoMetadata, append_audio_buffer_stereo, init_vorbis_from_headers,
};
use crate::yuv::{FrameRect, ycbcr_to_rgba};

/// Per-stream compressed buffer high-water mark (`8 MiB`): triggers [`StreamBufferState::BackpressureFull`].
pub const STREAM_BUFFER_HIGH_WATER_BYTES: usize = 8 * 1024 * 1024;

/// Per-stream compressed buffer low-water mark (`2 MiB`): clears backpressure and resumes chunk pulls.
pub const STREAM_BUFFER_LOW_WATER_BYTES: usize = 2 * 1024 * 1024;

/// Buffer readiness state exposed by `ogv_stream_buffer_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum StreamBufferState {
    /// Stream needs more sequential chunks from the producer.
    NeedMoreData = 0,
    /// Headers are ready and buffered data is available for decoding.
    Ready = 1,
    /// Compressed queue reached high-water mark; producer must pause pushing until drained.
    BackpressureFull = 2,
    /// Loop wrap or seek invalidated queued data; producer must reposition to `target_byte_offset`.
    NeedSeekReload = 3,
    /// End-of-stream reached and all buffered packets have been drained.
    Eof = 4,
}

/// Outcome of pushing a chunk or signaling EOF on a [`StreamingOgvPlayer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum StreamPushOutcome {
    /// Input accepted normally (no pending seek completed on this call).
    Ok = 0,
    /// A pending seek reload completed with a decoded RGBA frame ready for presentation.
    SeekFrameReady = 1,
    /// A pending seek reload completed at EOF with no decodable video frame.
    SeekEof = 2,
}

/// Result of calling [`StreamingOgvPlayer::decode_video_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum StreamDecodeVideoResult {
    /// End of video stream reached.
    Eof = 0,
    /// A new video frame was decoded (and converted to RGBA unless `skip_rgba` was true).
    DecodedFrame = 1,
    /// A 0-byte duplicate/dropped frame advanced PTS while keeping previous RGBA pixels unchanged.
    DuplicateFrame = 2,
    /// Streaming decoder requires additional input chunks before the next frame can be decoded.
    NeedMoreData = 3,
}

impl From<DecodeVideoResult> for StreamDecodeVideoResult {
    fn from(res: DecodeVideoResult) -> Self {
        match res {
            DecodeVideoResult::Eof => Self::Eof,
            DecodeVideoResult::DecodedFrame => Self::DecodedFrame,
            DecodeVideoResult::DuplicateFrame => Self::DuplicateFrame,
        }
    }
}

/// Result of calling [`StreamingOgvPlayer::decode_audio`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDecodeAudioResult {
    /// Decoded `n` interleaved stereo `f32` frames (`0` indicates true EOF or no audio track).
    Frames(usize),
    /// Stream is waiting for more chunks or completing a seek reload; not true EOF.
    NeedMoreData,
}

struct StreamingVorbisTrack {
    decoder: Box<dyn Decoder>,
    sample_rate: u32,
    pending_stereo: Vec<f32>,
    pending_offset: usize,
    next_sample_index: u64,
}

/// Bounded streaming Ogg Theora + Vorbis player driven by chunk pushes from JS/host VFS.
pub struct StreamingOgvPlayer {
    total_bytes: u64,
    high_water_bytes: usize,
    low_water_bytes: usize,
    parser: IncrementalOggParser,
    theora_queue: StreamingPacketQueue,
    vorbis_queue: StreamingPacketQueue,
    bos_phase_done: bool,
    eof_reached: bool,
    backpressure_active: bool,

    theora_header_parser: HeaderParser,
    theora_info: Option<Info>,
    vorbis_ident: Option<Vec<u8>>,
    vorbis_setup: Option<Vec<u8>>,
    vorbis_headers_done: bool,
    headers_ready: bool,

    meta: VideoMetadata,
    crop_x: usize,
    crop_y: usize,

    video_decoder: Option<DecoderContext>,
    video_packetno: i64,
    next_frame_index: u64,
    last_video_pts_ms: f64,
    rgba_buf: Vec<u8>,
    has_rgba_frame: bool,

    audio: Option<StreamingVorbisTrack>,
    audio_out_buf: Vec<f32>,
    last_audio_pts_ms: f64,

    theora_indexer: TheoraStreamIndexer,
    vorbis_indexer: VorbisStreamIndexer,
    seek_reload: Option<PendingSeekReload>,
}

impl StreamingOgvPlayer {
    pub fn new(total_bytes: u64) -> Self {
        Self::with_watermarks(
            total_bytes,
            STREAM_BUFFER_HIGH_WATER_BYTES,
            STREAM_BUFFER_LOW_WATER_BYTES,
        )
    }

    pub fn with_watermarks(
        total_bytes: u64,
        high_water_bytes: usize,
        low_water_bytes: usize,
    ) -> Self {
        let clamped_low = low_water_bytes.min(high_water_bytes);
        Self {
            total_bytes,
            high_water_bytes,
            low_water_bytes: clamped_low,
            parser: IncrementalOggParser::new(),
            theora_queue: StreamingPacketQueue::new(),
            vorbis_queue: StreamingPacketQueue::new(),
            bos_phase_done: false,
            eof_reached: false,
            backpressure_active: false,
            theora_header_parser: HeaderParser::new(),
            theora_info: None,
            vorbis_ident: None,
            vorbis_setup: None,
            vorbis_headers_done: false,
            headers_ready: false,
            meta: VideoMetadata {
                width: 0,
                height: 0,
                fps_num: 0,
                fps_den: 1,
                duration_ms: 0.0,
                pixel_fmt: PixelFmt::Reserved,
                colorspace: Colorspace::Unspecified,
                has_audio: false,
                audio_sample_rate: 0,
                audio_channels: 0,
            },
            crop_x: 0,
            crop_y: 0,
            video_decoder: None,
            video_packetno: 0,
            next_frame_index: 0,
            last_video_pts_ms: 0.0,
            rgba_buf: Vec::new(),
            has_rgba_frame: false,
            audio: None,
            audio_out_buf: Vec::new(),
            last_audio_pts_ms: 0.0,
            theora_indexer: TheoraStreamIndexer::new(),
            vorbis_indexer: VorbisStreamIndexer::new(),
            seek_reload: None,
        }
    }

    #[inline]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    #[inline]
    pub const fn headers_ready(&self) -> bool {
        self.headers_ready
    }

    #[inline]
    pub const fn is_seeking(&self) -> bool {
        self.seek_reload.is_some()
    }

    #[inline]
    pub fn metadata(&self) -> VideoMetadata {
        self.meta
    }

    #[inline]
    pub fn last_video_pts_ms(&self) -> f64 {
        self.last_video_pts_ms
    }

    #[inline]
    pub fn next_video_pts_ms(&self) -> f64 {
        self.frame_index_to_ms(self.next_frame_index)
    }

    #[inline]
    pub fn rgba_frame(&self) -> &[u8] {
        &self.rgba_buf
    }

    #[inline]
    pub fn last_audio_pts_ms(&self) -> f64 {
        self.last_audio_pts_ms
    }

    #[inline]
    pub fn audio_pcm(&self) -> &[f32] {
        &self.audio_out_buf
    }

    #[inline]
    pub fn keyframe_anchor_count(&self) -> usize {
        self.theora_indexer.keyframes.len()
    }

    /// Bytes currently held in the compressed sliding window (parser buffer + queued Ogg pages).
    pub fn compressed_buffer_bytes(&self) -> usize {
        self.parser
            .resident_bytes()
            .saturating_add(self.theora_queue.resident_bytes())
            .saturating_add(self.vorbis_queue.resident_bytes())
    }

    /// Total heap bytes currently retained by this streaming player (compressed sliding window,
    /// RGBA frame buffer, audio buffers, pending headers, and sparse anchor tables).
    pub fn resident_bytes(&self) -> usize {
        let header_bytes = self
            .vorbis_ident
            .as_ref()
            .map_or(0, Vec::capacity)
            .saturating_add(self.vorbis_setup.as_ref().map_or(0, Vec::capacity));
        let audio_pending = self.audio.as_ref().map_or(0, |t| {
            t.pending_stereo.capacity().saturating_mul(size_of::<f32>())
        });
        let seek_audio_buf = self
            .seek_reload
            .as_ref()
            .map_or(0, PendingSeekReload::resident_bytes);
        self.compressed_buffer_bytes()
            .saturating_add(header_bytes)
            .saturating_add(self.rgba_buf.capacity())
            .saturating_add(
                self.audio_out_buf
                    .capacity()
                    .saturating_mul(size_of::<f32>()),
            )
            .saturating_add(audio_pending)
            .saturating_add(seek_audio_buf)
            .saturating_add(self.theora_indexer.resident_bytes())
            .saturating_add(self.vorbis_indexer.resident_bytes())
    }

    fn refresh_backpressure(&mut self) {
        let compressed = self.compressed_buffer_bytes();
        if compressed >= self.high_water_bytes {
            self.backpressure_active = true;
        } else if compressed <= self.low_water_bytes {
            self.backpressure_active = false;
        }
    }

    /// Trims stale unconsumed front Vorbis pages when video is advancing without audio consumption
    /// (e.g., browser autoplay-suspended `AudioContext`), preventing unbounded `vorbis_queue`
    /// growth from pinning `BackpressureFull` and deadlocking video decoding.
    ///
    /// Already-indexed Vorbis anchors remain intact so subsequent `audio-sync` / seek reloads
    /// cleanly from the exact target timestamp once audio unlocks.
    fn trim_stale_vorbis_for_video_progress(&mut self) {
        if !self.headers_ready || self.seek_reload.is_some() || self.audio.is_none() {
            return;
        }
        let stale_cap = (self.low_water_bytes / 2).max(64 * 1024);
        if self.vorbis_queue.resident_bytes() <= stale_cap {
            return;
        }
        let video_needs_headroom = !self.theora_queue.has_complete_packet()
            || self.theora_queue.resident_bytes() <= stale_cap
            || self.backpressure_active;
        if !video_needs_headroom {
            return;
        }
        let target = stale_cap / 2;
        if self.vorbis_queue.drop_oldest_pages_until(target) > 0
            && let Some(track) = self.audio.as_mut()
        {
            track.decoder.reset();
            track.pending_stereo.clear();
            track.pending_offset = 0;
        }
    }

    /// Current streaming readiness state for `ogv_stream_buffer_state`.
    pub fn buffer_state(&self) -> StreamBufferState {
        if let Some(reload) = &self.seek_reload {
            if !reload.acknowledged {
                return StreamBufferState::NeedSeekReload;
            }
            if self.eof_reached {
                return StreamBufferState::Eof;
            }
            return StreamBufferState::NeedMoreData;
        }

        if !self.headers_ready {
            if self.eof_reached {
                return StreamBufferState::Eof;
            }
            return if self.backpressure_active {
                StreamBufferState::BackpressureFull
            } else {
                StreamBufferState::NeedMoreData
            };
        }

        let has_video = self.theora_queue.has_complete_packet();
        let has_audio = self.audio.is_none() || self.vorbis_queue.has_complete_packet();
        let compressed = self.compressed_buffer_bytes();
        if self.backpressure_active {
            // Never let hysteresis between low-water and high-water deadlock a starved track while
            // compressed resident bytes are still strictly below the high-water ceiling.
            let track_starved = !self.eof_reached && (!has_video || !has_audio);
            if !(track_starved && compressed < self.high_water_bytes) {
                return StreamBufferState::BackpressureFull;
            }
        }

        if self.eof_reached {
            let has_any =
                has_video || (self.audio.is_some() && self.vorbis_queue.has_complete_packet());
            return if has_any {
                StreamBufferState::Ready
            } else {
                StreamBufferState::Eof
            };
        }

        if !has_video || !has_audio || compressed < self.low_water_bytes {
            StreamBufferState::NeedMoreData
        } else {
            StreamBufferState::Ready
        }
    }

    /// Exact next VFS byte offset required by this stream (reposition offset on `NeedSeekReload`,
    /// otherwise the next sequential byte offset).
    pub fn target_byte_offset(&self) -> u64 {
        if let Some(reload) = &self.seek_reload
            && !reload.acknowledged
        {
            return reload.target_byte_offset;
        }
        self.parser.next_input_byte_offset()
    }

    fn frame_index_to_ms(&self, frame_index: u64) -> f64 {
        if self.meta.fps_num == 0 {
            return 0.0;
        }
        frame_index as f64 * 1000.0 * f64::from(self.meta.fps_den) / f64::from(self.meta.fps_num)
    }

    fn ms_to_frame_index(&self, ms: f64) -> u64 {
        if !ms.is_finite() || ms <= 0.0 || self.meta.fps_num == 0 {
            return 0;
        }
        let raw =
            ((ms * f64::from(self.meta.fps_num)) / (1000.0 * f64::from(self.meta.fps_den))).floor();
        if !raw.is_finite() || raw <= 0.0 {
            return 0;
        }
        let idx = raw as u64;
        let observed = self.theora_indexer.observed_video_frames;
        if self.eof_reached && observed > 0 {
            idx.min(observed - 1)
        } else {
            idx
        }
    }

    fn update_observed_duration(&mut self) {
        let observed = self.theora_indexer.observed_video_frames;
        let video_ms = if observed > 0 && self.meta.fps_num > 0 {
            self.frame_index_to_ms(observed)
        } else {
            0.0
        };
        let audio_ms = match (&self.audio, self.vorbis_indexer.observed_last_granule) {
            (Some(track), gp) if gp > 0 && track.sample_rate > 0 => {
                gp as f64 * 1000.0 / f64::from(track.sample_rate)
            }
            _ => 0.0,
        };
        let duration = video_ms.max(audio_ms);
        if duration > self.meta.duration_ms {
            self.meta.duration_ms = duration;
        }
    }

    /// Consumes a raw chunk of Ogg stream bytes, incrementally parsing pages, initializing headers
    /// once available, indexing sparse keyframe/audio anchors, and advancing any active seek reload.
    pub fn push_chunk(
        &mut self,
        chunk: &[u8],
        quota_headroom: usize,
    ) -> Result<StreamPushOutcome, String> {
        let base_resident = self.resident_bytes();
        if chunk.len() > quota_headroom {
            return Err(format!(
                "OGV memory quota exceeded pushing {} bytes (available {quota_headroom})",
                chunk.len()
            ));
        }

        if let Some(reload) = self.seek_reload.as_mut()
            && !reload.acknowledged
        {
            reload.acknowledged = true;
        }

        self.parser.push_bytes(chunk)?;

        while let Some(page) = self.parser.next_page()? {
            if !page.is_bos() {
                self.bos_phase_done = true;
                if self.parser.theora_serial().is_none() {
                    return Err("no Ogg Theora logical bitstream found".to_string());
                }
            }
            self.route_page(page, base_resident, quota_headroom)?;
            if !self.headers_ready {
                self.advance_header_handshake(base_resident, quota_headroom)?;
            }
        }

        let outcome = if self.seek_reload.is_some() {
            self.advance_seek_reload()?
        } else {
            StreamPushOutcome::Ok
        };

        self.refresh_backpressure();
        Ok(outcome)
    }

    /// Signals that the producer reached the end of the underlying VFS file.
    pub fn set_eof(&mut self, quota_headroom: usize) -> Result<StreamPushOutcome, String> {
        let base_resident = self.resident_bytes();
        self.eof_reached = true;
        self.bos_phase_done = true;

        if !self.headers_ready {
            if !self.theora_header_parser.is_ready() {
                return Err("incomplete Ogg Theora header sequence at EOF".to_string());
            }
            self.finalize_headers(base_resident, quota_headroom)?;
        }

        self.update_observed_duration();
        let outcome = if self.seek_reload.is_some() {
            self.advance_seek_reload()?
        } else {
            StreamPushOutcome::Ok
        };
        self.refresh_backpressure();
        Ok(outcome)
    }

    fn route_page(
        &mut self,
        page: OwnedOggPage,
        base_resident: usize,
        quota_headroom: usize,
    ) -> Result<(), String> {
        let serial = page.serial;
        let seek_half_cap = (self.high_water_bytes / 2).max(64 * 1024);
        if Some(serial) == self.parser.theora_serial() {
            if let Some(info) = self.theora_info.as_ref() {
                self.theora_indexer.index_page(&page, info);
            }
            if !self.should_accept_video_page(&page) {
                return Ok(());
            }
            if self
                .seek_reload
                .as_ref()
                .is_some_and(|r| r.video.is_none() && r.audio.is_some())
                && self
                    .theora_queue
                    .resident_bytes()
                    .saturating_add(page.resident_bytes())
                    > seek_half_cap
            {
                return Ok(());
            }
            self.ensure_page_quota(&page, base_resident, quota_headroom)?;
            self.theora_queue.push_page(page);
        } else if Some(serial) == self.parser.vorbis_serial() {
            if self.vorbis_headers_done {
                self.vorbis_indexer.index_page(&page);
            }
            if !self.should_accept_audio_page(&page) {
                return Ok(());
            }
            if self
                .seek_reload
                .as_ref()
                .is_some_and(|r| r.audio.is_none() && r.video.is_some())
                && self
                    .vorbis_queue
                    .resident_bytes()
                    .saturating_add(page.resident_bytes())
                    > seek_half_cap
            {
                return Ok(());
            }
            self.ensure_page_quota(&page, base_resident, quota_headroom)?;
            self.vorbis_queue.push_page(page);
        }
        Ok(())
    }

    fn ensure_page_quota(
        &self,
        page: &OwnedOggPage,
        base_resident: usize,
        quota_headroom: usize,
    ) -> Result<(), String> {
        let projected = self
            .resident_bytes()
            .saturating_add(page.resident_bytes())
            .saturating_sub(base_resident);
        if projected > quota_headroom {
            return Err(format!(
                "OGV memory quota exceeded buffering Ogg page ({projected} > {quota_headroom})"
            ));
        }
        Ok(())
    }

    fn advance_header_handshake(
        &mut self,
        base_resident: usize,
        quota_headroom: usize,
    ) -> Result<(), String> {
        if self.theora_info.is_none() {
            while let Some(pkt) = self.theora_queue.next_packet() {
                let op = OggPacket {
                    packet: pkt.data,
                    b_o_s: pkt.b_o_s,
                    e_o_s: pkt.e_o_s,
                    granulepos: pkt.granulepos,
                    packetno: self.video_packetno,
                };
                self.video_packetno += 1;
                self.theora_header_parser
                    .push(&op)
                    .map_err(|err| format!("theora header parse error: {err}"))?;
                if self.theora_header_parser.is_ready() {
                    let info = self.theora_header_parser.info.clone();
                    self.theora_indexer.mark_headers_seen();
                    self.theora_info = Some(info);
                    self.index_remaining_front_theora_page();
                    break;
                }
            }
        }

        if self.parser.vorbis_serial().is_some() && !self.vorbis_headers_done {
            self.consume_vorbis_headers();
        }

        let vorbis_ready =
            self.parser.vorbis_serial().is_none() || self.vorbis_headers_done || self.eof_reached;
        if self.theora_info.is_some() && self.bos_phase_done && vorbis_ready {
            self.finalize_headers(base_resident, quota_headroom)?;
        }
        Ok(())
    }

    fn index_remaining_front_theora_page(&mut self) {
        let Some(info) = self.theora_info.as_ref() else {
            return;
        };
        let Some(page) = self.theora_queue.front_page() else {
            return;
        };
        let start_seg = self.theora_queue.front_seg_idx();
        let start_body_pos = self.theora_queue.front_body_pos();
        let skipped_before = page.segments[..start_seg]
            .iter()
            .filter(|&&b| b < 255)
            .count();
        let page_clone = page.clone();
        self.theora_indexer.index_page_from(
            &page_clone,
            info,
            start_seg,
            start_body_pos,
            skipped_before,
        );
    }

    fn consume_vorbis_headers(&mut self) {
        while let Some(pkt) = self.vorbis_queue.next_packet() {
            if pkt.data.len() >= 7 && &pkt.data[1..7] == b"vorbis" {
                match pkt.data[0] {
                    0x01 => self.vorbis_ident = Some(pkt.data),
                    0x05 => {
                        self.vorbis_setup = Some(pkt.data);
                        self.vorbis_headers_done = true;
                        break;
                    }
                    _ => {}
                }
            } else {
                self.vorbis_ident = None;
                self.vorbis_setup = None;
                self.vorbis_headers_done = true;
                break;
            }
        }
    }

    fn finalize_headers(
        &mut self,
        base_resident: usize,
        quota_headroom: usize,
    ) -> Result<(), String> {
        let Some(info) = self.theora_info.clone() else {
            return Err("incomplete Ogg Theora header sequence".to_string());
        };
        if info.pixel_fmt == PixelFmt::Reserved {
            return Err("unsupported reserved Theora pixel format".to_string());
        }
        let width = if info.pic_width > 0 {
            info.pic_width
        } else {
            info.frame_width
        };
        let height = if info.pic_height > 0 {
            info.pic_height
        } else {
            info.frame_height
        };
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(format!("invalid Theora video dimensions: {width}x{height}"));
        }
        let rgba_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "video frame buffer size overflow".to_string())?;

        let current_delta = self.resident_bytes().saturating_sub(base_resident);
        if current_delta.saturating_add(rgba_len) > quota_headroom {
            return Err(format!(
                "OGV memory quota exceeded allocating {rgba_len} byte RGBA buffer (available {})",
                quota_headroom.saturating_sub(current_delta)
            ));
        }
        let mut rgba_buf = Vec::new();
        rgba_buf
            .try_reserve_exact(rgba_len)
            .map_err(|_| format!("failed to allocate {rgba_len} bytes for OGV RGBA frame"))?;
        rgba_buf.resize(rgba_len, 0);

        let video_decoder = self
            .theora_header_parser
            .decoder()
            .map_err(|err| format!("theora decoder init error: {err}"))?;

        let ident = self.vorbis_ident.take();
        let setup = self.vorbis_setup.take();
        let audio = match (ident, setup) {
            (Some(id), Some(st)) => {
                init_vorbis_from_headers(&id, &st)
                    .ok()
                    .map(|(decoder, sample_rate)| StreamingVorbisTrack {
                        decoder,
                        sample_rate,
                        pending_stereo: Vec::new(),
                        pending_offset: 0,
                        next_sample_index: 0,
                    })
            }
            _ => None,
        };

        let (has_audio, audio_sample_rate, audio_channels) = match &audio {
            Some(track) => (true, track.sample_rate, 2),
            None => (false, 0, 0),
        };
        let fps_num = info.fps_numerator.max(1);
        let fps_den = info.fps_denominator.max(1);

        self.meta = VideoMetadata {
            width,
            height,
            fps_num,
            fps_den,
            duration_ms: 0.0,
            pixel_fmt: info.pixel_fmt,
            colorspace: info.colorspace,
            has_audio,
            audio_sample_rate,
            audio_channels,
        };
        self.crop_x = info.pic_x as usize;
        self.crop_y = info.pic_y as usize;
        self.rgba_buf = rgba_buf;
        self.video_decoder = Some(video_decoder);
        self.audio = audio;
        self.headers_ready = true;
        self.update_observed_duration();
        Ok(())
    }

    fn convert_current_frame_to_rgba(&mut self) -> Result<(), String> {
        let Some(decoder) = self.video_decoder.as_ref() else {
            return Err("theora decoder not initialized".to_string());
        };
        let ycbcr = th_decode_ycbcr_ref(decoder)
            .map_err(|err| format!("theora ycbcr read error: {err}"))?;
        ycbcr_to_rgba(
            &ycbcr,
            self.meta.pixel_fmt,
            self.meta.colorspace,
            FrameRect {
                crop_x: self.crop_x,
                crop_y: self.crop_y,
                width: self.meta.width as usize,
                height: self.meta.height as usize,
            },
            &mut self.rgba_buf,
        )?;
        self.has_rgba_frame = true;
        Ok(())
    }

    fn decode_one_video_packet(
        &mut self,
        pkt: DemuxedPacket,
        skip_rgba: bool,
    ) -> Result<DecodeVideoResult, String> {
        let pts_ms = self.frame_index_to_ms(self.next_frame_index);
        let mut next_idx = self.next_frame_index.saturating_add(1);
        let is_empty = pkt.data.is_empty();
        let op = OggPacket {
            packet: pkt.data,
            b_o_s: pkt.b_o_s,
            e_o_s: pkt.e_o_s,
            granulepos: pkt.granulepos,
            packetno: self.video_packetno,
        };
        self.video_packetno += 1;

        let has_decoded = {
            let Some(decoder) = self.video_decoder.as_mut() else {
                return Err("theora decoder not initialized".to_string());
            };
            if pkt.granulepos >= 0 {
                let gp_frame = th_granule_frame(&decoder.info, pkt.granulepos);
                if gp_frame >= 0 {
                    let gp_end = (gp_frame as u64).saturating_add(1);
                    if gp_end > next_idx {
                        next_idx = gp_end;
                    }
                }
            }
            if !is_empty {
                decoder.frame_available = false;
            }
            th_decode_packetin(decoder, &op)
                .map_err(|err| format!("theora decode error: {err}"))?;
            decoder.has_decoded_frame()
        };

        self.next_frame_index = next_idx;
        self.last_video_pts_ms = pts_ms;

        if is_empty {
            if self.has_rgba_frame || skip_rgba {
                return Ok(DecodeVideoResult::DuplicateFrame);
            }
            if has_decoded {
                self.convert_current_frame_to_rgba()?;
                return Ok(DecodeVideoResult::DecodedFrame);
            }
            return Ok(DecodeVideoResult::DuplicateFrame);
        }

        if !skip_rgba && has_decoded {
            self.convert_current_frame_to_rgba()?;
        }
        Ok(DecodeVideoResult::DecodedFrame)
    }

    /// Decodes the next video presentation frame from the streaming queue, freeing consumed pages
    /// immediately and refreshing backpressure state.
    pub fn decode_video_frame(
        &mut self,
        skip_rgba: bool,
    ) -> Result<StreamDecodeVideoResult, String> {
        if !self.headers_ready || self.seek_reload.is_some() {
            return Ok(StreamDecodeVideoResult::NeedMoreData);
        }
        while let Some(pkt) = self.theora_queue.next_packet() {
            if !pkt.data.is_empty() && (pkt.data[0] & 0x80) != 0 {
                continue;
            }
            let res = self.decode_one_video_packet(pkt, skip_rgba)?;
            self.trim_stale_vorbis_for_video_progress();
            self.refresh_backpressure();
            return Ok(StreamDecodeVideoResult::from(res));
        }
        self.trim_stale_vorbis_for_video_progress();
        self.refresh_backpressure();
        if self.eof_reached {
            Ok(StreamDecodeVideoResult::Eof)
        } else {
            Ok(StreamDecodeVideoResult::NeedMoreData)
        }
    }

    /// Decodes up to `max_frames` interleaved stereo `f32` audio frames, freeing consumed Vorbis
    /// pages immediately and returning `NeedMoreData` if more chunks are required before EOF.
    pub fn decode_audio(&mut self, max_frames: usize) -> Result<StreamDecodeAudioResult, String> {
        self.audio_out_buf.clear();
        if max_frames == 0 {
            return Ok(StreamDecodeAudioResult::Frames(0));
        }
        if !self.headers_ready || self.seek_reload.is_some() {
            return Ok(StreamDecodeAudioResult::NeedMoreData);
        }
        let Some(track) = self.audio.as_mut() else {
            return Ok(StreamDecodeAudioResult::Frames(0));
        };

        self.last_audio_pts_ms =
            track.next_sample_index as f64 * 1000.0 / f64::from(track.sample_rate);
        let max_samples = max_frames.saturating_mul(2);
        self.audio_out_buf
            .try_reserve(max_samples)
            .map_err(|_| format!("failed to reserve {max_samples} OGV audio output samples"))?;

        while self.audio_out_buf.len() < max_samples {
            if track.pending_offset < track.pending_stereo.len() {
                let avail = track.pending_stereo.len() - track.pending_offset;
                let take = avail.min(max_samples - self.audio_out_buf.len());
                self.audio_out_buf.extend_from_slice(
                    &track.pending_stereo[track.pending_offset..track.pending_offset + take],
                );
                track.pending_offset += take;
                if track.pending_offset >= track.pending_stereo.len() {
                    track.pending_stereo.clear();
                    track.pending_offset = 0;
                }
                continue;
            }

            let Some(pkt) = self.vorbis_queue.next_packet() else {
                break;
            };
            if pkt.data.is_empty() || (pkt.data[0] & 1) != 0 {
                continue;
            }
            let sym_pkt = SymphoniaPacket::new_from_slice(0, 0, 0, &pkt.data);
            if let Ok(buf) = track.decoder.decode(&sym_pkt) {
                append_audio_buffer_stereo(&buf, &mut track.pending_stereo);
            }
        }

        let frames_written = self.audio_out_buf.len() / 2;
        track.next_sample_index = track
            .next_sample_index
            .saturating_add(frames_written as u64);
        self.refresh_backpressure();

        if frames_written == 0 && !self.eof_reached {
            Ok(StreamDecodeAudioResult::NeedMoreData)
        } else {
            Ok(StreamDecodeAudioResult::Frames(frames_written))
        }
    }
}
