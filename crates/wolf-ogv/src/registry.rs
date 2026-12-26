//! Safe handle-table registry for the `wolf-ogv` WASM ABI.
//!
//! All staging buffers and decoder instances are owned inside safe Rust `HashMap`s indexed by
//! monotonically increasing `u32` handles (never reused) so JS callers can never trigger
//! double-free, invalid-pointer UB, or ABA handle aliasing.

use std::collections::HashMap;

use theora_rs::PixelFmt;

use crate::player::{DecodeVideoResult, OgvPlayer};

/// Hard ceiling for a single `.ogv` staging allocation (256 MiB).
pub const MAX_OGV_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Hard ceiling for cumulative live `.ogv` staging allocations across all handles (256 MiB).
pub const MAX_TOTAL_OGV_STAGING_BYTES: usize = 256 * 1024 * 1024;

/// Hard ceiling for stereo PCM frames decoded per FFI call so the return value always fits
/// safely in a non-negative `i32` and cannot trigger runaway single-call allocations.
pub const MAX_AUDIO_DECODE_FRAMES: u32 = 65_536;

pub struct Registry {
    next_buf_id: u32,
    next_player_id: u32,
    staging: HashMap<u32, Vec<u8>>,
    staging_total_bytes: usize,
    staging_limit_bytes: usize,
    players: HashMap<u32, OgvPlayer>,
    last_error: String,
}

impl Registry {
    pub fn new() -> Self {
        Self::with_staging_limit(MAX_TOTAL_OGV_STAGING_BYTES)
    }

    pub fn with_staging_limit(staging_limit_bytes: usize) -> Self {
        Self {
            next_buf_id: 1,
            next_player_id: 1,
            staging: HashMap::new(),
            staging_total_bytes: 0,
            staging_limit_bytes,
            players: HashMap::new(),
            last_error: String::new(),
        }
    }

    #[cfg(test)]
    pub const fn staging_total_bytes(&self) -> usize {
        self.staging_total_bytes
    }

    pub fn set_error(&mut self, msg: String) {
        self.last_error = msg;
    }

    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    /// Allocates a zero-initialized staging buffer of `len` bytes using fallible reservation.
    /// Enforces both the per-buffer ceiling ([`MAX_OGV_BUFFER_BYTES`]) and cumulative live staging
    /// quota (`staging_limit_bytes`, defaulting to [`MAX_TOTAL_OGV_STAGING_BYTES`]).
    /// Returns a monotonic buffer handle `> 0`, or `0` on invalid size, quota exceeded, OOM, or
    /// handle exhaustion.
    pub fn buf_alloc(&mut self, len: u32) -> u32 {
        let len_usize = len as usize;
        if len_usize == 0 || len_usize > MAX_OGV_BUFFER_BYTES {
            self.set_error(format!(
                "invalid OGV buffer size {len_usize} (limit {MAX_OGV_BUFFER_BYTES})"
            ));
            return 0;
        }
        let Some(next_total) = self.staging_total_bytes.checked_add(len_usize) else {
            self.set_error(format!(
                "OGV staging quota overflow requesting {len_usize} bytes with {} bytes staged",
                self.staging_total_bytes
            ));
            return 0;
        };
        if next_total > self.staging_limit_bytes {
            self.set_error(format!(
                "OGV staging quota exceeded: requested {len_usize} bytes with {} bytes staged (limit {})",
                self.staging_total_bytes, self.staging_limit_bytes
            ));
            return 0;
        }
        let Some(next_id) = self.next_buf_id.checked_add(1) else {
            self.set_error("OGV staging buffer handle space exhausted".to_string());
            return 0;
        };
        let mut buf = Vec::new();
        if buf.try_reserve_exact(len_usize).is_err() {
            self.set_error(format!(
                "failed to allocate {len_usize} bytes for OGV buffer"
            ));
            return 0;
        }
        buf.resize(len_usize, 0);
        let id = self.next_buf_id;
        self.next_buf_id = next_id;
        self.staging.insert(id, buf);
        self.staging_total_bytes = next_total;
        id
    }

