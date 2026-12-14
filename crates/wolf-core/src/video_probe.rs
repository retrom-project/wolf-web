//! Lightweight, zero-dependency video container dimension probing and WOLF video path helpers.
//!
//! Parses header metadata for MP4/MOV/M4V (ISOBMFF), WebM/MKV (EBML), Ogg Theora (`.ogv`),
//! and AVI (`RIFF`) so `wolf-core` can compute exact picture anchors and `op=124` width/height
//! queries on tick 0 before an asynchronous browser `<video>` element finishes decoding.

const MAX_VIDEO_DIM: u32 = 8192;

/// Video file extensions recognized by WOLF `op=150` file pictures.
const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".m4v", ".webm", ".ogv", ".mov", ".avi", ".wmv", ".mpg", ".mpeg", ".mkv",
];

/// Returns `true` if `path` ends with a WOLF-recognized video extension (ASCII case-insensitive).
pub fn is_video_picture_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    VIDEO_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

/// Exact native WOLF RPG Editor video loop naming convention (`GamePro.exe` `0x9851F0`):
/// deliberately case-specific (`_loop.` or `_LOOP.`).
pub fn is_looping_video_name(path: &str) -> bool {
    path.contains("_loop.") || path.contains("_LOOP.")
}

/// Attempts to extract `[width, height]` pixel dimensions from common video container headers.
///
/// Never panics on malformed or truncated inputs; returns `None` when the container format is
/// unrecognized or dimensions cannot be determined cleanly.
pub fn probe_video_dimensions(bytes: &[u8]) -> Option<[u32; 2]> {
    if bytes.len() < 12 {
        return None;
    }
    if let Some(dims) = probe_avi(bytes) {
        return Some(dims);
    }
    if let Some(dims) = probe_ogg_theora(bytes) {
        return Some(dims);
    }
    if let Some(dims) = probe_ebml_webm(bytes) {
        return Some(dims);
    }
    probe_isobmff_mp4(bytes)
}

fn valid_dims(w: u32, h: u32) -> Option<[u32; 2]> {
    if (1..=MAX_VIDEO_DIM).contains(&w) && (1..=MAX_VIDEO_DIM).contains(&h) {
        Some([w, h])
    } else {
        None
    }
}

fn read_be_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

fn read_be_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_be_u64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off.checked_add(8)?)?;
    Some(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_le_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

// ---------------------------------------------------------------------------
// MP4 / MOV / M4V (ISOBMFF box walker)
// ---------------------------------------------------------------------------

fn probe_isobmff_mp4(bytes: &[u8]) -> Option<[u32; 2]> {
    // Quick check that at least one plausible top-level box exists (`ftyp`, `moov`, `mdat`, `free`, `wide`).
    let first_type = bytes.get(4..8)?;
    if !matches!(
        first_type,
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot"
    ) {
        return None;
    }
    walk_isobmff_boxes(bytes, 0, bytes.len(), 0)
}

fn walk_isobmff_boxes(bytes: &[u8], start: usize, end: usize, depth: u8) -> Option<[u32; 2]> {
    if depth > 8 || start >= end {
        return None;
    }
    let mut pos = start;
    let mut steps = 0usize;
    while pos + 8 <= end && steps < 4096 {
        steps += 1;
        let size32 = read_be_u32(bytes, pos)?;
        let box_type = bytes.get(pos + 4..pos + 8)?;
        let (header_len, box_end) = if size32 == 0 {
            (8usize, end)
        } else if size32 == 1 {
            let size64 = usize::try_from(read_be_u64(bytes, pos + 8)?).ok()?;
            if size64 < 16 {
                return None;
            }
            (16usize, pos.checked_add(size64)?.min(end))
        } else {
            let sz = size32 as usize;
            if sz < 8 {
                return None;
            }
            (8usize, pos.checked_add(sz)?.min(end))
        };
        if box_end <= pos {
            return None;
        }
        let payload_start = pos + header_len;
        match box_type {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
                if let Some(dims) = walk_isobmff_boxes(bytes, payload_start, box_end, depth + 1) {
                    return Some(dims);
                }
            }
            b"tkhd" => {
                if let Some(dims) = parse_tkhd(&bytes[payload_start..box_end]) {
                    return Some(dims);
                }
            }
            b"stsd" => {
                if let Some(dims) = parse_stsd_video(&bytes[payload_start..box_end]) {
                    return Some(dims);
                }
            }
            _ => {}
        }
        pos = box_end;
    }
    None
}

fn parse_tkhd(payload: &[u8]) -> Option<[u32; 2]> {
    let version = *payload.first()?;
    let (w_off, h_off) = match version {
        0 => (76usize, 80usize),
        1 => (88usize, 92usize),
        _ => return None,
    };
    let w_fixed = read_be_u32(payload, w_off)?;
    let h_fixed = read_be_u32(payload, h_off)?;
    let w = w_fixed >> 16;
    let h = h_fixed >> 16;
    valid_dims(w, h)
}

