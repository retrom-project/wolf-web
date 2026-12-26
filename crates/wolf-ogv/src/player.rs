//! Stateful Ogg Theora + optional Vorbis decoder with keyframe/sample seeking.

use std::mem::size_of;

use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{CODEC_TYPE_VORBIS, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::Packet as SymphoniaPacket;
use theora_rs::{
    Colorspace, DecoderContext, HeaderParser, OggPacket, PixelFmt, th_decode_packetin,
    th_decode_ycbcr_ref, th_granule_frame,
};

use crate::ogg::{
    KeyframeEntry, OggIndex, OggPageRef, OggStreamCursor, index_theora_keyframes, scan_ogg,
};
use crate::yuv::{FrameRect, ycbcr_to_rgba};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeVideoResult {
    /// End of video stream reached.
    Eof = 0,
    /// A new video frame was decoded (and converted to RGBA unless `skip_rgba` was true).
    DecodedFrame = 1,
    /// A 0-byte duplicate/dropped frame advanced PTS while keeping previous RGBA pixels unchanged.
    DuplicateFrame = 2,
    /// Streaming decoder requires additional input chunks before the next frame can be decoded.
    NeedMoreData = 3,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoMetadata {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub duration_ms: f64,
    pub pixel_fmt: PixelFmt,
    pub colorspace: Colorspace,
    pub has_audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u32,
}

struct VorbisTrack {
    decoder: Box<dyn Decoder>,
    cursor: OggStreamCursor,
    first_data_page_idx: usize,
    sample_rate: u32,
    /// Interleaved stereo (`L, R`) f32 samples decoded from Vorbis but not yet consumed.
    pending_stereo: Vec<f32>,
    pending_offset: usize,
    /// Next stereo frame sample index to be returned by `decode_audio`.
    next_sample_index: u64,
}

pub struct OgvPlayer {
    data: Vec<u8>,
    index: OggIndex,
    meta: VideoMetadata,
    crop_x: usize,
    crop_y: usize,

    video_decoder: DecoderContext,
    video_cursor: OggStreamCursor,
    video_packetno: i64,
    next_frame_index: u64,
    last_video_pts_ms: f64,
    rgba_buf: Vec<u8>,
    has_rgba_frame: bool,

    audio: Option<VorbisTrack>,
    audio_out_buf: Vec<f32>,
    last_audio_pts_ms: f64,
}

impl OgvPlayer {
    pub fn open(data: Vec<u8>) -> Result<Self, String> {
        Self::open_with_memory_limit(data, usize::MAX)
    }

    pub(crate) fn open_with_memory_limit(data: Vec<u8>, max_bytes: usize) -> Result<Self, String> {
        let mut index = scan_ogg(&data)?;

        // Parse the 3 Theora header packets from the video stream.
        let mut video_cursor = OggStreamCursor::new();
        let mut parser = HeaderParser::new();
        let mut video_packetno = 0i64;
        while let Some(pkt) = video_cursor.next_packet(&data, &index.theora_pages) {
            let op = OggPacket {
                packet: pkt.data,
                b_o_s: pkt.b_o_s,
                e_o_s: pkt.e_o_s,
                granulepos: pkt.granulepos,
                packetno: video_packetno,
            };
            video_packetno += 1;
            parser
                .push(&op)
                .map_err(|err| format!("theora header parse error: {err}"))?;
            if parser.is_ready() {
                break;
            }
        }
        if !parser.is_ready() {
            return Err("incomplete Ogg Theora header sequence".to_string());
        }

        let info = parser.info.clone();
        let (video_keyframes, total_video_frames) =
            index_theora_keyframes(&data, &index.theora_pages, &info);
        index.video_keyframes = video_keyframes;
        index.total_video_frames = total_video_frames;
        let video_decoder = parser
            .decoder()
            .map_err(|err| format!("theora decoder init error: {err}"))?;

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
        let fps_num = info.fps_numerator.max(1);
        let fps_den = info.fps_denominator.max(1);
        let crop_x = info.pic_x as usize;
        let crop_y = info.pic_y as usize;

        // Parse optional Vorbis audio stream (degrade gracefully to silent video if malformed).
        let audio = if !index.vorbis_pages.is_empty() {
            init_vorbis_track(&data, &index.vorbis_pages).ok()
        } else {
            None
        };

        let video_duration_ms = if index.total_video_frames > 0 {
            index.total_video_frames as f64 * 1000.0 * f64::from(fps_den) / f64::from(fps_num)
        } else {
            0.0
        };
        let audio_duration_ms = match (&audio, index.last_vorbis_granule) {
            (Some(track), gp) if gp > 0 && track.sample_rate > 0 => {
                gp as f64 * 1000.0 / f64::from(track.sample_rate)
            }
            _ => 0.0,
        };
        let duration_ms = video_duration_ms.max(audio_duration_ms);

        let (has_audio, audio_sample_rate, audio_channels) = match &audio {
            Some(track) => (true, track.sample_rate, 2),
            None => (false, 0, 0),
        };

        let meta = VideoMetadata {
            width,
            height,
            fps_num,
            fps_den,
            duration_ms,
            pixel_fmt: info.pixel_fmt,
            colorspace: info.colorspace,
            has_audio,
            audio_sample_rate,
            audio_channels,
        };

        let rgba_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "video frame buffer size overflow".to_string())?;

        let index_bytes = compute_index_bytes(&index);
        let projected_bytes = data
            .capacity()
            .saturating_add(rgba_len)
            .saturating_add(index_bytes);
        if projected_bytes > max_bytes {
            return Err(format!(
                "OGV memory quota exceeded: buffered player requires {projected_bytes} bytes (available {max_bytes})"
            ));
        }

        let mut rgba_buf = Vec::new();
        rgba_buf
            .try_reserve_exact(rgba_len)
            .map_err(|_| format!("failed to allocate {rgba_len} bytes for OGV RGBA frame"))?;
        rgba_buf.resize(rgba_len, 0);

        Ok(Self {
            data,
            index,
            meta,
            crop_x,
            crop_y,
            video_decoder,
            video_cursor,
            video_packetno,
            next_frame_index: 0,
            last_video_pts_ms: 0.0,
            rgba_buf,
            has_rgba_frame: false,
            audio,
            audio_out_buf: Vec::new(),
            last_audio_pts_ms: 0.0,
        })
    }

    /// Total heap bytes currently retained by this buffered player (`data`, page/keyframe index,
    /// decoded RGBA frame buffer, and audio PCM buffers).
    pub fn resident_bytes(&self) -> usize {
        let audio_pending = self.audio.as_ref().map_or(0, |t| {
            t.pending_stereo.capacity().saturating_mul(size_of::<f32>())
        });
        self.data
            .capacity()
            .saturating_add(compute_index_bytes(&self.index))
            .saturating_add(self.rgba_buf.capacity())
            .saturating_add(
                self.audio_out_buf
                    .capacity()
                    .saturating_mul(size_of::<f32>()),
            )
            .saturating_add(audio_pending)
    }

    #[inline]
    pub fn metadata(&self) -> VideoMetadata {
        self.meta
    }

    #[inline]
    pub fn total_video_frames(&self) -> u64 {
        self.index.total_video_frames
    }

    #[inline]
    pub fn keyframe_count(&self) -> usize {
        self.index.video_keyframes.len()
    }

    #[inline]
    pub fn last_video_pts_ms(&self) -> f64 {
        self.last_video_pts_ms
    }

    /// Presentation timestamp (ms) of the next video frame to be decoded (accounts for
    /// `DUP_COUNT` granulepos spans on the current frame).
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

    fn frame_index_to_ms(&self, frame_index: u64) -> f64 {
        frame_index as f64 * 1000.0 * f64::from(self.meta.fps_den) / f64::from(self.meta.fps_num)
    }

    fn ms_to_frame_index(&self, ms: f64) -> u64 {
        if !ms.is_finite() || ms <= 0.0 {
            return 0;
        }
        let raw =
            ((ms * f64::from(self.meta.fps_num)) / (1000.0 * f64::from(self.meta.fps_den))).floor();
        if !raw.is_finite() || raw <= 0.0 {
            return 0;
        }
        let idx = raw as u64;
        if self.index.total_video_frames > 0 {
            idx.min(self.index.total_video_frames - 1)
        } else {
            idx
        }
    }

    fn convert_current_frame_to_rgba(&mut self) -> Result<(), String> {
        let ycbcr = th_decode_ycbcr_ref(&self.video_decoder)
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

    /// Decodes the next video presentation frame.
    ///
    /// When `skip_rgba` is true, updates Theora inter-frame reference buffers without spending
    /// CPU on YUV->RGBA conversion (ideal for catch-up frame dropping).
    pub fn decode_video_frame(&mut self, skip_rgba: bool) -> Result<DecodeVideoResult, String> {
        while let Some(pkt) = self
            .video_cursor
            .next_packet(&self.data, &self.index.theora_pages)
        {
            if !pkt.data.is_empty() && (pkt.data[0] & 0x80) != 0 {
                // Skip header packets if encountered after a reset to page 0.
                continue;
            }
            let pts_ms = self.frame_index_to_ms(self.next_frame_index);
            let mut next_idx = self.next_frame_index.saturating_add(1);
            if pkt.granulepos >= 0 {
                let gp_frame = th_granule_frame(&self.video_decoder.info, pkt.granulepos);
                if gp_frame >= 0 {
                    let gp_end = (gp_frame as u64).saturating_add(1);
                    if gp_end > next_idx {
                        next_idx = gp_end;
                    }
                }
            }
            self.next_frame_index = next_idx;
            self.last_video_pts_ms = pts_ms;

            let is_empty = pkt.data.is_empty();
            let op = OggPacket {
                packet: pkt.data,
                b_o_s: pkt.b_o_s,
                e_o_s: pkt.e_o_s,
                granulepos: pkt.granulepos,
                packetno: self.video_packetno,
            };
            self.video_packetno += 1;

            if !is_empty {
                self.video_decoder.frame_available = false;
            }
            th_decode_packetin(&mut self.video_decoder, &op)
                .map_err(|err| format!("theora decode error: {err}"))?;

            if is_empty {
                if self.has_rgba_frame || skip_rgba {
                    return Ok(DecodeVideoResult::DuplicateFrame);
                }
                if self.video_decoder.has_decoded_frame() {
                    self.convert_current_frame_to_rgba()?;
                    return Ok(DecodeVideoResult::DecodedFrame);
                }
                return Ok(DecodeVideoResult::DuplicateFrame);
            }

            if !skip_rgba && self.video_decoder.has_decoded_frame() {
                self.convert_current_frame_to_rgba()?;
            }
            return Ok(DecodeVideoResult::DecodedFrame);
        }
        Ok(DecodeVideoResult::Eof)
    }

    /// Seeks the video decoder to the presentation frame at `target_ms` using the prebuilt
    /// keyframe page index, decoding from the nearest preceding keyframe up to `target_frame`
    /// and converting only the final target frame to RGBA.
    pub fn seek_video_ms(&mut self, target_ms: f64) -> Result<bool, String> {
        let target_frame = self.ms_to_frame_index(target_ms);

        // Locate the latest keyframe at or before `target_frame`.
        let kf = if self.index.video_keyframes.is_empty() {
            None
        } else {
            let pos = self
                .index
                .video_keyframes
                .partition_point(|entry| entry.frame_index <= target_frame);
            if pos > 0 {
                Some(self.index.video_keyframes[pos - 1])
            } else {
                Some(self.index.video_keyframes[0])
            }
        };

        if let Some(kf) = kf {
            self.video_cursor
                .seek_to_page(kf.page_idx, &self.index.theora_pages);
            for _ in 0..kf.skip_packets {
                if self
                    .video_cursor
                    .next_packet(&self.data, &self.index.theora_pages)
                    .is_none()
                {
                    break;
                }
            }
            self.next_frame_index = kf.frame_index;
        } else {
            self.video_cursor.seek_to_page(0, &self.index.theora_pages);
            self.next_frame_index = 0;
        }

        self.has_rgba_frame = false;
        self.video_decoder.frame_available = false;
        let mut decoded_any = false;
        let mut converted_target = false;

        while self.next_frame_index <= target_frame {
            // Look ahead? Since `decode_video_frame` advances `next_frame_index` to the END
            // of this frame (which may span >1 frame intervals if libtheora used DUP_COUNT),
            // convert to RGBA on the frame that starts at `target_frame`, and if a DUP_COUNT
            // frame overshoots `target_frame`, the fallback conversion right after the loop
            // converts that held frame!
            let is_exact_target = self.next_frame_index == target_frame;
            match self.decode_video_frame(!is_exact_target)? {
                DecodeVideoResult::Eof | DecodeVideoResult::NeedMoreData => break,
                DecodeVideoResult::DecodedFrame => {
                    decoded_any = true;
                    if is_exact_target {
                        converted_target = true;
                    }
                }
                DecodeVideoResult::DuplicateFrame => {
                    decoded_any = true;
                }
            }
        }

        // If `target_frame` was a 0-byte duplicate frame (or stream ended early after skipped
        // frames), convert the decoder's last reference frame so the caller always gets valid RGBA.
        if decoded_any && !converted_target && self.video_decoder.has_decoded_frame() {
            self.convert_current_frame_to_rgba()?;
        }

        Ok(self.has_rgba_frame)
    }

    /// Decodes up to `max_frames` interleaved stereo (`L, R`) `f32` audio frames into
    /// `self.audio_out_buf` and returns the number of stereo frames written (`0` = EOF or no audio).
    pub fn decode_audio(&mut self, max_frames: usize) -> Result<usize, String> {
        self.audio_out_buf.clear();
        if max_frames == 0 {
            return Ok(0);
        }
        let Some(track) = self.audio.as_mut() else {
            return Ok(0);
        };

        self.last_audio_pts_ms =
            track.next_sample_index as f64 * 1000.0 / f64::from(track.sample_rate);
        let max_samples = max_frames.saturating_mul(2);
        self.audio_out_buf.reserve(max_samples);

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

            let Some(pkt) = track
                .cursor
                .next_packet(&self.data, &self.index.vorbis_pages)
            else {
                break;
            };
            if pkt.data.is_empty() || (pkt.data[0] & 1) != 0 {
                // Skip Vorbis header packets (odd first byte).
                continue;
            }
            let sym_pkt = SymphoniaPacket::new_from_slice(0, 0, 0, &pkt.data);
            // Tolerate isolated corrupt packets cleanly like native players.
            if let Ok(buf) = track.decoder.decode(&sym_pkt) {
                append_audio_buffer_stereo(&buf, &mut track.pending_stereo);
            }
        }

        let frames_written = self.audio_out_buf.len() / 2;
        track.next_sample_index = track
            .next_sample_index
            .saturating_add(frames_written as u64);
        Ok(frames_written)
    }

    /// Seeks the Vorbis audio stream to `target_ms` with sample-exact alignment and clean
    /// overlap-add priming.
    pub fn seek_audio_ms(&mut self, target_ms: f64) -> Result<(), String> {
        let Some(track) = self.audio.as_mut() else {
            return Ok(());
        };
        let pages = &self.index.vorbis_pages;
        track.decoder.reset();
        track.pending_stereo.clear();
        track.pending_offset = 0;

        if !target_ms.is_finite() || target_ms <= 0.0 {
            track.cursor.seek_to_page(track.first_data_page_idx, pages);
            track.next_sample_index = 0;
            self.last_audio_pts_ms = 0.0;
            return Ok(());
        }

        let target_sample = ((target_ms * f64::from(track.sample_rate)) / 1000.0).round() as u64;

        // Binary search for the first data page whose granulepos reaches `target_sample`.
        let search_slice = &pages[track.first_data_page_idx..];
        let rel = search_slice
            .partition_point(|p| p.granulepos < 0 || (p.granulepos as u64) < target_sample);
        let landing_idx = track.first_data_page_idx + rel;
        if landing_idx >= pages.len() {
            // Seeking past audio EOF: park cursor at EOF.
            track.cursor.seek_to_page(pages.len(), pages);
            track.next_sample_index = target_sample;
            self.last_audio_pts_ms = target_ms;
            return Ok(());
        }

        // Back up 2 pages before `landing_idx` so Vorbis overlap-add windowing primes cleanly.
        let prime_idx = landing_idx.saturating_sub(2).max(track.first_data_page_idx);
        track.cursor.seek_to_page(prime_idx, pages);

        let mut page_stereo = Vec::new();
        while let Some(pkt) = track.cursor.next_packet(&self.data, pages) {
            if pkt.data.is_empty() || (pkt.data[0] & 1) != 0 {
                continue;
            }
            let sym_pkt = SymphoniaPacket::new_from_slice(0, 0, 0, &pkt.data);
            if let Ok(buf) = track.decoder.decode(&sym_pkt) {
                append_audio_buffer_stereo(&buf, &mut page_stereo);
            }
            if pkt.granulepos >= 0 {
                let page_end = pkt.granulepos as u64;
                if page_end >= target_sample {
                    let produced_frames = (page_stereo.len() / 2) as u64;
                    let page_start = page_end.saturating_sub(produced_frames);
                    let skip_frames = target_sample
                        .saturating_sub(page_start)
                        .min(produced_frames);
                    let skip_samples = (skip_frames as usize) * 2;
                    if skip_samples < page_stereo.len() {
                        track
                            .pending_stereo
                            .extend_from_slice(&page_stereo[skip_samples..]);
                    }
                    track.next_sample_index = target_sample;
                    self.last_audio_pts_ms =
                        target_sample as f64 * 1000.0 / f64::from(track.sample_rate);
                    return Ok(());
                }
                page_stereo.clear();
            }
        }

        track.next_sample_index = target_sample;
        self.last_audio_pts_ms = target_ms;
        Ok(())
    }
}

fn compute_index_bytes(index: &OggIndex) -> usize {
    index
        .theora_pages
        .capacity()
        .saturating_mul(size_of::<OggPageRef>())
        .saturating_add(
            index
                .vorbis_pages
                .capacity()
                .saturating_mul(size_of::<OggPageRef>()),
        )
        .saturating_add(
            index
                .video_keyframes
                .capacity()
                .saturating_mul(size_of::<KeyframeEntry>()),
        )
}

fn init_vorbis_track(data: &[u8], pages: &[OggPageRef]) -> Result<VorbisTrack, String> {
    let mut cursor = OggStreamCursor::new();
    let mut ident: Option<Vec<u8>> = None;
    let mut setup: Option<Vec<u8>> = None;

    while let Some(pkt) = cursor.next_packet(data, pages) {
        if pkt.data.len() >= 7 && &pkt.data[1..7] == b"vorbis" {
            match pkt.data[0] {
                0x01 => {
                    ident = Some(pkt.data);
                }
                0x05 => {
                    setup = Some(pkt.data);
                    break;
                }
                // 0x03 comment header and any unknown header packets are skipped.
                _ => {}
            }
        } else if ident.is_some() && setup.is_some() {
            break;
        }
    }

    let ident = ident.ok_or_else(|| "missing Vorbis ident header".to_string())?;
    let setup = setup.ok_or_else(|| "missing Vorbis setup header".to_string())?;
    let (decoder, sample_rate) = init_vorbis_from_headers(&ident, &setup)?;
    let first_data_page_idx = cursor.current_page_idx().min(pages.len());

    Ok(VorbisTrack {
        decoder,
        cursor,
        first_data_page_idx,
        sample_rate,
        pending_stereo: Vec::new(),
        pending_offset: 0,
        next_sample_index: 0,
    })
}

pub(crate) fn init_vorbis_from_headers(
    ident: &[u8],
    setup: &[u8],
) -> Result<(Box<dyn Decoder>, u32), String> {
    if ident.len() < 30 {
        return Err("truncated Vorbis ident header".to_string());
    }
    let Ok(rate_bytes) = ident[12..16].try_into() else {
        return Err("truncated Vorbis ident header".to_string());
    };
    let sample_rate = u32::from_le_bytes(rate_bytes);
    if sample_rate == 0 {
        return Err("invalid Vorbis sample rate 0".to_string());
    }

    let mut extra_data = Vec::new();
    extra_data
        .try_reserve_exact(ident.len().saturating_add(setup.len()))
        .map_err(|_| "vorbis header buffer allocation failed".to_string())?;
    extra_data.extend_from_slice(ident);
    extra_data.extend_from_slice(setup);

    let mut params = CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_VORBIS)
        .with_sample_rate(sample_rate)
        .with_extra_data(extra_data.into_boxed_slice());

    let decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|err| format!("vorbis decoder init failed: {err}"))?;

    Ok((decoder, sample_rate))
}

pub(crate) fn append_audio_buffer_stereo(buf: &AudioBufferRef<'_>, out: &mut Vec<f32>) {
    match buf {
        AudioBufferRef::F32(ab) => {
            let frames = ab.frames();
            let channels = ab.spec().channels.count();
            if frames == 0 || channels == 0 {
                return;
            }
            let left = ab.chan(0);
            let right = if channels >= 2 { ab.chan(1) } else { left };
            out.reserve(frames * 2);
            for i in 0..frames {
                out.push(left[i]);
                out.push(right[i]);
            }
        }
        AudioBufferRef::S16(ab) => {
            const SCALE: f32 = 1.0 / 32768.0;
            let frames = ab.frames();
            let channels = ab.spec().channels.count();
            if frames == 0 || channels == 0 {
                return;
            }
            let left = ab.chan(0);
            let right = if channels >= 2 { ab.chan(1) } else { left };
            out.reserve(frames * 2);
            for i in 0..frames {
                out.push(f32::from(left[i]) * SCALE);
                out.push(f32::from(right[i]) * SCALE);
            }
        }
        _ => {}
    }
}
