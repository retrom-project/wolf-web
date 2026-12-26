//! Lightweight RFC 3533 Ogg page scanner, stream cursor, and keyframe/audio index.

use std::collections::VecDeque;
use std::mem::size_of;

use theora_rs::{Info, th_granule_frame};

/// Minimal metadata for a single Ogg page within an in-memory byte slice.
#[derive(Debug, Clone, Copy)]
pub struct OggPageRef {
    pub seg_start: usize,
    pub seg_count: u8,
    pub body_offset: usize,
    pub body_len: usize,
    pub header_type: u8,
    pub granulepos: i64,
    pub serial: u32,
}

impl OggPageRef {
    #[inline]
    pub fn is_continued(&self) -> bool {
        (self.header_type & 0x01) != 0
    }

    #[inline]
    pub fn is_bos(&self) -> bool {
        (self.header_type & 0x02) != 0
    }

    #[inline]
    pub fn is_eos(&self) -> bool {
        (self.header_type & 0x04) != 0
    }

    /// Returns the index within `0..seg_count` of the last segment that finishes a packet
    /// (`lacing < 255`) on this page, if any.
    pub fn last_terminating_segment(&self, data: &[u8]) -> Option<usize> {
        let segs = &data[self.seg_start..self.seg_start + usize::from(self.seg_count)];
        segs.iter().rposition(|&b| b < 255)
    }
}

/// Complete decoded Ogg packet from a single logical bitstream.
#[derive(Debug, Clone)]
pub struct DemuxedPacket {
    pub data: Vec<u8>,
    pub b_o_s: bool,
    pub e_o_s: bool,
    pub granulepos: i64,
}

/// Keyframe entry recorded during the fast Ogg page header scan for O(log N) video seeking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyframeEntry {
    /// Index into the video stream's `pages` slice.
    pub page_idx: usize,
    /// Number of newly-starting packets to skip on `page_idx` (after any leading continuation)
    /// before reaching this keyframe packet.
    pub skip_packets: usize,
    /// Zero-based presentation frame index of this keyframe (including prior 0-byte dup frames).
    pub frame_index: u64,
}

/// Result of scanning an entire Ogg file for Theora video + optional Vorbis audio streams.
#[derive(Debug)]
pub struct OggIndex {
    pub theora_pages: Vec<OggPageRef>,
    pub vorbis_pages: Vec<OggPageRef>,
    pub video_keyframes: Vec<KeyframeEntry>,
    pub total_video_frames: u64,
    pub last_vorbis_granule: i64,
}

/// Scans an in-memory Ogg container once (zero copies) and partitions pages into the first
/// Theora logical bitstream (`\x80theora`) and optional first Vorbis logical bitstream (`\x01vorbis`).
pub fn scan_ogg(data: &[u8]) -> Result<OggIndex, String> {
    let mut pos = 0usize;
    let mut theora_serial: Option<u32> = None;
    let mut vorbis_serial: Option<u32> = None;
    let mut theora_pages = Vec::new();
    let mut vorbis_pages = Vec::new();
    let mut last_vorbis_granule = -1i64;

    while pos + 27 <= data.len() {
        if &data[pos..pos + 4] != b"OggS" {
            match find_oggs(data, pos + 1) {
                Some(next) => pos = next,
                None => break,
            }
            if pos + 27 > data.len() {
                break;
            }
        }
        // Ogg capture pattern version must be 0.
        if data[pos + 4] != 0 {
            pos += 1;
            continue;
        }
        let header_type = data[pos + 5];
        let Ok(granule_bytes) = data[pos + 6..pos + 14].try_into() else {
            break;
        };
        let granulepos = i64::from_le_bytes(granule_bytes);
        let Ok(serial_bytes) = data[pos + 14..pos + 18].try_into() else {
            break;
        };
        let serial = u32::from_le_bytes(serial_bytes);
        let seg_count = data[pos + 26];
        let seg_start = pos + 27;
        let body_offset = seg_start + usize::from(seg_count);
        if body_offset > data.len() {
            break;
        }
        let body_len: usize = data[seg_start..body_offset]
            .iter()
            .map(|&b| usize::from(b))
            .sum();
        let next_pos = match body_offset.checked_add(body_len) {
            Some(end) if end <= data.len() => end,
            _ => break,
        };

        let page = OggPageRef {
            seg_start,
            seg_count,
            body_offset,
            body_len,
            header_type,
            granulepos,
            serial,
        };

        if page.is_bos() && body_len >= 7 {
            let body = &data[body_offset..body_offset + body_len];
            if theora_serial.is_none() && body[0] == 0x80 && &body[1..7] == b"theora" {
                theora_serial = Some(serial);
            } else if vorbis_serial.is_none() && body[0] == 0x01 && &body[1..7] == b"vorbis" {
                vorbis_serial = Some(serial);
            }
        }

        if Some(serial) == theora_serial {
            theora_pages.push(page);
        } else if Some(serial) == vorbis_serial {
            if granulepos >= 0 {
                last_vorbis_granule = granulepos;
            }
            vorbis_pages.push(page);
        }

        pos = next_pos;
    }

    if theora_pages.is_empty() {
        return Err("no Ogg Theora logical bitstream found".to_string());
    }

    Ok(OggIndex {
        theora_pages,
        vorbis_pages,
        video_keyframes: Vec::new(),
        total_video_frames: 0,
        last_vorbis_granule,
    })
}

