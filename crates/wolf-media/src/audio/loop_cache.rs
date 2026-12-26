//! Bounded `LOOPSTART` loop-head hot-zone PCM cache (at most 4,096 stereo `f32` frames / 32 KiB).

use super::seek_anchors::SeekAnchor;

/// Maximum stereo PCM frames retained in the `LOOPSTART` hot-zone cache (`4096 * 2 * 4B = 32 KiB`).
pub const LOOP_HOT_CACHE_FRAMES: usize = 4096;
/// Maximum interleaved stereo `f32` samples held in the hot-zone cache (`32 KiB`).
const LOOP_HOT_CACHE_MAX_SAMPLES: usize = LOOP_HOT_CACHE_FRAMES * 2;

/// Opportunistically populated stereo PCM cache covering `[loop_start, min(end, loop_start + 4096))`.
///
/// Populated during the first normal sequential playback pass at zero extra decode cost,
/// allowing loop wraps to serve samples immediately with zero seek latency while the
/// underlying decoder prepares `loop_start + 4096` onward incrementally.
#[derive(Debug, Default)]
pub(super) struct LoopHotCache {
    /// Active loop region start frame (`None` when disabled / non-looping).
    loop_start: Option<u64>,
    /// Optional exclusive end frame (`min(loop_end, known_total_frames)`).
    loop_end: Option<u64>,
    /// Target frame count to capture (`<= LOOP_HOT_CACHE_FRAMES`).
    target_frames: usize,
    /// Contiguous interleaved stereo `f32` samples for `[loop_start, loop_start + filled_frames)`.
    samples: Vec<f32>,
    /// Verified packet anchor covering `loop_start`, enabling O(1) seek priming to
    /// `loop_start + 4096` even on `!ts_matches_frames` streams.
    start_anchor: Option<SeekAnchor>,
}

impl LoopHotCache {
    /// Configure or tighten the active loop region.
    ///
    /// Calling with an unchanged `loop_start` preserves already-captured samples and the
    /// verified `start_anchor`, updating only the upper bound.
    pub(super) fn configure(
        &mut self,
        loop_start: u64,
        loop_end: Option<u64>,
        known_total_frames: Option<u64>,
    ) {
        let effective_end = match (loop_end, known_total_frames) {
            (Some(le), Some(total)) => Some(le.min(total)),
            (Some(le), None) => Some(le),
            (None, Some(total)) => Some(total),
            (None, None) => None,
        };
        let new_target = match effective_end {
            Some(end) => end
                .saturating_sub(loop_start)
                .min(LOOP_HOT_CACHE_FRAMES as u64) as usize,
            None => LOOP_HOT_CACHE_FRAMES,
        };

        if self.loop_start == Some(loop_start) {
            self.loop_end = effective_end;
            self.target_frames = new_target;
            let max_samples = new_target.saturating_mul(2);
            if self.samples.len() > max_samples {
                self.samples.truncate(max_samples);
            }
            return;
        }

        self.loop_start = Some(loop_start);
        self.loop_end = effective_end;
        self.target_frames = new_target;
        self.samples.clear();
        self.start_anchor = None;
    }

    /// Disable the hot cache and release its sample buffer.
    pub(super) fn clear(&mut self) {
        self.loop_start = None;
        self.loop_end = None;
        self.target_frames = 0;
        self.samples.clear();
        self.samples.shrink_to_fit();
        self.start_anchor = None;
    }

    /// Tighten the hot-cache end bound once exact stream EOF (`total_frames`) is discovered.
    pub(super) fn clamp_total_frames(&mut self, total_frames: u64) {
        let Some(start) = self.loop_start else {
            return;
        };
        let effective_end = self
            .loop_end
            .map_or(total_frames, |le| le.min(total_frames));
        self.loop_end = Some(effective_end);
        self.target_frames = effective_end
            .saturating_sub(start)
            .min(LOOP_HOT_CACHE_FRAMES as u64) as usize;
        let max_samples = self.target_frames.saturating_mul(2);
        if self.samples.len() > max_samples {
            self.samples.truncate(max_samples);
        }
    }

