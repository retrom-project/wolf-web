//! Seek & loop reload state machine for [`StreamingOgvPlayer`].

use std::mem::size_of;

use symphonia::core::formats::Packet as SymphoniaPacket;
use theora_rs::DecoderContext;

use super::anchors::KeyframeAnchor;
use super::{StreamPushOutcome, StreamingOgvPlayer};
use crate::ogg::OwnedOggPage;
use crate::player::{DecodeVideoResult, append_audio_buffer_stereo};

pub(super) struct PendingVideoSeek {
    pub(super) min_byte_offset: u64,
    pub(super) target_frame: u64,
    pub(super) remaining_skip: usize,
    pub(super) accepted_first_page: bool,
    pub(super) decoded_any: bool,
    pub(super) converted_target: bool,
}

pub(super) struct PendingAudioSeek {
    pub(super) min_byte_offset: u64,
    pub(super) target_sample: u64,
    pub(super) target_ms: f64,
    pub(super) accepted_first_page: bool,
    pub(super) page_stereo: Vec<f32>,
}

pub(super) struct PendingSeekReload {
    pub(super) target_byte_offset: u64,
    pub(super) acknowledged: bool,
    pub(super) accept_video_after_seek: bool,
    pub(super) was_video_seek: bool,
    pub(super) video: Option<PendingVideoSeek>,
    pub(super) audio: Option<PendingAudioSeek>,
}

impl PendingSeekReload {
    pub(super) fn resident_bytes(&self) -> usize {
        self.audio.as_ref().map_or(0, |a| {
            a.page_stereo.capacity().saturating_mul(size_of::<f32>())
        })
    }
}

impl StreamingOgvPlayer {
    pub(super) fn should_accept_video_page(&mut self, page: &OwnedOggPage) -> bool {
        let Some(reload) = self.seek_reload.as_mut() else {
            return true;
        };
        let Some(video) = reload.video.as_mut() else {
            return reload.accept_video_after_seek;
        };
        if page.byte_offset < video.min_byte_offset {
            return false;
        }
        if !video.accepted_first_page {
            video.accepted_first_page = true;
            if video.min_byte_offset > 0 {
                self.theora_queue.clear(true);
            }
        }
        true
    }

    pub(super) fn should_accept_audio_page(&mut self, page: &OwnedOggPage) -> bool {
        let Some(reload) = self.seek_reload.as_mut() else {
            return true;
        };
        let Some(audio_seek) = reload.audio.as_mut() else {
            return true;
        };
        if page.byte_offset < audio_seek.min_byte_offset {
            return false;
        }
        if !audio_seek.accepted_first_page {
            audio_seek.accepted_first_page = true;
            if audio_seek.min_byte_offset > 0 {
                self.vorbis_queue.clear(true);
            }
        }
        true
    }

    /// Initiates a streaming video seek (or loop wrap to byte `0`). Clears unconsumed buffers
    /// immediately and emits [`super::StreamBufferState::NeedSeekReload`] with `target_byte_offset`.
    pub fn seek_video_ms(&mut self, target_ms: f64) -> Result<(), String> {
        if !self.headers_ready {
            return Err("cannot seek OGV stream before headers are ready".to_string());
        }
        let target_frame = self.ms_to_frame_index(target_ms);
        let anchor = if target_frame == 0 {
            KeyframeAnchor {
                frame_index: 0,
                byte_offset: 0,
                skip_packets: 0,
            }
        } else {
            self.theora_indexer
                .keyframes
                .find_nearest_before(target_frame)
                .unwrap_or(KeyframeAnchor {
                    frame_index: 0,
                    byte_offset: 0,
                    skip_packets: 0,
                })
        };

        self.parser.reset_at_offset(anchor.byte_offset);
        self.theora_queue.clear(anchor.byte_offset > 0);
        self.vorbis_queue.clear(anchor.byte_offset > 0);
        self.eof_reached = false;
        self.backpressure_active = false;
        self.has_rgba_frame = false;
        self.next_frame_index = anchor.frame_index;
        if let Some(decoder) = self.video_decoder.as_mut() {
            decoder.frame_available = false;
        }

        self.seek_reload = Some(PendingSeekReload {
            target_byte_offset: anchor.byte_offset,
            acknowledged: false,
            accept_video_after_seek: true,
            was_video_seek: true,
            video: Some(PendingVideoSeek {
                min_byte_offset: anchor.byte_offset,
                target_frame,
                remaining_skip: anchor.skip_packets,
                accepted_first_page: anchor.byte_offset == 0,
                decoded_any: false,
                converted_target: false,
            }),
            audio: None,
        });
        Ok(())
    }