fn find_oggs(data: &[u8], start: usize) -> Option<usize> {
    if start + 4 > data.len() {
        return None;
    }
    data[start..]
        .windows(4)
        .position(|w| w == b"OggS")
        .map(|rel| start + rel)
}

/// Builds the Theora keyframe seek index and computes total presentation frame count using
/// exact `th_granule_frame` synchronization (accurately handling `TH_ENCCTL_SET_DUP_COUNT`
/// granulepos skips as well as 0-byte duplicate packets).
pub fn index_theora_keyframes(
    data: &[u8],
    pages: &[OggPageRef],
    info: &Info,
) -> (Vec<KeyframeEntry>, u64) {
    let mut keyframes = Vec::new();
    let mut frame_index = 0u64;
    let mut in_packet = false;
    let mut headers_seen = 0u32;

    for (page_idx, page) in pages.iter().enumerate() {
        let segs = &data[page.seg_start..page.seg_start + usize::from(page.seg_count)];
        let mut body_pos = 0usize;
        let mut started_packets_on_page = 0usize;
        let mut saw_data_packet_on_page = false;

        if !page.is_continued() {
            in_packet = false;
        }

        for &seg in segs {
            let seg_len = usize::from(seg);
            if !in_packet {
                let first_byte = if seg_len > 0 {
                    data.get(page.body_offset + body_pos).copied()
                } else {
                    None
                };

                let is_header = first_byte.is_some_and(|b| (b & 0x80) != 0);
                if is_header && headers_seen < 3 {
                    headers_seen += 1;
                } else if !is_header {
                    // Data packet (including 0-byte duplicate/dropped frame packets).
                    let is_keyframe = first_byte.is_some_and(|b| (b & 0xC0) == 0);
                    if is_keyframe {
                        keyframes.push(KeyframeEntry {
                            page_idx,
                            skip_packets: started_packets_on_page,
                            frame_index,
                        });
                    }
                    frame_index = frame_index.saturating_add(1);
                    saw_data_packet_on_page = true;
                }

                started_packets_on_page += 1;
                in_packet = seg == 255;
            } else if seg < 255 {
                in_packet = false;
                if headers_seen >= 3 {
                    saw_data_packet_on_page = true;
                }
            }

            body_pos = body_pos.saturating_add(seg_len);
        }

        // Sync presentation frame cursor to page granulepos end time (handles libtheora DUP_COUNT).
        if saw_data_packet_on_page && page.granulepos >= 0 {
            let gp_frame = th_granule_frame(info, page.granulepos);
            if gp_frame >= 0 {
                let gp_end = (gp_frame as u64).saturating_add(1);
                if gp_end > frame_index {
                    frame_index = gp_end;
                }
            }
        }
    }

    (keyframes, frame_index)
}

/// Stateful packet cursor over a single logical bitstream's indexed [`OggPageRef`] list.
#[derive(Debug, Clone)]
pub struct OggStreamCursor {
    page_idx: usize,
    seg_idx: usize,
    body_pos: usize,
    pending: Vec<u8>,
    packet_started: bool,
    packet_bos: bool,
    skip_leading_continuation: bool,
}

