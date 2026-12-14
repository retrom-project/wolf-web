//! Loop-point metadata extraction (`LOOPSTART`/`LOOPLENGTH`/`LOOPEND`, WAV `smpl`) and clamping.

use symphonia::core::meta::{Metadata, MetadataRevision, Value};

/// Resolve `(loop_start, loop_end)` within `0..=total_frames` with `loop_start < loop_end`.
pub(crate) fn resolve_loop_bounds(
    total_frames: usize,
    loop_start_frames: Option<u64>,
    loop_length_frames: Option<u64>,
) -> (usize, usize) {
    let (s, e) =
        resolve_loop_bounds_u64(total_frames as u64, loop_start_frames, loop_length_frames);
    (s as usize, e as usize)
}

/// Resolve `(loop_start, loop_end)` in `u64` frame coordinates with `loop_start < loop_end`.
pub(crate) fn resolve_loop_bounds_u64(
    total_frames: u64,
    loop_start_frames: Option<u64>,
    loop_length_frames: Option<u64>,
) -> (u64, u64) {
    if total_frames == 0 {
        return (0, 0);
    }
    let start = match loop_start_frames {
        Some(s) if s < total_frames => s,
        _ => 0,
    };
    let end = match loop_length_frames {
        Some(len) if len > 0 => start.saturating_add(len).min(total_frames),
        _ => total_frames,
    };
    if end <= start {
        (0, total_frames)
    } else {
        (start, end)
    }
}

#[derive(Default)]
pub(super) struct LoopTags {
    loop_start: Option<u64>,
    loop_length: Option<u64>,
    loop_end: Option<u64>,
}

pub(super) fn scan_metadata(mut meta: Metadata<'_>, out: &mut LoopTags) {
    loop {
        if let Some(rev) = meta.current() {
            collect_loop_tags(rev, out);
        }
        if meta.pop().is_none() {
            break;
        }
    }
}

fn collect_loop_tags(rev: &MetadataRevision, out: &mut LoopTags) {
    for tag in rev.tags() {
        let raw_key = tag.key.trim();
        // Handle plain Vorbis/FLAC/OpusTags keys (`LOOPSTART`) as well as qualified
        // MP4/iTunes freeform (`com.apple.iTunes:LOOPSTART`) and ID3v2 `TXXX:LOOPSTART`.
        let key = raw_key.rsplit(':').next().unwrap_or(raw_key).trim();
        if key.eq_ignore_ascii_case("LOOPSTART") || key.eq_ignore_ascii_case("LOOP_START") {
            if let Some(v) = parse_tag_u64(&tag.value) {
                out.loop_start = Some(v);
            }
        } else if key.eq_ignore_ascii_case("LOOPLENGTH") || key.eq_ignore_ascii_case("LOOP_LENGTH")
        {
            if let Some(v) = parse_tag_u64(&tag.value) {
                out.loop_length = Some(v);
            }
        } else if (key.eq_ignore_ascii_case("LOOPEND") || key.eq_ignore_ascii_case("LOOP_END"))
            && let Some(v) = parse_tag_u64(&tag.value)
        {
            out.loop_end = Some(v);
        }
    }
}

fn parse_tag_u64(value: &Value) -> Option<u64> {
    match value {
        Value::UnsignedInt(v) => Some(*v),
        Value::SignedInt(v) if *v >= 0 => Some(*v as u64),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub(super) fn finalize_loop_tags(
    tags: LoopTags,
    wav_smpl_loop: Option<(u64, u64)>,
) -> (Option<u64>, Option<u64>) {
    if tags.loop_start.is_some() || tags.loop_length.is_some() {
        let length = tags
            .loop_length
            .or_else(|| match (tags.loop_start, tags.loop_end) {
                (Some(start), Some(end)) if end > start => Some(end - start),
                _ => None,
            });
        return (tags.loop_start, length);
    }
    if let Some((start, length)) = wav_smpl_loop {
        return (Some(start), Some(length));
    }
    (None, None)
}

/// Extract the first forward loop `(start_frame, length_frames)` from a WAV `smpl` chunk, if present.
pub(super) fn parse_wav_smpl_loop(bytes: &[u8]) -> Option<(u64, u64)> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    while offset.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let id = &bytes[offset..offset + 4];
        let chunk_len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        offset += 8;
        let data_end = offset.checked_add(chunk_len)?;
        if data_end > bytes.len() {
            break;
        }
        if id == b"smpl" && chunk_len >= 60 {
            let chunk = &bytes[offset..data_end];
            let num_loops = u32::from_le_bytes(chunk[28..32].try_into().ok()?);
            if num_loops > 0 {
                let start = u32::from_le_bytes(chunk[44..48].try_into().ok()?);
                let end = u32::from_le_bytes(chunk[48..52].try_into().ok()?);
                if end >= start {
                    let length = u64::from(end) - u64::from(start) + 1;
                    return Some((u64::from(start), length));
                }
            }
        }
        offset = data_end.checked_add(chunk_len % 2)?;
    }
    None
}
