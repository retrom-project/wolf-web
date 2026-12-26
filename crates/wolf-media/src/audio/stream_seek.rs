//! Primed container seeking, sparse anchor recovery, and incremental loop-wrap prefetching.

use std::io;

use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{SeekMode, SeekTo};

use crate::MediaError;

use super::decode::{append_interleaved_stereo, copy_decoded_interleaved};
use super::format::AudioFormat;
use super::opus::trim_opus_interleaved;
use super::seek_anchors::SeekAnchor;
use super::stream::{AudioStream, OPUS_SEEK_PRIMING_FRAMES, STREAM_SEEK_PRIMING_FRAMES};

/// Maximum anchor step-back retries when container seek overshoots an anchor timestamp.
const MAX_ANCHOR_SEEK_RETRIES: u8 = 4;

/// Incremental or synchronous seek priming state machine for [`AudioStream`].
pub(super) struct PendingLoopSeek {
    pub(super) target_frame: u64,
    pub(super) mode: SeekSessionMode,
    /// Defers the first incremental step out of the exact wrap quantum so loop wraps pay zero
    /// synchronous seek/decode latency.
    pub(super) defer_first_step: bool,
}

pub(super) enum SeekSessionMode {
    /// Armed for `target_frame`; container seek executes on the first prefetch step.
    Armed,
    /// Positioned via direct `ts_matches_frames == true` primed container seek.
    DirectPrimed {
        seek_ts: u64,
        running_frame: Option<u64>,
        running_raw: Option<u64>,
    },
    /// Positioned via a verified sparse / loop-head anchor checkpoint.
    AnchorPrimed {
        anchor: SeekAnchor,
        running_frame: Option<u64>,
        running_raw: Option<u64>,
        retries_left: u8,
    },
    /// Reopened at frame 0 for linear catch-up (only when the container supports zero random
    /// packet seeking or all anchor retries are exhausted).
    LinearFromStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SeekStepOutcome {
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy)]
struct DecodedSeekPacket {
    pkt_ts: u64,
    channels: usize,
    frames: usize,
}

enum SeekPacketRead {
    Decoded(DecodedSeekPacket),
    Eof,
    RecoverableError,
}

#[derive(Debug, Clone, Copy)]
struct AnchorLockState {
    target_frame: u64,
    anchor: SeekAnchor,
    running_frame: Option<u64>,
    running_raw: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct TargetCommit {
    pkt_ts: u64,
    target_frame: u64,
    pkt_start: u64,
    pkt_raw_start: u64,
    pkt_raw_end: u64,
    channels: usize,
    frames: usize,
    reached_end: bool,
}

impl PendingLoopSeek {
    pub(super) fn armed(target_frame: u64, defer_first_step: bool) -> Self {
        Self {
            target_frame,
            mode: SeekSessionMode::Armed,
            defer_first_step,
        }
    }
}

impl AudioStream {
    /// Arm an incremental background seek targeting `resume_target` (`loop_start + filled`),
    /// unless the sliding window is already positioned cleanly at `resume_target`.
    pub(super) fn arm_loop_resume_seek(&mut self, resume_target: u64) {
        if self
            .known_total_frames
            .is_some_and(|total| resume_target >= total)
        {
            self.pending_seek = None;
            return;
        }
        if self
            .pending_seek
            .as_ref()
            .is_some_and(|pending| pending.target_frame == resume_target)
        {
            return;
        }
        let window_ready = self.pending_seek.is_none()
            && self.window_start_frame <= resume_target
            && resume_target <= self.window_end_frame()
            && (!self.eof_reached || resume_target < self.window_end_frame());
        if window_ready {
            return;
        }
        self.pending_seek = Some(PendingLoopSeek::armed(resume_target, true));
    }