impl Default for OggStreamCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl OggStreamCursor {
    pub fn new() -> Self {
        Self {
            page_idx: 0,
            seg_idx: 0,
            body_pos: 0,
            pending: Vec::new(),
            packet_started: false,
            packet_bos: false,
            skip_leading_continuation: false,
        }
    }

    /// Resets the cursor to the beginning of `page_idx`. If that page starts with a
    /// continuation fragment from an earlier page, the fragment is automatically skipped.
    pub fn seek_to_page(&mut self, page_idx: usize, pages: &[OggPageRef]) {
        self.page_idx = page_idx;
        self.seg_idx = 0;
        self.body_pos = 0;
        self.pending.clear();
        self.packet_started = false;
        self.packet_bos = false;
        self.skip_leading_continuation = pages.get(page_idx).is_some_and(OggPageRef::is_continued);
    }

    /// Reads the next complete packet from `pages`, returning `None` at EOF.
    pub fn next_packet(&mut self, data: &[u8], pages: &[OggPageRef]) -> Option<DemuxedPacket> {
        while self.page_idx < pages.len() {
            let page = pages[self.page_idx];
            let seg_count = usize::from(page.seg_count);
            let segs = &data[page.seg_start..page.seg_start + seg_count];

            if self.seg_idx == 0 && !page.is_continued() {
                self.skip_leading_continuation = false;
                if self.packet_started {
                    // Previous page ended mid-packet, but this page doesn't continue it; discard
                    // the broken partial packet cleanly.
                    self.pending.clear();
                    self.packet_started = false;
                    self.packet_bos = false;
                }
            }

            while self.seg_idx < seg_count {
                let seg = segs[self.seg_idx];
                let seg_len = usize::from(seg);
                let chunk = &data
                    [page.body_offset + self.body_pos..page.body_offset + self.body_pos + seg_len];
                let cur_seg_idx = self.seg_idx;
                self.seg_idx += 1;
                self.body_pos += seg_len;

                if self.skip_leading_continuation {
                    if seg < 255 {
                        self.skip_leading_continuation = false;
                    }
                    continue;
                }

                if !self.packet_started {
                    self.packet_started = true;
                    self.packet_bos = page.is_bos() && cur_seg_idx == 0;
                }
                self.pending.extend_from_slice(chunk);

                if seg < 255 {
                    let is_last_on_page = page.last_terminating_segment(data) == Some(cur_seg_idx);
                    let packet = DemuxedPacket {
                        data: std::mem::take(&mut self.pending),
                        b_o_s: self.packet_bos,
                        e_o_s: page.is_eos() && is_last_on_page,
                        granulepos: if is_last_on_page { page.granulepos } else { -1 },
                    };
                    self.packet_started = false;
                    self.packet_bos = false;

                    if self.seg_idx >= seg_count {
                        self.page_idx += 1;
                        self.seg_idx = 0;
                        self.body_pos = 0;
                    }
                    return Some(packet);
                }
            }

            self.page_idx += 1;
            self.seg_idx = 0;
            self.body_pos = 0;
        }
        None
    }

    /// Current page index (points to the page currently being read or next to read).
    #[inline]
    pub fn current_page_idx(&self) -> usize {
        self.page_idx
    }
}

/// Owned Ogg page produced by [`IncrementalOggParser`] for bounded streaming playback.
#[derive(Debug, Clone)]
pub struct OwnedOggPage {
    /// Exact byte offset of this page's `"OggS"` capture pattern in the underlying VFS stream.
    pub byte_offset: u64,
    pub header_type: u8,
    pub granulepos: i64,
    pub serial: u32,
    pub segments: Vec<u8>,
    pub body: Vec<u8>,
}

impl OwnedOggPage {
    #[inline]
    pub fn is_continued(&self) -> bool {
        (self.header_type & 0x01) != 0
    }

    #[inline]
    pub fn is_bos(&self) -> bool {
        (self.header_type & 0x02) != 0
    }

    #[inline]
    pub fn is_eos(&self) -> bool {
        (self.header_type & 0x04) != 0
    }

    /// Returns the index within `0..segments.len()` of the last segment that finishes a packet
    /// (`lacing < 255`) on this page, if any.
    pub fn last_terminating_segment(&self) -> Option<usize> {
        self.segments.iter().rposition(|&b| b < 255)
    }

    /// Approximate resident heap memory owned by this page (struct + segment table + body).
    #[inline]
    pub fn resident_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.segments.capacity())
            .saturating_add(self.body.capacity())
    }
}

