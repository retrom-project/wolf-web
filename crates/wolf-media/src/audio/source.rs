//! Reopenable random-access byte source abstraction for streaming audio decoding
//! (zero dependency on `wolf-vfs`), plus offset-based header probing and WAV `smpl` scanning.

use std::io::{self, SeekFrom};
use std::sync::Arc;

use symphonia::core::io::MediaSource;

use super::format::{AudioFormat, detect_audio_format, first_ogg_page_payload};
use super::opus::parse_ogg_opus_end_granule_tail;

/// Maximum leading probe window read when detecting audio container format from a stream.
const FORMAT_PROBE_BYTES: usize = 4096;
/// Maximum `smpl` chunk size read when scanning a RIFF WAV stream for loop markers.
const MAX_WAV_SMPL_CHUNK_BYTES: usize = 64 * 1024;
/// Maximum trailing window scanned for Ogg Opus EOS granulepos (RFC 3533 max page = 65,307 B).
const OGG_OPUS_TAIL_SCAN_BYTES: u64 = 65_536;

/// Minimal random-access read-only byte source for [`super::AudioStream`].
///
/// Implemented directly for `Arc<[u8]>` and `Vec<u8>`, and bridged by hosts (such as `wolf-web`)
/// to streaming archive views without adding any crate dependency from `wolf-media` to `wolf-vfs`.
pub trait AudioByteSource: Send + Sync {
    /// Total logical byte length of the audio stream.
    fn len(&self) -> u64;

    /// Returns `true` when the byte source has length 0.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads up to `buf.len()` bytes starting at `offset`, returning the byte count read (`0` at EOF).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

impl AudioByteSource for Arc<[u8]> {
    fn len(&self) -> u64 {
        (**self).len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= (**self).len() || buf.is_empty() {
            return Ok(0);
        }
        let avail = &self[start..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        Ok(n)
    }
}

impl AudioByteSource for Vec<u8> {
    fn len(&self) -> u64 {
        self.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= self.len() || buf.is_empty() {
            return Ok(0);
        }
        let avail = &self[start..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        Ok(n)
    }
}

/// Reads up to `buf.len()` bytes from `source` at `offset`, looping over short reads until
/// either `buf` is filled or EOF (`0` bytes) is reached.
pub(super) fn read_some_at(
    source: &dyn AudioByteSource,
    offset: u64,
    buf: &mut [u8],
) -> io::Result<usize> {
    let mut written = 0usize;
    while written < buf.len() {
        let n = source.read_at(offset.saturating_add(written as u64), &mut buf[written..])?;
        if n == 0 {
            break;
        }
        written += n;
    }
    Ok(written)
}

/// Seekable `symphonia` [`MediaSource`] cursor over an [`Arc<dyn AudioByteSource>`].
pub(super) struct ByteSourceMediaStream {
    source: Arc<dyn AudioByteSource>,
    pos: u64,
    len: u64,
}

impl ByteSourceMediaStream {
    pub(super) fn new(source: Arc<dyn AudioByteSource>) -> Self {
        let len = source.len();
        Self {
            source,
            pos: 0,
            len,
        }
    }
}

impl io::Read for ByteSourceMediaStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let n = self.source.read_at(self.pos, buf)?;
        self.pos = self.pos.saturating_add(n as u64).min(self.len);
        Ok(n)
    }
}

impl io::Seek for ByteSourceMediaStream {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target: i128 = match pos {
            SeekFrom::Start(off) => i128::from(off),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = u64::try_from(target).unwrap_or(u64::MAX);
        Ok(self.pos)
    }
}

impl MediaSource for ByteSourceMediaStream {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

/// Zero-copy byte-patch overlay for repairing malformed RIFF WAV chunk size headers without
/// materializing large PCM payloads in memory.
struct PatchedAudioByteSource {
    inner: Arc<dyn AudioByteSource>,
    patches: Vec<(u64, [u8; 4])>,
}

impl AudioByteSource for PatchedAudioByteSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        if n == 0 {
            return Ok(0);
        }
        let read_end = offset.saturating_add(n as u64);
        for &(patch_off, patch_bytes) in &self.patches {
            let patch_end = patch_off.saturating_add(4);
            let ov_start = offset.max(patch_off);
            let ov_end = read_end.min(patch_end);
            if ov_start < ov_end {
                let dst_s = (ov_start - offset) as usize;
                let src_s = (ov_start - patch_off) as usize;
                let len = (ov_end - ov_start) as usize;
                buf[dst_s..dst_s + len].copy_from_slice(&patch_bytes[src_s..src_s + len]);
            }
        }
        Ok(n)
    }
}

