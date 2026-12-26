//! Safe handle-table registry and unified global memory ledger for the `wolf-ogv` WASM ABI.
//!
//! All staging buffers, whole-buffer players, and streaming players are owned inside safe Rust
//! `HashMap`s indexed by monotonically increasing `u32` handles (never reused) and governed by a
//! single global memory quota (`staging_total_bytes + active_players_resident_bytes <= 256 MiB`).

use std::collections::HashMap;

use theora_rs::PixelFmt;

use crate::player::{OgvPlayer, VideoMetadata};
use crate::stream::{StreamDecodeAudioResult, StreamDecodeVideoResult, StreamingOgvPlayer};

/// Hard ceiling for a single `.ogv` staging allocation (`256 MiB`).
pub const MAX_OGV_BUFFER_BYTES: usize = 256 * 1024 * 1024;

/// Hard ceiling for cumulative live `.ogv` memory across all staging buffers and active players (`256 MiB`).
pub const MAX_TOTAL_OGV_MEMORY_BYTES: usize = 256 * 1024 * 1024;

/// Backwards-compatible alias for [`MAX_TOTAL_OGV_MEMORY_BYTES`].
#[cfg(test)]
pub const MAX_TOTAL_OGV_STAGING_BYTES: usize = MAX_TOTAL_OGV_MEMORY_BYTES;

/// Hard ceiling for stereo PCM frames decoded per FFI call so the return value always fits
/// safely in a non-negative `i32` and cannot trigger runaway single-call allocations.
pub const MAX_AUDIO_DECODE_FRAMES: u32 = 65_536;

/// Special `ogv_decode_audio` return code indicating a streaming player needs more chunks (not EOF).
pub const AUDIO_DECODE_NEED_MORE_DATA: i32 = -2;

/// Special `ogv_seek_video_ms` return code indicating a streaming player initiated a seek reload.
pub const VIDEO_SEEK_RELOAD_REQUIRED: i32 = 2;

pub enum PlayerInstance {
    Buffered(Box<OgvPlayer>),
    Streaming(Box<StreamingOgvPlayer>),
}

impl PlayerInstance {
    pub fn metadata(&self) -> VideoMetadata {
        match self {
            Self::Buffered(p) => p.metadata(),
            Self::Streaming(p) => p.metadata(),
        }
    }

    pub fn last_video_pts_ms(&self) -> f64 {
        match self {
            Self::Buffered(p) => p.last_video_pts_ms(),
            Self::Streaming(p) => p.last_video_pts_ms(),
        }
    }

    pub fn next_video_pts_ms(&self) -> f64 {
        match self {
            Self::Buffered(p) => p.next_video_pts_ms(),
            Self::Streaming(p) => p.next_video_pts_ms(),
        }
    }

    pub fn rgba_frame(&self) -> &[u8] {
        match self {
            Self::Buffered(p) => p.rgba_frame(),
            Self::Streaming(p) => p.rgba_frame(),
        }
    }

    pub fn last_audio_pts_ms(&self) -> f64 {
        match self {
            Self::Buffered(p) => p.last_audio_pts_ms(),
            Self::Streaming(p) => p.last_audio_pts_ms(),
        }
    }

    pub fn audio_pcm(&self) -> &[f32] {
        match self {
            Self::Buffered(p) => p.audio_pcm(),
            Self::Streaming(p) => p.audio_pcm(),
        }
    }

    pub fn resident_bytes(&self) -> usize {
        match self {
            Self::Buffered(p) => p.resident_bytes(),
            Self::Streaming(p) => p.resident_bytes(),
        }
    }
}

struct PlayerSlot {
    player: PlayerInstance,
    accounted_bytes: usize,
}