    /// Advance any armed loop-wrap prefetch by at most `max_packets` codec packets.
    ///
    /// Called once per mixer render quantum while playback is served from the `LOOPSTART` hot
    /// cache, spreading the priming decode across multiple quanta and eliminating synchronous
    /// wrap-time spikes.
    pub(crate) fn step_pending_loop_seek(&mut self, max_packets: usize) -> Result<(), MediaError> {
        let Some(mut session) = self.pending_seek.take() else {
            return Ok(());
        };
        if session.defer_first_step {
            session.defer_first_step = false;
            self.pending_seek = Some(session);
            return Ok(());
        }
        match self.step_seek_session(&mut session, max_packets)? {
            SeekStepOutcome::Completed => Ok(()),
            SeekStepOutcome::InProgress => {
                self.pending_seek = Some(session);
                Ok(())
            }
        }
    }

    /// Complete any pending loop-wrap seek synchronously so `self.window` starts at `target_frame`.
    pub(super) fn finish_pending_loop_seek(&mut self) -> Result<(), MediaError> {
        let Some(mut session) = self.pending_seek.take() else {
            return Ok(());
        };
        session.defer_first_step = false;
        self.run_seek_session_to_completion(&mut session)
    }

    /// Run a fresh seek session synchronously until `self.window` covers `target_frame` (or EOF).
    pub(super) fn run_sync_seek(&mut self, target_frame: u64) -> Result<(), MediaError> {
        let mut session = PendingLoopSeek::armed(target_frame, false);
        self.run_seek_session_to_completion(&mut session)
    }