    /// Record the verified packet anchor covering `loop_start` when encountered during
    /// sequential decoding.
    pub(super) fn maybe_record_start_anchor(
        &mut self,
        pkt_start: u64,
        pkt_end: u64,
        anchor: SeekAnchor,
    ) {
        let Some(start) = self.loop_start else {
            return;
        };
        if self.start_anchor.is_none() && pkt_start <= start && start < pkt_end {
            self.start_anchor = Some(anchor);
        }
    }

    /// Verified packet anchor covering `loop_start`, if observed.
    #[inline]
    pub(super) fn start_anchor(&self) -> Option<SeekAnchor> {
        self.start_anchor
    }

    /// Opportunistically append contiguous frames from the sliding PCM window `[window_start, ...)`
    /// into `[loop_start, loop_start + target_frames)`.
    pub(super) fn capture_from_window(&mut self, window_start: u64, window: &[f32]) {
        let Some(start) = self.loop_start else {
            return;
        };
        let filled = self.filled_frames();
        if filled >= self.target_frames {
            return;
        }
        let window_frames = (window.len() / 2) as u64;
        let window_end = window_start.saturating_add(window_frames);
        let next_needed = start.saturating_add(filled as u64);
        if next_needed < window_start || next_needed >= window_end {
            return;
        }
        let avail_frames = (window_end - next_needed) as usize;
        let copy_frames = avail_frames.min(self.target_frames - filled);
        if copy_frames == 0 {
            return;
        }

        if self.samples.is_empty() {
            let cap_samples = self
                .target_frames
                .saturating_mul(2)
                .min(LOOP_HOT_CACHE_MAX_SAMPLES);
            if self.samples.capacity() < cap_samples {
                self.samples.reserve_exact(cap_samples);
            }
        }

        let src_offset = (next_needed - window_start) as usize;
        let src_start = src_offset.saturating_mul(2);
        let src_end = src_start.saturating_add(copy_frames.saturating_mul(2));
        if let Some(slice) = window.get(src_start..src_end) {
            self.samples.extend_from_slice(slice);
        }
    }

    /// Return the cached stereo sample for `frame` if it falls inside the populated hot zone.
    #[inline]
    pub(super) fn get_frame(&self, frame: u64) -> Option<[f32; 2]> {
        let start = self.loop_start?;
        let offset = frame.checked_sub(start)?;
        let idx = usize::try_from(offset).ok()?;
        let base = idx.checked_mul(2)?;
        let left = *self.samples.get(base)?;
        let right = *self.samples.get(base + 1)?;
        Some([left, right])
    }

    /// Return `true` if `frame` is currently served by the populated hot-zone cache.
    #[inline]
    pub(super) fn contains_frame(&self, frame: u64) -> bool {
        let Some(start) = self.loop_start else {
            return false;
        };
        let end = start.saturating_add(self.filled_frames() as u64);
        frame >= start && frame < end
    }

    /// Return the frame at which the underlying decoder must resume after the hot cache is
    /// exhausted, or `None` if the entire loop region fits inside the populated hot cache.
    #[inline]
    pub(super) fn resume_frame_after_cache(&self) -> Option<u64> {
        let start = self.loop_start?;
        let filled = self.filled_frames();
        if filled == 0 {
            return None;
        }
        let cache_end = start.saturating_add(filled as u64);
        if let Some(le) = self.loop_end
            && cache_end >= le
        {
            return None;
        }
        Some(cache_end)
    }

    /// Number of stereo frames currently populated in the hot-zone cache (`<= 4096`).
    #[inline]
    pub(super) fn filled_frames(&self) -> usize {
        self.samples.len() / 2
    }

    /// Current heap allocation size of the hot-zone cache in bytes (`<= 32 KiB`).
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.samples.capacity() * size_of::<f32>()
    }

    /// Configured loop start frame, if any.
    #[inline]
    pub(super) fn loop_start(&self) -> Option<u64> {
        self.loop_start
    }
}