/// Incremental RFC 3533 Ogg page framer that accepts arbitrarily chunked byte slices (including
/// splits across `"OggS"` capture patterns, 27-byte headers, segment tables, and page bodies).
#[derive(Debug, Default)]
pub struct IncrementalOggParser {
    buf: Vec<u8>,
    buf_offset: usize,
    stream_byte_offset: u64,
    theora_serial: Option<u32>,
    vorbis_serial: Option<u32>,
}

impl IncrementalOggParser {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub const fn stream_byte_offset(&self) -> u64 {
        self.stream_byte_offset
    }

    #[inline]
    pub const fn theora_serial(&self) -> Option<u32> {
        self.theora_serial
    }

    #[inline]
    pub const fn vorbis_serial(&self) -> Option<u32> {
        self.vorbis_serial
    }

    /// Exact next byte offset expected from the producer (start of unparsed buffer + buffered tail).
    #[inline]
    pub fn next_input_byte_offset(&self) -> u64 {
        let pending = self.buf.len().saturating_sub(self.buf_offset) as u64;
        self.stream_byte_offset.saturating_add(pending)
    }

    #[inline]
    pub fn resident_bytes(&self) -> usize {
        self.buf.capacity()
    }

    /// Appends a raw chunk of Ogg stream bytes into the parser's staging buffer.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<(), String> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.buf_offset >= self.buf.len() {
            self.buf.clear();
            self.buf_offset = 0;
        }
        self.buf
            .try_reserve(chunk.len())
            .map_err(|_| format!("failed to reserve {} bytes in Ogg parser", chunk.len()))?;
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    /// Clears all buffered unparsed bytes and repositions the stream offset for a seek/loop reload.
    pub fn reset_at_offset(&mut self, byte_offset: u64) {
        self.buf.clear();
        self.buf.shrink_to_fit();
        self.buf_offset = 0;
        self.stream_byte_offset = byte_offset;
    }

    fn compact_if_needed(&mut self) {
        if self.buf_offset >= self.buf.len() {
            self.buf.clear();
            self.buf_offset = 0;
            if self.buf.capacity() > 32_768 {
                self.buf.shrink_to(0);
            }
        } else if self.buf_offset >= 65_536 {
            self.buf.drain(..self.buf_offset);
            self.buf_offset = 0;
        }
    }

    fn inspect_bos_serial(&mut self, page: &OwnedOggPage) {
        if !page.is_bos() || page.body.len() < 7 {
            return;
        }
        if self.theora_serial.is_none() && page.body[0] == 0x80 && &page.body[1..7] == b"theora" {
            self.theora_serial = Some(page.serial);
        } else if self.vorbis_serial.is_none()
            && page.body[0] == 0x01
            && &page.body[1..7] == b"vorbis"
        {
            self.vorbis_serial = Some(page.serial);
        }
    }

    /// Extracts the next complete [`OwnedOggPage`] if all header, segment table, and body bytes
    /// are available; otherwise leaves partial bytes buffered and returns `None`.
    pub fn next_page(&mut self) -> Result<Option<OwnedOggPage>, String> {
        loop {
            let slice = &self.buf[self.buf_offset..];
            if slice.len() < 4 {
                self.compact_if_needed();
                return Ok(None);
            }
            if &slice[..4] != b"OggS" {
                if let Some(next) = find_oggs(slice, 1) {
                    self.buf_offset += next;
                    self.stream_byte_offset = self.stream_byte_offset.saturating_add(next as u64);
                    continue;
                }
                // Preserve the last 3 bytes in case `"Ogg"` spans a chunk boundary before `"S"`.
                let discard = slice.len().saturating_sub(3);
                self.buf_offset += discard;
                self.stream_byte_offset = self.stream_byte_offset.saturating_add(discard as u64);
                self.compact_if_needed();
                return Ok(None);
            }
            if slice.len() < 27 {
                self.compact_if_needed();
                return Ok(None);
            }
            if slice[4] != 0 {
                self.buf_offset += 1;
                self.stream_byte_offset = self.stream_byte_offset.saturating_add(1);
                continue;
            }
            let header_type = slice[5];
            let Ok(granule_bytes) = slice[6..14].try_into() else {
                return Ok(None);
            };
            let granulepos = i64::from_le_bytes(granule_bytes);
            let Ok(serial_bytes) = slice[14..18].try_into() else {
                return Ok(None);
            };
            let serial = u32::from_le_bytes(serial_bytes);
            let seg_count = usize::from(slice[26]);
            let header_end = 27 + seg_count;
            if slice.len() < header_end {
                self.compact_if_needed();
                return Ok(None);
            }
            let body_len: usize = slice[27..header_end].iter().map(|&b| usize::from(b)).sum();
            let Some(page_len) = header_end.checked_add(body_len) else {
                return Err("Ogg page size overflow".to_string());
            };
            if slice.len() < page_len {
                self.compact_if_needed();
                return Ok(None);
            }

            let page_byte_offset = self.stream_byte_offset;
            let mut segments = Vec::new();
            segments
                .try_reserve_exact(seg_count)
                .map_err(|_| "Ogg page segment allocation failed".to_string())?;
            segments.extend_from_slice(&slice[27..header_end]);

            let mut body = Vec::new();
            body.try_reserve_exact(body_len)
                .map_err(|_| format!("Ogg page body allocation failed ({body_len} bytes)"))?;
            body.extend_from_slice(&slice[header_end..page_len]);

            self.buf_offset += page_len;
            self.stream_byte_offset = self.stream_byte_offset.saturating_add(page_len as u64);
            self.compact_if_needed();

            let page = OwnedOggPage {
                byte_offset: page_byte_offset,
                header_type,
                granulepos,
                serial,
                segments,
                body,
            };
            self.inspect_bos_serial(&page);
            return Ok(Some(page));
        }
    }
}