    pub fn buf_slice(&self, buf_id: u32) -> Option<&[u8]> {
        self.staging.get(&buf_id).map(Vec::as_slice)
    }

    #[cfg(test)]
    pub fn buf_slice_mut(&mut self, buf_id: u32) -> Option<&mut [u8]> {
        self.staging.get_mut(&buf_id).map(Vec::as_mut_slice)
    }

    pub fn buf_free(&mut self, buf_id: u32) -> bool {
        if let Some(buf) = self.staging.remove(&buf_id) {
            self.staging_total_bytes = self.staging_total_bytes.saturating_sub(buf.len());
            true
        } else {
            false
        }
    }

    /// Consumes the staging buffer `buf_id` (always releasing its staging quota even if opening
    /// fails) and opens an `OgvPlayer`.
    /// Returns a monotonic player handle `> 0`, or `0` on error.
    pub fn open_buf(&mut self, buf_id: u32) -> u32 {
        let Some(data) = self.staging.remove(&buf_id) else {
            self.set_error(format!("invalid OGV staging buffer handle {buf_id}"));
            return 0;
        };
        self.staging_total_bytes = self.staging_total_bytes.saturating_sub(data.len());
        if data.is_empty() {
            self.set_error("empty OGV buffer".to_string());
            return 0;
        }
        let Some(next_id) = self.next_player_id.checked_add(1) else {
            self.set_error("OGV player handle space exhausted".to_string());
            return 0;
        };
        match OgvPlayer::open(data) {
            Ok(player) => {
                let id = self.next_player_id;
                self.next_player_id = next_id;
                self.players.insert(id, player);
                id
            }
            Err(err) => {
                self.set_error(err);
                0
            }
        }
    }

    pub fn close_player(&mut self, handle: u32) -> bool {
        self.players.remove(&handle).is_some()
    }

    pub fn player(&self, handle: u32) -> Option<&OgvPlayer> {
        self.players.get(&handle)
    }

    pub fn player_mut(&mut self, handle: u32) -> Option<&mut OgvPlayer> {
        self.players.get_mut(&handle)
    }

    pub fn pixel_format_code(&self, handle: u32) -> u32 {
        self.player(handle)
            .map_or(0, |p| pixel_fmt_to_abi_code(p.metadata().pixel_fmt))
    }

    pub fn decode_video_frame(&mut self, handle: u32, skip_rgba: bool) -> i32 {
        let Some(player) = self.player_mut(handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.decode_video_frame(skip_rgba) {
            Ok(DecodeVideoResult::Eof) => 0,
            Ok(DecodeVideoResult::DecodedFrame) => 1,
            Ok(DecodeVideoResult::DuplicateFrame) => 2,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    pub fn seek_video_ms(&mut self, handle: u32, target_ms: f64) -> i32 {
        let Some(player) = self.player_mut(handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.seek_video_ms(target_ms) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    pub fn decode_audio(&mut self, handle: u32, max_frames: u32) -> i32 {
        let clamped = max_frames.min(MAX_AUDIO_DECODE_FRAMES) as usize;
        let Some(player) = self.player_mut(handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.decode_audio(clamped) {
            Ok(frames) => {
                if let Ok(n) = i32::try_from(frames) {
                    n
                } else {
                    self.set_error(format!("decoded audio frame count overflow: {frames}"));
                    -1
                }
            }
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    pub fn seek_audio_ms(&mut self, handle: u32, target_ms: f64) -> i32 {
        let Some(player) = self.player_mut(handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.seek_audio_ms(target_ms) {
            Ok(()) => 0,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }
}

pub const fn pixel_fmt_to_abi_code(fmt: PixelFmt) -> u32 {
    match fmt {
        PixelFmt::Pf420 => 420,
        PixelFmt::Pf422 => 422,
        PixelFmt::Pf444 => 444,
        PixelFmt::Reserved => 0,
    }
}