fn parse_stsd_video(payload: &[u8]) -> Option<[u32; 2]> {
    // FullBox: 4 bytes version/flags, 4 bytes entry_count, then sample entries.
    if payload.len() < 8 {
        return None;
    }
    let count = read_be_u32(payload, 4)?.min(16);
    let mut pos = 8usize;
    for _ in 0..count {
        let entry_size = read_be_u32(payload, pos)? as usize;
        if entry_size < 36 || pos + entry_size > payload.len() {
            break;
        }
        let fmt = payload.get(pos + 4..pos + 8)?;
        let is_video_codec = matches!(
            fmt,
            b"avc1"
                | b"avc3"
                | b"hev1"
                | b"hvc1"
                | b"mp4v"
                | b"vp08"
                | b"vp09"
                | b"av01"
                | b"jpeg"
                | b"mjpa"
                | b"mjpb"
        );
        if is_video_codec {
            // VisualSampleEntry: 8 (header) + 6 (reserved) + 2 (data_ref_idx) + 16 (predef/res) = 32
            let w = u32::from(read_be_u16(payload, pos + 32)?);
            let h = u32::from(read_be_u16(payload, pos + 34)?);
            if let Some(dims) = valid_dims(w, h) {
                return Some(dims);
            }
        }
        pos += entry_size;
    }
    None
}

// ---------------------------------------------------------------------------
// WebM / Matroska (EBML)
// ---------------------------------------------------------------------------

fn probe_ebml_webm(bytes: &[u8]) -> Option<[u32; 2]> {
    if bytes.get(0..4) != Some(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return None;
    }
    // Scan the header window (first 512 KiB is plenty for WebM/MKV Tracks).
    let limit = bytes.len().min(512 * 1024);
    walk_ebml(bytes, 0, limit, 0)
}

fn read_ebml_id(bytes: &[u8], pos: usize, end: usize) -> Option<(u32, usize)> {
    let first = *bytes.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > end {
        return None;
    }
    let mut id = 0u32;
    for i in 0..len {
        id = (id << 8) | u32::from(bytes[pos + i]);
    }
    Some((id, len))
}

fn read_ebml_size(bytes: &[u8], pos: usize, end: usize) -> Option<(Option<usize>, usize)> {
    let first = *bytes.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > end {
        return None;
    }
    let mask = if len == 8 {
        0u8
    } else {
        (1u8 << (8 - len)) - 1
    };
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for i in 1..len {
        let b = bytes[pos + i];
        val = (val << 8) | u64::from(b);
        if b != 0xFF {
            all_ones = false;
        }
    }
    if all_ones {
        Some((None, len))
    } else {
        Some((usize::try_from(val).ok(), len))
    }
}

fn read_ebml_uint(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut v = 0u64;
    for &b in bytes {
        v = (v << 8) | u64::from(b);
    }
    u32::try_from(v).ok()
}

fn walk_ebml(bytes: &[u8], start: usize, end: usize, depth: u8) -> Option<[u32; 2]> {
    if depth > 6 || start >= end {
        return None;
    }
    let mut pos = start;
    let mut steps = 0usize;
    let mut video_w: Option<u32> = None;
    let mut video_h: Option<u32> = None;
    while pos < end && steps < 4096 {
        steps += 1;
        let (id, id_len) = read_ebml_id(bytes, pos, end)?;
        let (size_opt, sz_len) = read_ebml_size(bytes, pos + id_len, end)?;
        let payload_start = pos + id_len + sz_len;
        let elem_end = match size_opt {
            Some(sz) => payload_start.checked_add(sz)?.min(end),
            None => end,
        };
        match id {
            // Segment (0x18538067), Tracks (0x1654AE6B), TrackEntry (0xAE), Video (0xE0)
            0x1853_8067 | 0x1654_AE6B | 0xAE | 0xE0 => {
                if let Some(dims) = walk_ebml(bytes, payload_start, elem_end, depth + 1) {
                    return Some(dims);
                }
            }
            0xB0 => {
                // PixelWidth
                video_w = read_ebml_uint(&bytes[payload_start..elem_end]);
            }
            0xBA => {
                // PixelHeight
                video_h = read_ebml_uint(&bytes[payload_start..elem_end]);
            }
            _ => {}
        }
        if let (Some(w), Some(h)) = (video_w, video_h)
            && let Some(dims) = valid_dims(w, h)
        {
            return Some(dims);
        }
        if elem_end <= pos {
            break;
        }
        pos = elem_end;
    }
    None
}

// ---------------------------------------------------------------------------
// Ogg Theora (`.ogv`)
// ---------------------------------------------------------------------------

