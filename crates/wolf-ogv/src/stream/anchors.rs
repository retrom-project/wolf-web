//! Bounded sparse keyframe and Vorbis audio seek anchor tables for streaming `.ogv` playback.

use std::mem::size_of;

use theora_rs::{Info, th_granule_frame};

use crate::ogg::OwnedOggPage;

/// Maximum sparse keyframe/audio anchor entries retained per streaming player.
pub const MAX_KEYFRAME_ANCHORS: usize = 256;

/// Sparse Theora keyframe anchor recorded opportunistically during sequential page streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyframeAnchor {
    /// Zero-based presentation frame index of this keyframe (including prior DUP_COUNT spans).
    pub frame_index: u64,
    /// Exact VFS byte offset of the Ogg page containing this keyframe packet.
    pub byte_offset: u64,
    /// Number of newly-starting packets to skip on that page before this keyframe packet.
    pub skip_packets: usize,
}

/// Bounded sparse Theora keyframe table (strictly `<= MAX_KEYFRAME_ANCHORS`, doubling stride on cap).
#[derive(Debug, Clone)]
pub struct SparseKeyframeTable {
    entries: Vec<KeyframeAnchor>,
    stride: u64,
    seen_count: u64,
}

impl Default for SparseKeyframeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SparseKeyframeTable {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            stride: 1,
            seen_count: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub const fn stride(&self) -> u64 {
        self.stride
    }

    #[inline]
    pub fn resident_bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(size_of::<KeyframeAnchor>())
    }

    /// Records a sequentially observed keyframe anchor, thinning odd entries and doubling stride
    /// whenever the table reaches [`MAX_KEYFRAME_ANCHORS`].
    pub fn record(&mut self, anchor: KeyframeAnchor) {
        if self
            .entries
            .last()
            .is_some_and(|last| anchor.frame_index <= last.frame_index)
        {
            return;
        }
        let take = self.entries.is_empty() || self.seen_count.is_multiple_of(self.stride);
        self.seen_count = self.seen_count.saturating_add(1);
        if !take {
            return;
        }
        if self.entries.len() >= MAX_KEYFRAME_ANCHORS {
            self.thin();
        }
        self.entries.push(anchor);
    }

    fn thin(&mut self) {
        let mut keep = true;
        self.entries.retain(|_| {
            let cur = keep;
            keep = !keep;
            cur
        });
        self.stride = self.stride.saturating_mul(2).max(1);
    }

    /// Binary-searches the latest recorded keyframe anchor with `frame_index <= target_frame`.
    pub fn find_nearest_before(&self, target_frame: u64) -> Option<KeyframeAnchor> {
        if self.entries.is_empty() {
            return None;
        }
        let pos = self
            .entries
            .partition_point(|entry| entry.frame_index <= target_frame);
        if pos > 0 {
            Some(self.entries[pos - 1])
        } else {
            Some(self.entries[0])
        }
    }
}

/// Sparse Vorbis audio page anchor storing a 2-page lookback offset for clean overlap-add priming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioAnchor {
    granule_sample: u64,
    prime_byte_offset: u64,
}

/// Bounded sparse Vorbis anchor table (strictly `<= MAX_KEYFRAME_ANCHORS`).
#[derive(Debug, Clone)]
pub(super) struct SparseAudioAnchorTable {
    entries: Vec<AudioAnchor>,
    stride: u64,
    seen_count: u64,
}

impl SparseAudioAnchorTable {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
            stride: 1,
            seen_count: 0,
        }
    }

    pub(super) fn resident_bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(size_of::<AudioAnchor>())
    }

    pub(super) fn record(&mut self, granule_sample: u64, prime_byte_offset: u64) {
        if self
            .entries
            .last()
            .is_some_and(|last| granule_sample <= last.granule_sample)
        {
            return;
        }
        let take = self.entries.is_empty() || self.seen_count.is_multiple_of(self.stride);
        self.seen_count = self.seen_count.saturating_add(1);
        if !take {
            return;
        }
        if self.entries.len() >= MAX_KEYFRAME_ANCHORS {
            let mut keep = true;
            self.entries.retain(|_| {
                let cur = keep;
                keep = !keep;
                cur
            });
            self.stride = self.stride.saturating_mul(2).max(1);
        }
        self.entries.push(AudioAnchor {
            granule_sample,
            prime_byte_offset,
        });
    }

    /// Returns a byte offset guaranteed to precede the Vorbis landing page by at least 2 Vorbis
    /// pages (or `0` when seeking before the first recorded anchor).
    pub(super) fn find_prime_offset_before(&self, target_sample: u64) -> u64 {
        if target_sample == 0 || self.entries.is_empty() {
            return 0;
        }
        let pos = self
            .entries
            .partition_point(|entry| entry.granule_sample < target_sample);
        if pos > 0 {
            self.entries[pos - 1].prime_byte_offset
        } else {
            0
        }
    }
}