/// Bounded streaming packet reassembler over a FIFO queue of [`OwnedOggPage`]s.
///
/// Pages are popped and freed from the front of the queue the moment their final segment is
/// consumed so streaming memory stays bounded regardless of total video size.
#[derive(Debug, Default)]
pub struct StreamingPacketQueue {
    pages: VecDeque<OwnedOggPage>,
    queued_page_bytes: usize,
    seg_idx: usize,
    body_pos: usize,
    pending: Vec<u8>,
    packet_started: bool,
    packet_bos: bool,
    skip_leading_continuation: bool,
    discard_leading_continuation_on_first_page: bool,
}

impl StreamingPacketQueue {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn resident_bytes(&self) -> usize {
        let unused_slot_bytes = self
            .pages
            .capacity()
            .saturating_sub(self.pages.len())
            .saturating_mul(size_of::<OwnedOggPage>());
        self.queued_page_bytes
            .saturating_add(self.pending.capacity())
            .saturating_add(unused_slot_bytes)
    }

    #[inline]
    pub fn queued_page_count(&self) -> usize {
        self.pages.len()
    }

    #[inline]
    pub fn front_page(&self) -> Option<&OwnedOggPage> {
        self.pages.front()
    }

    #[inline]
    pub const fn front_seg_idx(&self) -> usize {
        self.seg_idx
    }

    #[inline]
    pub const fn front_body_pos(&self) -> usize {
        self.body_pos
    }

    pub fn push_page(&mut self, page: OwnedOggPage) {
        if self.discard_leading_continuation_on_first_page {
            self.discard_leading_continuation_on_first_page = false;
            self.skip_leading_continuation = page.is_continued();
        }
        self.queued_page_bytes = self.queued_page_bytes.saturating_add(page.resident_bytes());
        self.pages.push_back(page);
    }

    /// Clears all queued pages and partial packet state, releasing their memory immediately.
    pub fn clear(&mut self, discard_leading_continuation: bool) {
        self.pages.clear();
        self.pages.shrink_to_fit();
        self.queued_page_bytes = 0;
        self.seg_idx = 0;
        self.body_pos = 0;
        self.pending.clear();
        self.pending.shrink_to_fit();
        self.packet_started = false;
        self.packet_bos = false;
        self.skip_leading_continuation = false;
        self.discard_leading_continuation_on_first_page = discard_leading_continuation;
    }

    /// Returns `true` if at least one complete (terminated) packet is currently available in the
    /// queue without consuming any pages.
    pub fn has_complete_packet(&self) -> bool {
        let mut skip_cont = self.skip_leading_continuation;
        for (idx, page) in self.pages.iter().enumerate() {
            if (idx > 0 || self.seg_idx == 0) && !page.is_continued() {
                skip_cont = false;
            }
            let start_seg = if idx == 0 { self.seg_idx } else { 0 };
            for &seg in &page.segments[start_seg..] {
                if skip_cont {
                    if seg < 255 {
                        skip_cont = false;
                    }
                    continue;
                }
                if seg < 255 {
                    return true;
                }
            }
        }
        false
    }