    /// Initiates (or merges into an unacknowledged video seek) a sample-exact Vorbis audio seek.
    pub fn seek_audio_ms(&mut self, target_ms: f64) -> Result<(), String> {
        let Some(track) = self.audio.as_mut() else {
            return Ok(());
        };
        let sample_rate = track.sample_rate;
        track.decoder.reset();
        track.pending_stereo.clear();
        track.pending_offset = 0;

        let (audio_offset, audio_seek) = if !target_ms.is_finite() || target_ms <= 0.0 {
            track.next_sample_index = 0;
            self.last_audio_pts_ms = 0.0;
            (0u64, None)
        } else {
            let sample = ((target_ms * f64::from(sample_rate)) / 1000.0).round() as u64;
            let offset = self.vorbis_indexer.anchors.find_prime_offset_before(sample);
            (
                offset,
                Some(PendingAudioSeek {
                    min_byte_offset: offset,
                    target_sample: sample,
                    target_ms,
                    accepted_first_page: offset == 0,
                    page_stereo: Vec::new(),
                }),
            )
        };

        if let Some(reload) = self.seek_reload.as_mut()
            && !reload.acknowledged
        {
            let combined = reload.target_byte_offset.min(audio_offset);
            if combined != reload.target_byte_offset {
                reload.target_byte_offset = combined;
                self.parser.reset_at_offset(combined);
                self.vorbis_queue.clear(combined > 0);
                if let Some(video) = reload.video.as_mut()
                    && video.min_byte_offset > combined
                {
                    video.accepted_first_page = false;
                }
            }
            if let Some(mut a_seek) = audio_seek {
                a_seek.accepted_first_page = a_seek.min_byte_offset == combined && combined == 0;
                reload.audio = Some(a_seek);
            } else {
                reload.audio = None;
            }
            return Ok(());
        }

        self.begin_standalone_audio_seek(audio_offset, audio_seek);
        Ok(())
    }

    fn begin_standalone_audio_seek(
        &mut self,
        audio_offset: u64,
        audio_seek: Option<PendingAudioSeek>,
    ) {
        // Re-anchor video in lockstep with the single shared byte stream so video never drops
        // pages or skips a frame once audio reload completes. Preserve an in-flight target frame
        // if an earlier reload was interrupted mid-fast-forward.
        let target_video_frame = self
            .seek_reload
            .as_ref()
            .and_then(|r| r.video.as_ref())
            .map(|v| v.target_frame)
            .or_else(|| self.next_frame_index.checked_sub(1));

        let Some(target_video_frame) = target_video_frame else {
            self.parser.reset_at_offset(0);
            self.theora_queue.clear(false);
            self.vorbis_queue.clear(false);
            self.eof_reached = false;
            self.backpressure_active = false;
            let audio = audio_seek.map(|mut a_seek| {
                a_seek.accepted_first_page = a_seek.min_byte_offset == 0;
                a_seek
            });
            self.seek_reload = Some(PendingSeekReload {
                target_byte_offset: 0,
                acknowledged: false,
                accept_video_after_seek: true,
                was_video_seek: false,
                video: None,
                audio,
            });
            return;
        };

        let video_anchor = if target_video_frame == 0 {
            KeyframeAnchor {
                frame_index: 0,
                byte_offset: 0,
                skip_packets: 0,
            }
        } else {
            self.theora_indexer
                .keyframes
                .find_nearest_before(target_video_frame)
                .unwrap_or(KeyframeAnchor {
                    frame_index: 0,
                    byte_offset: 0,
                    skip_packets: 0,
                })
        };
        let combined = video_anchor.byte_offset.min(audio_offset);
        self.parser.reset_at_offset(combined);
        self.theora_queue.clear(combined > 0);
        self.vorbis_queue.clear(combined > 0);
        self.eof_reached = false;
        self.backpressure_active = false;
        self.has_rgba_frame = false;
        self.next_frame_index = video_anchor.frame_index;
        if let Some(decoder) = self.video_decoder.as_mut() {
            decoder.frame_available = false;
        }
        let audio = audio_seek.map(|mut a_seek| {
            a_seek.accepted_first_page = a_seek.min_byte_offset == combined && combined == 0;
            a_seek
        });
        self.seek_reload = Some(PendingSeekReload {
            target_byte_offset: combined,
            acknowledged: false,
            accept_video_after_seek: true,
            was_video_seek: false,
            video: Some(PendingVideoSeek {
                min_byte_offset: video_anchor.byte_offset,
                target_frame: target_video_frame,
                remaining_skip: video_anchor.skip_packets,
                accepted_first_page: video_anchor.byte_offset == combined && combined == 0,
                decoded_any: false,
                converted_target: false,
            }),
            audio,
        });
    }

