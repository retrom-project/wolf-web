//! Bounded sparse seek anchor table recording verified `(packet_ts, exact_pcm_frame)` checkpoints.

/// Default frame spacing between recorded sparse seek anchors (~3 seconds @ 44.1 kHz).
pub const DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES: u64 = 131_072;
/// Maximum number of sparse seek anchor entries retained per [`super::AudioStream`].
pub const MAX_SEEK_ANCHORS: usize = 256;

/// Verified demuxer-timestamp to exact-PCM-frame checkpoint observed during sequential decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SeekAnchor {
    /// Demuxer packet timestamp (`packet.ts()`).
    pub(super) packet_ts: u64,
    /// Exact playback PCM frame index of the first effective frame produced by this packet.
    pub(super) exact_pcm_frame: u64,
    /// Raw pre-trim decoder cursor (used for Opus `pre_skip` / `end_granule` trimming).
    pub(super) raw_cursor: u64,
}

/// Strictly bounded, monotonically increasing table of verified [`SeekAnchor`] checkpoints.
///
/// Records anchors at fixed frame stride (`DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES`). Whenever the
/// entry cap (`MAX_SEEK_ANCHORS`) is reached, the stride doubles and odd-indexed entries are
/// thinned so memory stays strictly bounded (`<= 256` entries) regardless of track length.
#[derive(Debug)]
pub(super) struct SeekAnchorTable {
    stride: u64,
    max_entries: usize,
    entries: Vec<SeekAnchor>,
}

impl Default for SeekAnchorTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SeekAnchorTable {
    /// Create a sparse seek anchor table with default stride (`131_072`) and cap (`256`).
    pub(super) fn new() -> Self {
        Self::with_config(DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES, MAX_SEEK_ANCHORS)
    }

    /// Create a sparse seek anchor table with explicit initial stride and maximum entry count.
    pub(super) fn with_config(initial_stride: u64, max_entries: usize) -> Self {
        Self {
            stride: initial_stride.max(1),
            max_entries: max_entries.max(2),
            entries: Vec::new(),
        }
    }

    /// Record a verified anchor if it advances past the previous anchor by at least `self.stride`
    /// with a strictly increasing `packet_ts`. Returns `true` if inserted.
    pub(super) fn maybe_record(
        &mut self,
        packet_ts: u64,
        exact_pcm_frame: u64,
        raw_cursor: u64,
    ) -> bool {
        if let Some(last) = self.entries.last() {
            if exact_pcm_frame < last.exact_pcm_frame.saturating_add(self.stride) {
                return false;
            }
            if packet_ts <= last.packet_ts {
                return false;
            }
        }

        if self.entries.len() >= self.max_entries {
            self.double_stride_and_thin();
            if let Some(new_last) = self.entries.last()
                && exact_pcm_frame < new_last.exact_pcm_frame.saturating_add(self.stride)
            {
                return false;
            }
        }

        self.entries.push(SeekAnchor {
            packet_ts,
            exact_pcm_frame,
            raw_cursor,
        });
        true
    }

    fn double_stride_and_thin(&mut self) {
        self.stride = self.stride.saturating_mul(2).max(1);
        let mut write = 0usize;
        for read in 0..self.entries.len() {
            if read.is_multiple_of(2) {
                self.entries[write] = self.entries[read];
                write += 1;
            }
        }
        self.entries.truncate(write);
    }

    /// Binary-search for the nearest anchor with `exact_pcm_frame <= max_frame`.
    pub(super) fn find_nearest_before(&self, max_frame: u64) -> Option<SeekAnchor> {
        let pos = self
            .entries
            .partition_point(|a| a.exact_pcm_frame <= max_frame);
        if pos == 0 {
            return None;
        }
        self.entries.get(pos - 1).copied()
    }

    /// Binary-search for an anchor matching `packet_ts` exactly.
    pub(super) fn find_by_packet_ts(&self, packet_ts: u64) -> Option<SeekAnchor> {
        self.entries
            .binary_search_by_key(&packet_ts, |a| a.packet_ts)
            .ok()
            .and_then(|idx| self.entries.get(idx).copied())
    }

    /// Number of anchors currently stored (`<= max_entries`).
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Current effective anchor stride in PCM frames.
    #[inline]
    pub(super) fn stride(&self) -> u64 {
        self.stride
    }
}