pub struct Registry {
    next_buf_id: u32,
    next_player_id: u32,
    staging: HashMap<u32, Vec<u8>>,
    staging_total_bytes: usize,
    active_players_resident_bytes: usize,
    memory_limit_bytes: usize,
    players: HashMap<u32, PlayerSlot>,
    last_error: String,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self::with_memory_limit(MAX_TOTAL_OGV_MEMORY_BYTES)
    }

    pub fn with_memory_limit(memory_limit_bytes: usize) -> Self {
        Self {
            next_buf_id: 1,
            next_player_id: 1,
            staging: HashMap::new(),
            staging_total_bytes: 0,
            active_players_resident_bytes: 0,
            memory_limit_bytes,
            players: HashMap::new(),
            last_error: String::new(),
        }
    }

    #[cfg(test)]
    pub fn with_staging_limit(limit_bytes: usize) -> Self {
        Self::with_memory_limit(limit_bytes)
    }

    #[cfg(test)]
    pub const fn staging_total_bytes(&self) -> usize {
        self.staging_total_bytes
    }

    #[cfg(test)]
    pub const fn active_players_resident_bytes(&self) -> usize {
        self.active_players_resident_bytes
    }

    pub const fn total_memory_bytes(&self) -> usize {
        self.staging_total_bytes
            .saturating_add(self.active_players_resident_bytes)
    }

    pub fn active_players(&self) -> usize {
        self.players.len()
    }

    pub fn resident_bytes_u32(&self) -> u32 {
        u32::try_from(self.total_memory_bytes()).unwrap_or(u32::MAX)
    }

    pub fn active_players_u32(&self) -> u32 {
        u32::try_from(self.active_players()).unwrap_or(u32::MAX)
    }

    fn available_headroom(&self) -> usize {
        self.memory_limit_bytes
            .saturating_sub(self.total_memory_bytes())
    }

    fn sync_player_memory(&mut self, handle: u32) {
        if let Some(slot) = self.players.get_mut(&handle) {
            let latest = slot.player.resident_bytes();
            self.active_players_resident_bytes = self
                .active_players_resident_bytes
                .saturating_sub(slot.accounted_bytes)
                .saturating_add(latest);
            slot.accounted_bytes = latest;
        }
    }

    pub fn set_error(&mut self, msg: String) {
        self.last_error = msg;
    }

    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    /// Allocates a zero-initialized staging buffer of `len` bytes using fallible reservation.
    /// Enforces both [`MAX_OGV_BUFFER_BYTES`] and the unified global memory ledger
    /// (`staging_total_bytes + active_players_resident_bytes <= memory_limit_bytes`).
    pub fn buf_alloc(&mut self, len: u32) -> u32 {
        let len_usize = len as usize;
        if len_usize == 0 || len_usize > MAX_OGV_BUFFER_BYTES {
            self.set_error(format!(
                "invalid OGV buffer size {len_usize} (limit {MAX_OGV_BUFFER_BYTES})"
            ));
            return 0;
        }
        let Some(next_total) = self.total_memory_bytes().checked_add(len_usize) else {
            self.set_error(format!(
                "OGV memory quota overflow requesting {len_usize} bytes with {} bytes resident",
                self.total_memory_bytes()
            ));
            return 0;
        };
        if next_total > self.memory_limit_bytes {
            self.set_error(format!(
                "OGV memory quota exceeded: requested {len_usize} bytes with {} bytes staged + {} bytes active (limit {})",
                self.staging_total_bytes,
                self.active_players_resident_bytes,
                self.memory_limit_bytes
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
        self.staging_total_bytes = self.staging_total_bytes.saturating_add(len_usize);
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

    fn take_staging(&mut self, buf_id: u32) -> Option<Vec<u8>> {
        let buf = self.staging.remove(&buf_id)?;
        self.staging_total_bytes = self.staging_total_bytes.saturating_sub(buf.len());
        Some(buf)
    }

    /// Consumes the staging buffer `buf_id` (always releasing its staging quota even if opening
    /// fails) and opens a buffered [`OgvPlayer`], accounting its full resident bytes against the
    /// unified global quota.
    pub fn open_buf(&mut self, buf_id: u32) -> u32 {
        let Some(data) = self.take_staging(buf_id) else {
            self.set_error(format!("invalid OGV staging buffer handle {buf_id}"));
            return 0;
        };
        if data.is_empty() {
            self.set_error("empty OGV buffer".to_string());
            return 0;
        }
        let Some(next_id) = self.next_player_id.checked_add(1) else {
            self.set_error("OGV player handle space exhausted".to_string());
            return 0;
        };
        let headroom = self.available_headroom();
        match OgvPlayer::open_with_memory_limit(data, headroom) {
            Ok(player) => {
                let resident = player.resident_bytes();
                if resident > headroom {
                    self.set_error(format!(
                        "OGV memory quota exceeded: player requires {resident} bytes (available {headroom})"
                    ));
                    return 0;
                }
                let id = self.next_player_id;
                self.next_player_id = next_id;
                self.active_players_resident_bytes =
                    self.active_players_resident_bytes.saturating_add(resident);
                self.players.insert(
                    id,
                    PlayerSlot {
                        player: PlayerInstance::Buffered(Box::new(player)),
                        accounted_bytes: resident,
                    },
                );
                id
            }
            Err(err) => {
                self.set_error(err);
                0
            }
        }
    }

    /// Opens an incremental [`StreamingOgvPlayer`] with `total_bytes = (hi << 32) | lo`.
    pub fn stream_open(&mut self, total_bytes_lo: u32, total_bytes_hi: u32) -> u32 {
        let Some(next_id) = self.next_player_id.checked_add(1) else {
            self.set_error("OGV player handle space exhausted".to_string());
            return 0;
        };
        let total_bytes = (u64::from(total_bytes_hi) << 32) | u64::from(total_bytes_lo);
        let player = StreamingOgvPlayer::new(total_bytes);
        let resident = player.resident_bytes();
        let headroom = self.available_headroom();
        if resident > headroom {
            self.set_error(format!(
                "OGV memory quota exceeded opening stream ({resident} > {headroom})"
            ));
            return 0;
        }
        let id = self.next_player_id;
        self.next_player_id = next_id;
        self.active_players_resident_bytes =
            self.active_players_resident_bytes.saturating_add(resident);
        self.players.insert(
            id,
            PlayerSlot {
                player: PlayerInstance::Streaming(Box::new(player)),
                accounted_bytes: resident,
            },
        );
        id
    }

    /// Consumes staging buffer `buf_id` and feeds it into streaming player `player_id`.
    /// Returns `StreamPushOutcome as i32` (`0` ok, `1` seek frame ready, `2` seek EOF) or `-1`.
    pub fn stream_push_chunk(&mut self, player_id: u32, buf_id: u32) -> i32 {
        let Some(chunk) = self.take_staging(buf_id) else {
            self.set_error(format!("invalid OGV staging buffer handle {buf_id}"));
            return -1;
        };
        let headroom = self.available_headroom();
        let res = match self.players.get_mut(&player_id) {
            Some(slot) => match &mut slot.player {
                PlayerInstance::Streaming(stream) => stream.push_chunk(&chunk, headroom),
                PlayerInstance::Buffered(_) => {
                    Err("OGV handle is not a streaming player".to_string())
                }
            },
            None => Err("invalid OGV handle".to_string()),
        };
        self.sync_player_memory(player_id);
        match res {
            Ok(outcome) => outcome as i32,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    /// Signals EOF on streaming player `player_id`.
    pub fn stream_set_eof(&mut self, player_id: u32) -> i32 {
        let headroom = self.available_headroom();
        let res = match self.players.get_mut(&player_id) {
            Some(slot) => match &mut slot.player {
                PlayerInstance::Streaming(stream) => stream.set_eof(headroom),
                PlayerInstance::Buffered(_) => {
                    Err("OGV handle is not a streaming player".to_string())
                }
            },
            None => Err("invalid OGV handle".to_string()),
        };
        self.sync_player_memory(player_id);
        match res {
            Ok(outcome) => outcome as i32,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    pub fn stream_buffer_state(&self, player_id: u32) -> i32 {
        match self.players.get(&player_id).map(|s| &s.player) {
            Some(PlayerInstance::Streaming(stream)) => stream.buffer_state() as i32,
            _ => -1,
        }
    }

    pub fn stream_target_byte_offset(&self, player_id: u32) -> f64 {
        match self.players.get(&player_id).map(|s| &s.player) {
            Some(PlayerInstance::Streaming(stream)) => stream.target_byte_offset() as f64,
            _ => -1.0,
        }
    }

    pub fn close_player(&mut self, handle: u32) -> bool {
        if let Some(slot) = self.players.remove(&handle) {
            self.active_players_resident_bytes = self
                .active_players_resident_bytes
                .saturating_sub(slot.accounted_bytes);
            true
        } else {
            false
        }
    }

    pub fn player(&self, handle: u32) -> Option<&PlayerInstance> {
        self.players.get(&handle).map(|slot| &slot.player)
    }

    pub fn pixel_format_code(&self, handle: u32) -> u32 {
        self.player(handle)
            .map_or(0, |p| pixel_fmt_to_abi_code(p.metadata().pixel_fmt))
    }

    pub fn decode_video_frame(&mut self, handle: u32, skip_rgba: bool) -> i32 {
        let Some(slot) = self.players.get_mut(&handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        let res = match &mut slot.player {
            PlayerInstance::Buffered(p) => p
                .decode_video_frame(skip_rgba)
                .map(StreamDecodeVideoResult::from),
            PlayerInstance::Streaming(p) => p.decode_video_frame(skip_rgba),
        };
        self.sync_player_memory(handle);
        match res {
            Ok(result) => result as i32,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    pub fn seek_video_ms(&mut self, handle: u32, target_ms: f64) -> i32 {
        let Some(slot) = self.players.get_mut(&handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        let res = match &mut slot.player {
            PlayerInstance::Buffered(p) => p.seek_video_ms(target_ms).map(i32::from),
            PlayerInstance::Streaming(p) => p
                .seek_video_ms(target_ms)
                .map(|()| VIDEO_SEEK_RELOAD_REQUIRED),
        };
        self.sync_player_memory(handle);
        match res {
            Ok(code) => code,
            Err(err) => {
                self.set_error(err);
                -1
            }
        }
    }

    pub fn decode_audio(&mut self, handle: u32, max_frames: u32) -> i32 {
        let clamped = max_frames.min(MAX_AUDIO_DECODE_FRAMES) as usize;
        let Some(slot) = self.players.get_mut(&handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        let res = match &mut slot.player {
            PlayerInstance::Buffered(p) => {
                p.decode_audio(clamped).map(StreamDecodeAudioResult::Frames)
            }
            PlayerInstance::Streaming(p) => p.decode_audio(clamped),
        };
        self.sync_player_memory(handle);
        match res {
            Ok(StreamDecodeAudioResult::NeedMoreData) => AUDIO_DECODE_NEED_MORE_DATA,
            Ok(StreamDecodeAudioResult::Frames(frames)) => {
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
        let Some(slot) = self.players.get_mut(&handle) else {
            self.set_error("invalid OGV handle".to_string());
            return -1;
        };
        let res = match &mut slot.player {
            PlayerInstance::Buffered(p) => p.seek_audio_ms(target_ms),
            PlayerInstance::Streaming(p) => p.seek_audio_ms(target_ms),
        };
        self.sync_player_memory(handle);
        match res {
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