fn probe_ogg_theora(bytes: &[u8]) -> Option<[u32; 2]> {
    if bytes.get(0..4) != Some(b"OggS") {
        return None;
    }
    let window = &bytes[..bytes.len().min(65_536)];
    let needle = b"\x80theora";
    let idx = window.windows(needle.len()).position(|w| w == needle)?;
    let hdr = window.get(idx..idx + 22)?;
    // Theora identification header:
    // +10..+12: FMBW (16-bit), +12..+14: FMBH (16-bit)
    // +14..+17: PICW (24-bit BE), +17..+20: PICH (24-bit BE)
    let picw = (u32::from(hdr[14]) << 16) | (u32::from(hdr[15]) << 8) | u32::from(hdr[16]);
    let pich = (u32::from(hdr[17]) << 16) | (u32::from(hdr[18]) << 8) | u32::from(hdr[19]);
    if let Some(dims) = valid_dims(picw, pich) {
        return Some(dims);
    }
    let fmbw = u32::from(read_be_u16(hdr, 10)?).saturating_mul(16);
    let fmbh = u32::from(read_be_u16(hdr, 12)?).saturating_mul(16);
    valid_dims(fmbw, fmbh)
}

// ---------------------------------------------------------------------------
// AVI (`RIFF....AVI `)
// ---------------------------------------------------------------------------

fn probe_avi(bytes: &[u8]) -> Option<[u32; 2]> {
    if bytes.get(0..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"AVI ") {
        return None;
    }
    let window = &bytes[..bytes.len().min(4096)];
    let idx = window.windows(4).position(|w| w == b"avih")?;
    // `avih` (4) + chunk_size (4) + 8 DWORDs (32 bytes) -> dwWidth at +40, dwHeight at +44
    let w = read_le_u32(window, idx + 40)?;
    let h = read_le_u32(window, idx + 44)?;
    valid_dims(w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn detects_video_paths_and_loop_names() {
        assert!(is_video_picture_path("Movie/intro.mp4"));
        assert!(is_video_picture_path("Picture/TITLE_LOOP.MP4"));
        assert!(is_video_picture_path("Data/Video/op.webm"));
        assert!(is_video_picture_path("clip.ogv"));
        assert!(!is_video_picture_path("Picture/hero.png"));
        assert!(!is_video_picture_path("<SCREENSHOT>"));
        assert!(!is_video_picture_path(""));

        assert!(is_looping_video_name("Movie/bg_loop.mp4"));
        assert!(is_looping_video_name("Movie/bg_LOOP.mp4"));
        assert!(!is_looping_video_name("Movie/bg_Loop.mp4"));
        assert!(!is_looping_video_name("Movie/intro.mp4"));
    }

    #[test]
    fn probes_mp4_tkhd_dimensions() {
        let mut tkhd = vec![0u8; 84];
        tkhd[0] = 0; // version 0
        tkhd[76..80].copy_from_slice(&(640u32 << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(360u32 << 16).to_be_bytes());
        let trak = box_wrap(b"trak", &box_wrap(b"tkhd", &tkhd));
        let moov = box_wrap(b"moov", &trak);
        let mut mp4 = box_wrap(b"ftyp", b"isom\x00\x00\x02\x00isom");
        mp4.extend_from_slice(&moov);
        assert_eq!(probe_video_dimensions(&mp4), Some([640, 360]));
    }

    #[test]
    fn probes_webm_ebml_dimensions() {
        // EBML header + Segment -> Tracks -> TrackEntry -> Video(PixelWidth=320, PixelHeight=240)
        let mut video_payload = Vec::new();
        video_payload.extend_from_slice(&[0xB0, 0x82, 0x01, 0x40]); // PixelWidth = 320
        video_payload.extend_from_slice(&[0xBA, 0x81, 0xF0]); // PixelHeight = 240
        let mut video_el = vec![0xE0, 0x80 | (video_payload.len() as u8)];
        video_el.extend_from_slice(&video_payload);
        let mut track_entry = vec![0xAE, 0x80 | (video_el.len() as u8)];
        track_entry.extend_from_slice(&video_el);
        let mut tracks = vec![0x16, 0x54, 0xAE, 0x6B, 0x80 | (track_entry.len() as u8)];
        tracks.extend_from_slice(&track_entry);
        let mut seg = vec![0x18, 0x53, 0x80, 0x67, 0x80 | (tracks.len() as u8)];
        seg.extend_from_slice(&tracks);
        let mut webm = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80]; // empty EBML header
        webm.extend_from_slice(&seg);
        assert_eq!(probe_video_dimensions(&webm), Some([320, 240]));
    }

    #[test]
    fn probes_ogg_theora_and_avi_dimensions() {
        let mut ogv = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x16".to_vec();
        let mut theora = vec![0u8; 22];
        theora[0..7].copy_from_slice(b"\x80theora");
        theora[14..17].copy_from_slice(&[0x00, 0x03, 0x20]); // 800
        theora[17..20].copy_from_slice(&[0x00, 0x02, 0x58]); // 600
        ogv.extend_from_slice(&theora);
        assert_eq!(probe_video_dimensions(&ogv), Some([800, 600]));

        let mut avi =
            b"RIFF\x40\x00\x00\x00AVI LIST\x38\x00\x00\x00hdrlavih\x38\x00\x00\x00".to_vec();
        avi.extend_from_slice(&[0u8; 32]);
        avi.extend_from_slice(&480u32.to_le_bytes());
        avi.extend_from_slice(&270u32.to_le_bytes());
        assert_eq!(probe_video_dimensions(&avi), Some([480, 270]));
    }
}
