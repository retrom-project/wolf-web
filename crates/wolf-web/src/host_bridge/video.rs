//! Streaming VFS video chunk reader (`> 2 MiB` `.ogv` files) and non-materializing header probe.
//!
//! Keeps large `.ogv` files on lazy [`RandomAccessSource`] handles (`DxaRawStreamSource` /
//! `DxaEdgeHuffmanSource` / SAB loose files) so `wolf-web.wasm` never materializes full multi-hundred
//! megabyte videos via `vfs.read_bytes()`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use wolf_core::host::HostError;
use wolf_vfs::RandomAccessSource;

use super::WebHostBridge;
use crate::error::WebHostError;

/// Size threshold (`2 MiB`) above which `.ogv` files use chunked streaming into `wolf-ogv.wasm`.
pub const OGV_STREAMING_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;

/// Hard upper bound (`1 MiB`) for a single ranged video chunk read.
pub const MAX_VIDEO_CHUNK_BYTES: usize = 1024 * 1024;

/// Leading bytes read during non-materializing `.ogv` dimension probing (`op=150`).
pub const OGV_HEADER_PROBE_BYTES: usize = 64 * 1024;

/// Returns `true` if `path` has an `.ogv` extension (ASCII case-insensitive).
pub(crate) fn is_ogv_path(path: &str) -> bool {
    Path::new(path.trim())
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ogv"))
}

/// Reads up to `max_bytes` (clamped to [`MAX_VIDEO_CHUNK_BYTES`]) starting at `offset` from a
/// random-access VFS source without materializing the rest of the file.
pub(crate) fn read_source_range(
    source: &dyn RandomAccessSource,
    offset: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, WebHostError> {
    let total = source.len();
    if offset >= total || max_bytes == 0 {
        return Ok(Vec::new());
    }
    let capped = max_bytes.min(MAX_VIDEO_CHUNK_BYTES);
    let to_read = (total - offset).min(capped as u64) as usize;
    let mut buf = vec![0u8; to_read];
    let mut filled = 0usize;
    while filled < to_read {
        let n = source.read_at(offset.saturating_add(filled as u64), &mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled = filled.saturating_add(n);
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Active streaming video VFS sources keyed by WOLF `picture_id`.
#[derive(Default)]
pub(crate) struct VideoStreamStore {
    streams: BTreeMap<i32, Arc<dyn RandomAccessSource>>,
}

impl VideoStreamStore {
    pub(crate) fn open(&mut self, picture_id: i32, source: Arc<dyn RandomAccessSource>) -> u64 {
        let total = source.len();
        self.streams.insert(picture_id, source);
        total
    }

    pub(crate) fn read_chunk(
        &self,
        picture_id: i32,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, WebHostError> {
        let Some(source) = self.streams.get(&picture_id) else {
            return Err(WebHostError::Host(HostError::NotFound(format!(
                "video stream picture_id={picture_id}"
            ))));
        };
        read_source_range(source.as_ref(), offset, max_bytes)
    }

    pub(crate) fn close(&mut self, picture_id: i32) {
        self.streams.remove(&picture_id);
    }

    pub(crate) fn clear(&mut self) {
        self.streams.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.streams.len()
    }
}

impl WebHostBridge {
    /// Opens a lazy random-access VFS stream for `picture_id` without materializing the video file
    /// into memory, returning the total byte length of the video stream.
    pub fn open_video_stream(&mut self, picture_id: i32, path: &str) -> Result<u64, WebHostError> {
        let source = self.assets.open_vfs_source(path)?;
        Ok(self.video_streams.open(picture_id, source))
    }

    /// Reads up to `max_bytes` (clamped to [`MAX_VIDEO_CHUNK_BYTES`]) starting at `offset` from an
    /// active streaming video source opened via [`Self::open_video_stream`].
    pub fn read_video_chunk(
        &self,
        picture_id: i32,
        offset: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>, WebHostError> {
        self.video_streams.read_chunk(picture_id, offset, max_bytes)
    }

    /// Releases the streaming video VFS handle associated with `picture_id`.
    pub fn close_video_stream(&mut self, picture_id: i32) {
        self.video_streams.close(picture_id);
    }

    /// Releases all active streaming video VFS handles (e.g., on session close or reset).
    pub fn close_all_video_streams(&mut self) {
        self.video_streams.clear();
    }
}