/// Inspect leading bytes of `source` (plus post-ID3v2 payload offset when needed) to detect
/// the audio format without reading the full stream into RAM.
pub(super) fn detect_audio_format_from_source(
    source: &dyn AudioByteSource,
) -> io::Result<Option<AudioFormat>> {
    let probe_len = usize::try_from(source.len().min(FORMAT_PROBE_BYTES as u64)).unwrap_or(0);
    if probe_len == 0 {
        return Ok(None);
    }
    let mut head = vec![0u8; probe_len];
    let n = read_some_at(source, 0, &mut head)?;
    let head = &head[..n];

    // If an ID3v2 tag is larger than `FORMAT_PROBE_BYTES`, peek past the tag via random access
    // so FLAC-in-ID3 or ADTS-AAC-in-ID3 is still detected accurately.
    if head.len() >= 10
        && &head[..3] == b"ID3"
        && head[3] != 0xFF
        && head[4] != 0xFF
        && head[6..10].iter().all(|&b| (b & 0x80) == 0)
    {
        let tag_size = (u64::from(head[6]) << 21)
            | (u64::from(head[7]) << 14)
            | (u64::from(head[8]) << 7)
            | u64::from(head[9]);
        let footer_len = if (head[5] & 0x10) != 0 { 10u64 } else { 0u64 };
        if let Some(payload_off) = 10u64
            .checked_add(tag_size)
            .and_then(|v| v.checked_add(footer_len))
            && payload_off >= head.len() as u64
            && payload_off < source.len()
        {
            let mut post_id3 = [0u8; 64];
            let m = read_some_at(source, payload_off, &mut post_id3)?;
            if let Some(fmt) = detect_audio_format(&post_id3[..m]) {
                return Ok(Some(fmt));
            }
            return Ok(Some(AudioFormat::Mp3));
        }
    }

    Ok(detect_audio_format(head))
}

/// Extract the first forward loop `(start_frame, length_frames)` from a RIFF WAV `smpl` chunk
/// by walking only 8-byte chunk headers via random access (never reading `data` chunk samples).
pub(super) fn parse_wav_smpl_loop_from_source(source: &dyn AudioByteSource) -> Option<(u64, u64)> {
    let total_len = source.len();
    if total_len < 12 {
        return None;
    }
    let mut riff = [0u8; 12];
    if read_some_at(source, 0, &mut riff).ok()? < 12
        || &riff[..4] != b"RIFF"
        || &riff[8..12] != b"WAVE"
    {
        return None;
    }

    let mut offset = 12u64;
    let mut hdr = [0u8; 8];
    while offset.checked_add(8).is_some_and(|end| end <= total_len) {
        if read_some_at(source, offset, &mut hdr).ok()? < 8 {
            break;
        }
        let id = &hdr[0..4];
        let chunk_len = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let data_start = offset + 8;
        let data_end = data_start.checked_add(chunk_len)?;
        if data_end > total_len {
            break;
        }
        if id == b"smpl" && chunk_len >= 60 {
            let read_len = usize::try_from(chunk_len.min(MAX_WAV_SMPL_CHUNK_BYTES as u64)).ok()?;
            let mut chunk = vec![0u8; read_len];
            if read_some_at(source, data_start, &mut chunk).ok()? >= 60 {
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
        }
        offset = data_end.checked_add(chunk_len & 1)?;
    }
    None
}

/// Extract the final valid Ogg page's granule position for an Opus stream by reading only the
/// leading BOS page and the trailing 65 KiB of `source`.
pub(super) fn parse_ogg_opus_end_granule_from_source(source: &dyn AudioByteSource) -> Option<u64> {
    let total_len = source.len();
    if total_len < 35 {
        return None;
    }
    let head_len = usize::try_from(total_len.min(FORMAT_PROBE_BYTES as u64)).ok()?;
    let mut head = vec![0u8; head_len];
    let n = read_some_at(source, 0, &mut head).ok()?;
    let head = &head[..n];
    let first_payload = first_ogg_page_payload(head)?;
    if !first_payload.starts_with(b"OpusHead") {
        return None;
    }
    let bos_serial = u32::from_le_bytes(head[14..18].try_into().ok()?);

    let tail_start = total_len.saturating_sub(OGG_OPUS_TAIL_SCAN_BYTES);
    let tail_len = usize::try_from(total_len - tail_start).ok()?;
    let mut tail = vec![0u8; tail_len];
    let m = read_some_at(source, tail_start, &mut tail).ok()?;
    parse_ogg_opus_end_granule_tail(&tail[..m], bos_serial)
}

/// Repairs undersized top-level `RIFF` size headers or oversized trailing child chunk sizes
/// in legacy Windows WAV streams via a zero-copy 4-byte patch overlay.
pub(super) fn repair_riff_wav_source(
    source: Arc<dyn AudioByteSource>,
) -> Option<Arc<dyn AudioByteSource>> {
    let total_len = source.len();
    if total_len < 12 {
        return None;
    }
    let mut riff = [0u8; 12];
    if read_some_at(source.as_ref(), 0, &mut riff).ok()? < 12
        || &riff[0..4] != b"RIFF"
        || &riff[8..12] != b"WAVE"
    {
        return None;
    }
    let actual_riff_size = u32::try_from(total_len - 8).ok()?;
    let declared_riff_size = u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]]);
    let mut patches = Vec::new();
    if declared_riff_size != actual_riff_size {
        patches.push((4u64, actual_riff_size.to_le_bytes()));
    }

    let mut off = 12u64;
    let mut hdr = [0u8; 8];
    while off.checked_add(8).is_some_and(|end| end <= total_len) {
        if read_some_at(source.as_ref(), off, &mut hdr).ok()? < 8 {
            break;
        }
        let sz = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let max_payload = total_len - (off + 8);
        if sz > max_payload {
            let clamped = u32::try_from(max_payload).ok()?;
            patches.push((off + 4, clamped.to_le_bytes()));
            break;
        }
        let step = 8u64.saturating_add(sz).saturating_add(sz & 1);
        if step == 0 {
            break;
        }
        off = off.saturating_add(step);
    }

    if patches.is_empty() {
        None
    } else {
        Some(Arc::new(PatchedAudioByteSource {
            inner: source,
            patches,
        }))
    }
}
