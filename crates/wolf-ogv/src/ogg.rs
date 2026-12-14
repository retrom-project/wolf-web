//! Lightweight RFC 3533 Ogg page scanner, stream cursor, and keyframe/audio index.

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

            if self.seg_idx == 0 && !page.is_continued() && self.packet_started {
                // Previous page ended mid-packet, but this page doesn't continue it; discard
                // the broken partial packet cleanly.
                self.pending.clear();
                self.packet_started = false;
                self.packet_bos = false;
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