/// Sequential Theora page scanner state populating [`SparseKeyframeTable`] on the fly.
pub(super) struct TheoraStreamIndexer {
    frame_index: u64,
    in_packet: bool,
    headers_seen: u32,
    max_indexed_offset: Option<u64>,
    pub(super) keyframes: SparseKeyframeTable,
    pub(super) observed_video_frames: u64,
}

impl TheoraStreamIndexer {
    pub(super) fn new() -> Self {
        Self {
            frame_index: 0,
            in_packet: false,
            headers_seen: 0,
            max_indexed_offset: None,
            keyframes: SparseKeyframeTable::new(),
            observed_video_frames: 0,
        }
    }

    pub(super) fn mark_headers_seen(&mut self) {
        self.headers_seen = 3;
    }

    pub(super) fn resident_bytes(&self) -> usize {
        self.keyframes.resident_bytes()
    }

    pub(super) fn index_page(&mut self, page: &OwnedOggPage, info: &Info) {
        if self
            .max_indexed_offset
            .is_some_and(|max_off| page.byte_offset <= max_off)
        {
            return;
        }
        self.index_page_from(page, info, 0, 0, 0);
    }

    pub(super) fn index_page_from(
        &mut self,
        page: &OwnedOggPage,
        info: &Info,
        start_seg: usize,
        start_body_pos: usize,
        initial_started_packets: usize,
    ) {
        if start_seg == 0 && !page.is_continued() {
            self.in_packet = false;
        }
        let mut body_pos = start_body_pos;
        let mut started_packets_on_page = initial_started_packets;
        let mut saw_data_packet_on_page = false;

        for &seg in &page.segments[start_seg..] {
            let seg_len = usize::from(seg);
            if !self.in_packet {
                let first_byte = if seg_len > 0 {
                    page.body.get(body_pos).copied()
                } else {
                    None
                };
                let is_header = first_byte.is_some_and(|b| (b & 0x80) != 0);
                if is_header && self.headers_seen < 3 {
                    self.headers_seen += 1;
                } else if !is_header {
                    let is_keyframe = first_byte.is_some_and(|b| (b & 0xC0) == 0);
                    if is_keyframe {
                        self.keyframes.record(KeyframeAnchor {
                            frame_index: self.frame_index,
                            byte_offset: page.byte_offset,
                            skip_packets: started_packets_on_page,
                        });
                    }
                    self.frame_index = self.frame_index.saturating_add(1);
                    saw_data_packet_on_page = true;
                }
                started_packets_on_page += 1;
                self.in_packet = seg == 255;
            } else if seg < 255 {
                self.in_packet = false;
                if self.headers_seen >= 3 {
                    saw_data_packet_on_page = true;
                }
            }
            body_pos = body_pos.saturating_add(seg_len);
        }

        if saw_data_packet_on_page && page.granulepos >= 0 {
            let gp_frame = th_granule_frame(info, page.granulepos);
            if gp_frame >= 0 {
                let gp_end = (gp_frame as u64).saturating_add(1);
                if gp_end > self.frame_index {
                    self.frame_index = gp_end;
                }
            }
        }

        self.max_indexed_offset = Some(page.byte_offset);
        if self.frame_index > self.observed_video_frames {
            self.observed_video_frames = self.frame_index;
        }
    }
}

/// Sequential Vorbis page scanner state populating [`SparseAudioAnchorTable`] with 2-page lookback.
pub(super) struct VorbisStreamIndexer {
    max_indexed_offset: Option<u64>,
    recent_offsets: [Option<u64>; 2],
    pub(super) anchors: SparseAudioAnchorTable,
    pub(super) observed_last_granule: i64,
}

impl VorbisStreamIndexer {
    pub(super) fn new() -> Self {
        Self {
            max_indexed_offset: None,
            recent_offsets: [None, None],
            anchors: SparseAudioAnchorTable::new(),
            observed_last_granule: -1,
        }
    }

    pub(super) fn resident_bytes(&self) -> usize {
        self.anchors.resident_bytes()
    }

    pub(super) fn index_page(&mut self, page: &OwnedOggPage) {
        if self
            .max_indexed_offset
            .is_some_and(|max_off| page.byte_offset <= max_off)
        {
            return;
        }
        let prime_offset = self.recent_offsets[0]
            .or(self.recent_offsets[1])
            .unwrap_or(page.byte_offset);
        self.recent_offsets[0] = self.recent_offsets[1];
        self.recent_offsets[1] = Some(page.byte_offset);

        if page.granulepos >= 0 {
            self.anchors.record(page.granulepos as u64, prime_offset);
            if page.granulepos > self.observed_last_granule {
                self.observed_last_granule = page.granulepos;
            }
        }
        self.max_indexed_offset = Some(page.byte_offset);
    }
}