    pub(super) fn advance_seek_reload(&mut self) -> Result<StreamPushOutcome, String> {
        let Some(mut reload) = self.seek_reload.take() else {
            return Ok(StreamPushOutcome::Ok);
        };

        if let Some(mut video) = reload.video.take() {
            let done = self.advance_video_seek(&mut video)?;
            if !done {
                reload.video = Some(video);
            }
        }

        if let Some(mut audio_seek) = reload.audio.take() {
            let done = self.advance_audio_seek(&mut audio_seek);
            if !done {
                reload.audio = Some(audio_seek);
            }
        }

        if reload.video.is_some() || reload.audio.is_some() {
            self.seek_reload = Some(reload);
            return Ok(StreamPushOutcome::Ok);
        }

        if !reload.was_video_seek {
            Ok(StreamPushOutcome::Ok)
        } else if self.has_rgba_frame {
            Ok(StreamPushOutcome::SeekFrameReady)
        } else {
            Ok(StreamPushOutcome::SeekEof)
        }
    }

    fn advance_video_seek(&mut self, video: &mut PendingVideoSeek) -> Result<bool, String> {
        while video.remaining_skip > 0 {
            let Some(_skipped) = self.theora_queue.next_packet() else {
                return Ok(self.eof_reached);
            };
            video.remaining_skip -= 1;
        }

        while self.next_frame_index <= video.target_frame {
            let Some(pkt) = self.theora_queue.next_packet() else {
                if self.eof_reached {
                    break;
                }
                return Ok(false);
            };
            if !pkt.data.is_empty() && (pkt.data[0] & 0x80) != 0 {
                continue;
            }
            let is_exact_target = self.next_frame_index == video.target_frame;
            match self.decode_one_video_packet(pkt, !is_exact_target)? {
                DecodeVideoResult::DecodedFrame => {
                    video.decoded_any = true;
                    if is_exact_target {
                        video.converted_target = true;
                    }
                }
                DecodeVideoResult::DuplicateFrame => {
                    video.decoded_any = true;
                }
                DecodeVideoResult::Eof => break,
            }
        }

        if video.decoded_any
            && !video.converted_target
            && self
                .video_decoder
                .as_ref()
                .is_some_and(DecoderContext::has_decoded_frame)
        {
            self.convert_current_frame_to_rgba()?;
        }
        Ok(true)
    }

    fn advance_audio_seek(&mut self, audio_seek: &mut PendingAudioSeek) -> bool {
        let Some(track) = self.audio.as_mut() else {
            return true;
        };
        while let Some(pkt) = self.vorbis_queue.next_packet() {
            if pkt.data.is_empty() || (pkt.data[0] & 1) != 0 {
                continue;
            }
            let sym_pkt = SymphoniaPacket::new_from_slice(0, 0, 0, &pkt.data);
            if let Ok(buf) = track.decoder.decode(&sym_pkt) {
                append_audio_buffer_stereo(&buf, &mut audio_seek.page_stereo);
            }
            if pkt.granulepos >= 0 {
                let page_end = pkt.granulepos as u64;
                if page_end >= audio_seek.target_sample {
                    let produced_frames = (audio_seek.page_stereo.len() / 2) as u64;
                    let page_start = page_end.saturating_sub(produced_frames);
                    let skip_frames = audio_seek
                        .target_sample
                        .saturating_sub(page_start)
                        .min(produced_frames);
                    let skip_samples = (skip_frames as usize) * 2;
                    if skip_samples < audio_seek.page_stereo.len() {
                        track
                            .pending_stereo
                            .extend_from_slice(&audio_seek.page_stereo[skip_samples..]);
                    }
                    track.next_sample_index = audio_seek.target_sample;
                    self.last_audio_pts_ms =
                        audio_seek.target_sample as f64 * 1000.0 / f64::from(track.sample_rate);
                    return true;
                }
                audio_seek.page_stereo.clear();
            }
        }

        if self.eof_reached {
            track.next_sample_index = audio_seek.target_sample;
            self.last_audio_pts_ms = audio_seek.target_ms;
            return true;
        }
        false
    }
}