    fn pop_front_page(&mut self) {
        if let Some(done) = self.pages.pop_front() {
            self.queued_page_bytes = self.queued_page_bytes.saturating_sub(done.resident_bytes());
        }
        self.seg_idx = 0;
        self.body_pos = 0;
        if self.pages.is_empty() && self.pages.capacity() > 64 {
            self.pages.shrink_to(16);
        } else if self.pages.capacity() > 256
            && self.pages.len().saturating_mul(4) < self.pages.capacity()
        {
            let target = self.pages.len().saturating_mul(2).max(64);
            self.pages.shrink_to(target);
        }
        if self.pending.is_empty() && self.pending.capacity() > 16_384 {
            self.pending.shrink_to(0);
        }
    }

    /// Drops the oldest queued front pages until `self.resident_bytes() <= target_bytes` (or empty),
    /// resetting partial-packet reassembly to the new front page boundary. Returns pages dropped.
    pub fn drop_oldest_pages_until(&mut self, target_bytes: usize) -> usize {
        let mut dropped = 0usize;
        while self.resident_bytes() > target_bytes && !self.pages.is_empty() {
            self.pop_front_page();
            dropped = dropped.saturating_add(1);
        }
        if dropped > 0 {
            self.pending.clear();
            if self.pending.capacity() > 16_384 {
                self.pending.shrink_to(0);
            }
            self.packet_started = false;
            self.packet_bos = false;
            if let Some(front) = self.pages.front() {
                self.skip_leading_continuation = front.is_continued();
                self.discard_leading_continuation_on_first_page = false;
            } else {
                self.skip_leading_continuation = false;
                self.discard_leading_continuation_on_first_page = true;
            }
        }
        dropped
    }

    /// Pops and returns the next complete packet, immediately freeing every front page once all
    /// of its segments have been consumed.
    pub fn next_packet(&mut self) -> Option<DemuxedPacket> {
        while !self.pages.is_empty() {
            if self.seg_idx == 0 {
                let is_continued = self.pages.front().is_some_and(OwnedOggPage::is_continued);
                if !is_continued {
                    self.skip_leading_continuation = false;
                    if self.packet_started {
                        self.pending.clear();
                        self.packet_started = false;
                        self.packet_bos = false;
                    }
                }
            }

            let mut finished_packet: Option<DemuxedPacket> = None;
            let mut page_exhausted = false;

            if let Some(page) = self.pages.front() {
                let seg_count = page.segments.len();
                while self.seg_idx < seg_count {
                    let seg = page.segments[self.seg_idx];
                    let seg_len = usize::from(seg);
                    let end = self.body_pos.saturating_add(seg_len);
                    let chunk = page.body.get(self.body_pos..end).unwrap_or(&[]);
                    let cur_seg_idx = self.seg_idx;
                    self.seg_idx += 1;
                    self.body_pos = end;

                    if self.skip_leading_continuation {
                        if seg < 255 {
                            self.skip_leading_continuation = false;
                        }
                        continue;
                    }

                    if !self.packet_started {
                        self.packet_started = true;
                        self.packet_bos = page.is_bos() && cur_seg_idx == 0;
                    }
                    self.pending.extend_from_slice(chunk);

                    if seg < 255 {
                        let is_last_on_page = page.last_terminating_segment() == Some(cur_seg_idx);
                        finished_packet = Some(DemuxedPacket {
                            data: std::mem::take(&mut self.pending),
                            b_o_s: self.packet_bos,
                            e_o_s: page.is_eos() && is_last_on_page,
                            granulepos: if is_last_on_page { page.granulepos } else { -1 },
                        });
                        self.packet_started = false;
                        self.packet_bos = false;
                        page_exhausted = self.seg_idx >= seg_count;
                        break;
                    }
                }
                if finished_packet.is_none() {
                    page_exhausted = true;
                }
            }

            if page_exhausted {
                self.pop_front_page();
            }
            if finished_packet.is_some() {
                return finished_packet;
            }
        }
        None
    }
}