    fn run_seek_session_to_completion(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<(), MediaError> {
        loop {
            if self.step_seek_session(session, usize::MAX)? == SeekStepOutcome::Completed {
                return Ok(());
            }
        }
    }

    fn step_seek_session(
        &mut self,
        session: &mut PendingLoopSeek,
        max_packets: usize,
    ) -> Result<SeekStepOutcome, MediaError> {
        if matches!(session.mode, SeekSessionMode::Armed)
            && self.init_seek_session(session)? == SeekStepOutcome::Completed
        {
            return Ok(SeekStepOutcome::Completed);
        }

        let mut packets_done = 0usize;
        while packets_done < max_packets {
            let outcome = match session.mode {
                SeekSessionMode::Armed => self.init_seek_session(session)?,
                SeekSessionMode::LinearFromStart => self.step_linear_seek_packet(session)?,
                SeekSessionMode::DirectPrimed { .. } => self.step_direct_primed_packet(session)?,
                SeekSessionMode::AnchorPrimed { .. } => self.step_anchor_primed_packet(session)?,
            };
            if outcome == SeekStepOutcome::Completed {
                return Ok(SeekStepOutcome::Completed);
            }
            packets_done = packets_done.saturating_add(1);
        }
        Ok(SeekStepOutcome::InProgress)
    }

    #[inline]
    fn seek_priming_frames(&self) -> u64 {
        if self.opus_trim.is_some() {
            OPUS_SEEK_PRIMING_FRAMES
        } else {
            STREAM_SEEK_PRIMING_FRAMES
        }
    }

    fn init_seek_session(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<SeekStepOutcome, MediaError> {
        let target_frame = session.target_frame;
        if let Some(total) = self.known_total_frames
            && target_frame >= total
        {
            self.window.clear();
            self.window_start_frame = target_frame;
            self.window_head_frames = 0;
            self.eof_reached = true;
            return Ok(SeekStepOutcome::Completed);
        }

        let priming_frames = self.seek_priming_frames();
        if !self.ts_matches_frames {
            return self.transition_to_anchor_or_linear(
                session,
                target_frame.saturating_sub(priming_frames),
                None,
                MAX_ANCHOR_SEEK_RETRIES,
            );
        }

        let seek_ts = self
            .ts_origin
            .saturating_add(target_frame)
            .saturating_sub(priming_frames);

        if self.opus_trim.is_some() && seek_ts <= self.ts_origin {
            // Seek via verified anchor 0 (`first_packet_anchor`) in the existing container
            // without reopening the stream, falling back to linear-from-start only if
            // container seeking is unsupported.
            return self.transition_to_anchor_or_linear(
                session,
                target_frame.saturating_sub(priming_frames),
                None,
                MAX_ANCHOR_SEEK_RETRIES,
            );
        }

        if self.try_container_seek(seek_ts, false) {
            self.reset_window_for_seek();
            session.mode = SeekSessionMode::DirectPrimed {
                seek_ts,
                running_frame: None,
                running_raw: None,
            };
            return Ok(SeekStepOutcome::InProgress);
        }

        self.transition_to_anchor_or_linear(
            session,
            target_frame.saturating_sub(priming_frames),
            None,
            MAX_ANCHOR_SEEK_RETRIES,
        )
    }

    fn try_container_seek(&mut self, ts: u64, allow_coarse_fallback: bool) -> bool {
        let accurate = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::TimeStamp {
                    ts,
                    track_id: self.track_id,
                },
            )
            .is_ok();
        if accurate {
            self.stats.container_seeks = self.stats.container_seeks.saturating_add(1);
            return true;
        }
        if allow_coarse_fallback
            && self
                .format
                .seek(
                    SeekMode::Coarse,
                    SeekTo::TimeStamp {
                        ts,
                        track_id: self.track_id,
                    },
                )
                .is_ok()
        {
            self.stats.container_seeks = self.stats.container_seeks.saturating_add(1);
            return true;
        }
        false
    }

    fn reset_window_for_seek(&mut self) {
        self.decoder.reset();
        self.window.clear();
        self.window_head_frames = 0;
        self.eof_reached = false;
    }

    fn best_anchor_before(&self, max_frame: u64, max_packet_ts: Option<u64>) -> Option<SeekAnchor> {
        let mut best = self
            .seek_anchors
            .find_nearest_before(max_frame)
            .filter(|a| max_packet_ts.is_none_or(|cap| a.packet_ts < cap));

        if let Some(loop_anchor) = self.loop_hot_cache.start_anchor()
            && loop_anchor.exact_pcm_frame <= max_frame
            && max_packet_ts.is_none_or(|cap| loop_anchor.packet_ts < cap)
            && best.is_none_or(|cur| loop_anchor.exact_pcm_frame > cur.exact_pcm_frame)
        {
            best = Some(loop_anchor);
        }

        if best.is_none()
            && let Some(cap) = max_packet_ts
            && let Some(candidate) = self.seek_anchors.find_nearest_before(max_frame)
            && candidate.packet_ts >= cap
            && candidate.exact_pcm_frame > 0
        {
            best = self
                .seek_anchors
                .find_nearest_before(candidate.exact_pcm_frame - 1)
                .filter(|a| a.packet_ts < cap);
        }
        best
    }

    fn transition_to_anchor_or_linear(
        &mut self,
        session: &mut PendingLoopSeek,
        max_anchor_frame: u64,
        max_packet_ts: Option<u64>,
        retries_left: u8,
    ) -> Result<SeekStepOutcome, MediaError> {
        if retries_left > 0
            && let Some(anchor) = self.best_anchor_before(max_anchor_frame, max_packet_ts)
            && self.try_container_seek(anchor.packet_ts, true)
        {
            self.stats.anchor_seeks = self.stats.anchor_seeks.saturating_add(1);
            self.reset_window_for_seek();
            session.mode = SeekSessionMode::AnchorPrimed {
                anchor,
                running_frame: None,
                running_raw: None,
                retries_left: retries_left - 1,
            };
            return Ok(SeekStepOutcome::InProgress);
        }
        self.transition_to_linear_from_start(session)
    }

    fn transition_to_linear_from_start(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<SeekStepOutcome, MediaError> {
        self.stats.linear_fallback_seeks = self.stats.linear_fallback_seeks.saturating_add(1);
        self.reopen_at_start()?;
        session.mode = SeekSessionMode::LinearFromStart;
        if session.target_frame == 0
            || self.window_end_frame() > session.target_frame
            || self.eof_reached
        {
            self.finalize_linear_position(session.target_frame);
            return Ok(SeekStepOutcome::Completed);
        }
        Ok(SeekStepOutcome::InProgress)
    }

    fn step_linear_seek_packet(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<SeekStepOutcome, MediaError> {
        if self.window_end_frame() > session.target_frame || self.eof_reached {
            self.finalize_linear_position(session.target_frame);
            return Ok(SeekStepOutcome::Completed);
        }
        let drop_to = self.window_end_frame();
        self.discard_before_unchecked(drop_to);
        self.compact_window();
        let decoded = self.decode_next_packet()?;
        if !decoded || self.window_end_frame() > session.target_frame || self.eof_reached {
            self.finalize_linear_position(session.target_frame);
            return Ok(SeekStepOutcome::Completed);
        }
        Ok(SeekStepOutcome::InProgress)
    }

    fn finalize_linear_position(&mut self, target_frame: u64) {
        if target_frame < self.window_end_frame() && target_frame >= self.window_start_frame {
            self.window_head_frames = (target_frame - self.window_start_frame) as usize;
            self.capture_hot_cache_from_window();
        } else {
            self.window.clear();
            self.window_start_frame = target_frame;
            self.window_head_frames = 0;
        }
    }

    fn handle_seek_eof(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<SeekStepOutcome, MediaError> {
        if self.known_total_frames.is_none() {
            return self.transition_to_linear_from_start(session);
        }
        self.window.clear();
        self.window_start_frame = session.target_frame;
        self.window_head_frames = 0;
        self.eof_reached = true;
        Ok(SeekStepOutcome::Completed)
    }

    fn read_and_decode_seek_packet(&mut self) -> Result<SeekPacketRead, MediaError> {
        let mut consecutive_decode_errors = 0u32;
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(SeekPacketRead::Eof);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return Ok(SeekPacketRead::RecoverableError),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let pkt_ts = packet.ts();
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    consecutive_decode_errors = 0;
                    decoded
                }
                Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(SeekPacketRead::Eof);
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
                Err(_) => return Ok(SeekPacketRead::RecoverableError),
            };
            let (_, channels, frames, _) = copy_decoded_interleaved(decoded, &mut self.sample_buf)?;
            if frames == 0 {
                continue;
            }
            self.stats.packets_decoded = self.stats.packets_decoded.saturating_add(1);
            self.stats.frames_decoded = self.stats.frames_decoded.saturating_add(frames as u64);
            return Ok(SeekPacketRead::Decoded(DecodedSeekPacket {
                pkt_ts,
                channels,
                frames,
            }));
        }
    }

    fn step_direct_primed_packet(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<SeekStepOutcome, MediaError> {
        let SeekSessionMode::DirectPrimed {
            seek_ts,
            running_frame,
            running_raw,
        } = session.mode
        else {
            return Ok(SeekStepOutcome::InProgress);
        };

        let pkt = match self.read_and_decode_seek_packet()? {
            SeekPacketRead::Decoded(pkt) => pkt,
            SeekPacketRead::Eof => return self.handle_seek_eof(session),
            SeekPacketRead::RecoverableError => {
                let priming = self.seek_priming_frames();
                return self.transition_to_anchor_or_linear(
                    session,
                    session.target_frame.saturating_sub(priming),
                    Some(seek_ts),
                    MAX_ANCHOR_SEEK_RETRIES,
                );
            }
        };

        let pkt_raw_start = running_raw.unwrap_or(pkt.pkt_ts);
        let pkt_raw_end = pkt_raw_start.saturating_add(pkt.frames as u64);
        let Some(interleaved) = self
            .sample_buf
            .as_ref()
            .map(symphonia::core::audio::SampleBuffer::samples)
        else {
            return self.transition_to_linear_from_start(session);
        };
        let (_, trim_front, effective_frames, reached_end) = trim_opus_interleaved(
            interleaved,
            pkt.channels,
            pkt.frames,
            pkt_raw_start,
            self.opus_trim,
        );
        if effective_frames == 0 {
            if reached_end {
                return self.handle_seek_eof(session);
            }
            session.mode = SeekSessionMode::DirectPrimed {
                seek_ts,
                running_frame,
                running_raw: Some(pkt_raw_end),
            };
            return Ok(SeekStepOutcome::InProgress);
        }

        let raw_start = pkt_raw_start
            .saturating_add(trim_front as u64)
            .saturating_sub(self.ts_origin);
        let pkt_start = match running_frame {
            None => {
                if raw_start > session.target_frame {
                    // Container seek overshot target_frame: recover via sparse anchor table.
                    let priming = self.seek_priming_frames();
                    return self.transition_to_anchor_or_linear(
                        session,
                        session.target_frame.saturating_sub(priming),
                        Some(seek_ts),
                        MAX_ANCHOR_SEEK_RETRIES,
                    );
                }
                raw_start
            }
            Some(expected) => raw_start.max(expected),
        };
        let pkt_end = pkt_start.saturating_add(effective_frames as u64);
        if pkt_end <= session.target_frame {
            if reached_end {
                return self.handle_seek_eof(session);
            }
            session.mode = SeekSessionMode::DirectPrimed {
                seek_ts,
                running_frame: Some(pkt_end),
                running_raw: Some(pkt_raw_end),
            };
            return Ok(SeekStepOutcome::InProgress);
        }

        self.commit_seek_target_packet(TargetCommit {
            pkt_ts: pkt.pkt_ts,
            target_frame: session.target_frame,
            pkt_start,
            pkt_raw_start,
            pkt_raw_end,
            channels: pkt.channels,
            frames: pkt.frames,
            reached_end,
        });
        Ok(SeekStepOutcome::Completed)
    }

    fn step_anchor_primed_packet(
        &mut self,
        session: &mut PendingLoopSeek,
    ) -> Result<SeekStepOutcome, MediaError> {
        let SeekSessionMode::AnchorPrimed {
            anchor,
            running_frame,
            running_raw,
            retries_left,
        } = session.mode
        else {
            return Ok(SeekStepOutcome::InProgress);
        };

        let pkt = match self.read_and_decode_seek_packet()? {
            SeekPacketRead::Decoded(pkt) => pkt,
            SeekPacketRead::Eof => return self.handle_seek_eof(session),
            SeekPacketRead::RecoverableError => {
                return self.retry_earlier_anchor_or_linear(session, anchor, retries_left);
            }
        };

        let lock_state = AnchorLockState {
            target_frame: session.target_frame,
            anchor,
            running_frame,
            running_raw,
        };
        let Some((pkt_start, pkt_raw_start)) = self.resolve_anchor_packet_origin(lock_state, pkt)
        else {
            if pkt.pkt_ts < anchor.packet_ts {
                // Pre-anchor warm-up packet: decoder state is primed, continue to `anchor.packet_ts`.
                return Ok(SeekStepOutcome::InProgress);
            }
            return self.retry_earlier_anchor_or_linear(session, anchor, retries_left);
        };

        let pkt_raw_end = pkt_raw_start.saturating_add(pkt.frames as u64);
        let Some(interleaved) = self
            .sample_buf
            .as_ref()
            .map(symphonia::core::audio::SampleBuffer::samples)
        else {
            return self.transition_to_linear_from_start(session);
        };
        let (_, _, effective_frames, reached_end) = trim_opus_interleaved(
            interleaved,
            pkt.channels,
            pkt.frames,
            pkt_raw_start,
            self.opus_trim,
        );
        if effective_frames == 0 {
            if reached_end {
                return self.handle_seek_eof(session);
            }
            session.mode = SeekSessionMode::AnchorPrimed {
                anchor,
                running_frame: Some(pkt_start),
                running_raw: Some(pkt_raw_end),
                retries_left,
            };
            return Ok(SeekStepOutcome::InProgress);
        }

        let pkt_end = pkt_start.saturating_add(effective_frames as u64);
        if pkt_end <= session.target_frame {
            if reached_end {
                return self.handle_seek_eof(session);
            }
            session.mode = SeekSessionMode::AnchorPrimed {
                anchor,
                running_frame: Some(pkt_end),
                running_raw: Some(pkt_raw_end),
                retries_left,
            };
            return Ok(SeekStepOutcome::InProgress);
        }

        self.commit_seek_target_packet(TargetCommit {
            pkt_ts: pkt.pkt_ts,
            target_frame: session.target_frame,
            pkt_start,
            pkt_raw_start,
            pkt_raw_end,
            channels: pkt.channels,
            frames: pkt.frames,
            reached_end,
        });
        Ok(SeekStepOutcome::Completed)
    }

    fn resolve_anchor_packet_origin(
        &self,
        state: AnchorLockState,
        pkt: DecodedSeekPacket,
    ) -> Option<(u64, u64)> {
        if let Some(expected_frame) = state.running_frame {
            return Some((expected_frame, state.running_raw.unwrap_or(pkt.pkt_ts)));
        }
        if pkt.pkt_ts == state.anchor.packet_ts {
            return Some((state.anchor.exact_pcm_frame, state.anchor.raw_cursor));
        }
        if let Some(loop_anchor) = self.loop_hot_cache.start_anchor()
            && pkt.pkt_ts == loop_anchor.packet_ts
            && loop_anchor.exact_pcm_frame <= state.target_frame
        {
            return Some((loop_anchor.exact_pcm_frame, loop_anchor.raw_cursor));
        }
        if let Some(matched) = self.seek_anchors.find_by_packet_ts(pkt.pkt_ts)
            && matched.exact_pcm_frame <= state.target_frame
        {
            return Some((matched.exact_pcm_frame, matched.raw_cursor));
        }
        if pkt.pkt_ts > state.anchor.packet_ts && self.ts_matches_frames {
            let interleaved = self.sample_buf.as_ref()?.samples();
            let (_, trim_front, _, _) = trim_opus_interleaved(
                interleaved,
                pkt.channels,
                pkt.frames,
                pkt.pkt_ts,
                self.opus_trim,
            );
            let raw_start = pkt
                .pkt_ts
                .saturating_add(trim_front as u64)
                .saturating_sub(self.ts_origin);
            if raw_start <= state.target_frame {
                return Some((raw_start, pkt.pkt_ts));
            }
        }
        None
    }

    fn retry_earlier_anchor_or_linear(
        &mut self,
        session: &mut PendingLoopSeek,
        failed_anchor: SeekAnchor,
        retries_left: u8,
    ) -> Result<SeekStepOutcome, MediaError> {
        if retries_left == 0 || failed_anchor.exact_pcm_frame == 0 {
            return self.transition_to_linear_from_start(session);
        }
        self.transition_to_anchor_or_linear(
            session,
            failed_anchor.exact_pcm_frame - 1,
            Some(failed_anchor.packet_ts),
            retries_left,
        )
    }

    fn commit_seek_target_packet(&mut self, commit: TargetCommit) {
        let skip_frames = commit.target_frame.saturating_sub(commit.pkt_start) as usize;
        self.opus_raw_cursor = commit.pkt_raw_end;
        self.window.clear();
        self.window_start_frame = commit.target_frame;
        self.window_head_frames = 0;
        let mut effective_frames = 0usize;
        if let Some(interleaved) = self
            .sample_buf
            .as_ref()
            .map(symphonia::core::audio::SampleBuffer::samples)
        {
            let (trimmed, _, eff, _) = trim_opus_interleaved(
                interleaved,
                commit.channels,
                commit.frames,
                commit.pkt_raw_start,
                self.opus_trim,
            );
            effective_frames = eff;
            append_interleaved_stereo(&mut self.window, trimmed, commit.channels, skip_frames);
        }
        if effective_frames > 0 {
            self.loop_hot_cache.maybe_record_start_anchor(
                commit.pkt_start,
                commit.pkt_start.saturating_add(effective_frames as u64),
                SeekAnchor {
                    packet_ts: commit.pkt_ts,
                    exact_pcm_frame: commit.pkt_start,
                    raw_cursor: commit.pkt_raw_start,
                },
            );
        }
        self.capture_hot_cache_from_window();
        if commit.reached_end {
            self.mark_eof();
        }
    }
}
