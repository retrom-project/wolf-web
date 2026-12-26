//! C-ABI WebAssembly exports for `wolf-ogv.wasm`, consumed by `platform/web/ogv-worker.mjs`.
//!
//! # Linear-Memory Pointer Borrow Contract
//!
//! Every `*_ptr` export (`ogv_buf_ptr`, `ogv_video_rgba_ptr`, `ogv_audio_pcm_ptr`,
//! `ogv_last_error_ptr`) returns a raw byte offset into a Rust-owned `Vec` or `String` stored
//! inside the thread-local `REGISTRY`. That pointer is valid ONLY while:
//! 1. No intervening WASM export call occurs before JS finishes reading/writing the slice (any
//!    WASM call can allocate and trigger `memory.grow`, detaching `ex.memory.buffer`, or mutably
//!    borrow and reallocate `REGISTRY` buffers).
//! 2. JS queries length/metadata (`ogv_buf_len`, `ogv_video_rgba_len`, `ogv_last_error_len`,
//!    `ogv_video_pts_ms`, `ogv_audio_pts_ms`) BEFORE calling `*_ptr`, validates bounds against
//!    `ex.memory.buffer.byteLength`, and synchronously copies the bytes out (`TypedArray#set` or
//!    `.slice()`) within the same JS call stack without retaining a live view into `ex.memory.buffer`.

#![allow(unsafe_code)]

use std::cell::RefCell;

use crate::registry::{PlayerInstance, Registry};

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::new());
}

/// Allocates a staging buffer of `len` bytes inside safe Rust storage and returns its monotonic
/// handle (`> 0`), or `0` on invalid size / quota exceeded / OOM without trapping WASM.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_buf_alloc(len: u32) -> u32 {
    REGISTRY.with(|r| r.borrow_mut().buf_alloc(len))
}

/// Returns the linear-memory pointer for a live staging buffer handle, or `0` if invalid.
///
/// # Borrow Contract
/// Call `ogv_buf_len(buf_id)` first, then call `ogv_buf_ptr(buf_id)` and immediately write
/// `bytes` into `new Uint8Array(ex.memory.buffer, ptr, len)` synchronously in the same JS turn
/// with zero intervening WASM calls. Do not retain the view after returning or consuming `buf_id`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_buf_ptr(buf_id: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .buf_slice(buf_id)
            .map_or(0, |s| s.as_ptr() as u32)
    })
}

/// Returns the byte length of a live staging buffer handle, or `0` if invalid.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_buf_len(buf_id: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .buf_slice(buf_id)
            .and_then(|s| u32::try_from(s.len()).ok())
            .unwrap_or(0)
    })
}

/// Frees a staging buffer handle that was not consumed by `ogv_open_buf` / `ogv_stream_push_chunk`.
/// Calling with `0`, an unknown handle, or a previously freed handle is a safe no-op.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_buf_free(buf_id: u32) {
    REGISTRY.with(|r| {
        r.borrow_mut().buf_free(buf_id);
    });
}

/// Consumes the staging buffer `buf_id` and opens a buffered Ogg Theora (+ optional Vorbis) player.
/// Returns a monotonic player handle `> 0` on success, or `0` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_open_buf(buf_id: u32) -> u32 {
    REGISTRY.with(|r| r.borrow_mut().open_buf(buf_id))
}

/// Opens an incremental streaming Ogg Theora (+ optional Vorbis) player for a VFS stream of
/// `(total_bytes_hi << 32) | total_bytes_lo` bytes. Returns a monotonic handle `> 0`, or `0`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_stream_open(total_bytes_lo: u32, total_bytes_hi: u32) -> u32 {
    REGISTRY.with(|r| r.borrow_mut().stream_open(total_bytes_lo, total_bytes_hi))
}

/// Consumes staging buffer `buf_id` and pushes its bytes into streaming player `player_id`.
/// Returns `0` (ok), `1` (pending seek completed with RGBA frame ready), `2` (seek EOF), or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_stream_push_chunk(player_id: u32, buf_id: u32) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().stream_push_chunk(player_id, buf_id))
}

/// Signals EOF on streaming player `player_id`. Returns `0` (ok), `1` (seek ready), `2` (seek EOF), or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_stream_set_eof(player_id: u32) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().stream_set_eof(player_id))
}

/// Returns the streaming buffer readiness state (`0=NeedMoreData`, `1=Ready`, `2=BackpressureFull`,
/// `3=NeedSeekReload`, `4=Eof`), or `-1` on invalid/non-streaming handle.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_stream_buffer_state(player_id: u32) -> i32 {
    REGISTRY.with(|r| r.borrow().stream_buffer_state(player_id))
}

/// Returns the exact VFS byte offset required next by streaming player `player_id` (seek reload
/// target offset when `NeedSeekReload`, otherwise next sequential byte offset), or `-1.0`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_stream_target_byte_offset(player_id: u32) -> f64 {
    REGISTRY.with(|r| r.borrow().stream_target_byte_offset(player_id))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_close(handle: u32) {
    REGISTRY.with(|r| {
        r.borrow_mut().close_player(handle);
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_width(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().player(handle).map_or(0, |p| p.metadata().width))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_height(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().player(handle).map_or(0, |p| p.metadata().height))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_fps_num(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0, |p| p.metadata().fps_num)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_fps_den(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(1, |p| p.metadata().fps_den)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_duration_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0.0, |p| p.metadata().duration_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_pixel_format(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().pixel_format_code(handle))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_has_audio(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0, |p| u32::from(p.metadata().has_audio))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_sample_rate(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0, |p| p.metadata().audio_sample_rate)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_channels(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0, |p| p.metadata().audio_channels)
    })
}

/// Decodes the next video frame. Returns `1` (decoded), `2` (duplicate frame), `0` (EOF),
/// `3` (streaming needs more data), or `-1` (error).
#[unsafe(no_mangle)]
pub extern "C" fn ogv_decode_video_frame(handle: u32, skip_rgba: u32) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().decode_video_frame(handle, skip_rgba != 0))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0.0, PlayerInstance::last_video_pts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_next_video_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0.0, PlayerInstance::next_video_pts_ms)
    })
}

/// Returns the linear-memory pointer to the most recently decoded RGBA8 video frame, or `0`.
///
/// # Borrow Contract
/// Query `ogv_video_rgba_len(handle)` and `ogv_video_pts_ms(handle)` first, then call
/// `ogv_video_rgba_ptr(handle)` and synchronously copy bytes out of `ex.memory.buffer` into an
/// owned `Uint8Array` within the same JS call stack with zero intervening WASM calls.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_rgba_ptr(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0, |p| p.rgba_frame().as_ptr() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_rgba_len(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .and_then(|p| u32::try_from(p.rgba_frame().len()).ok())
            .unwrap_or(0)
    })
}

/// Seeks video to `target_ms`. Returns `1` if a frame was decoded, `2` if a streaming player
/// initiated a seek reload (`ogv_stream_target_byte_offset`), `0` if empty/EOF, `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_seek_video_ms(handle: u32, target_ms: f64) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().seek_video_ms(handle, target_ms))
}

/// Decodes up to `max_frames` stereo `f32` frames. Returns frame count `>= 0`, `-2` if a streaming
/// player needs more chunks (not EOF), or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_decode_audio(handle: u32, max_frames: u32) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().decode_audio(handle, max_frames))
}

/// Returns the linear-memory pointer to the most recently decoded interleaved stereo `f32` PCM
/// buffer, or `0`.
///
/// # Borrow Contract
/// Query `ogv_audio_pts_ms(handle)` first, then call `ogv_audio_pcm_ptr(handle)`, verify 4-byte
/// alignment and bounds, and synchronously copy samples out of `ex.memory.buffer` into an owned
/// `Float32Array` within the same JS call stack with zero intervening WASM calls.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_pcm_ptr(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0, |p| p.audio_pcm().as_ptr() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0.0, PlayerInstance::last_audio_pts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_seek_audio_ms(handle: u32, target_ms: f64) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().seek_audio_ms(handle, target_ms))
}

/// Returns the linear-memory pointer to the UTF-8 error string recorded by the last failed call.
///
/// # Borrow Contract
/// Query `ogv_last_error_len()` first, then call `ogv_last_error_ptr()` and synchronously copy/decode
/// the slice from `ex.memory.buffer` within the same JS call stack with zero intervening WASM calls.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_last_error_ptr() -> u32 {
    REGISTRY.with(|r| r.borrow().last_error().as_ptr() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_last_error_len() -> u32 {
    REGISTRY.with(|r| u32::try_from(r.borrow().last_error().len()).unwrap_or(0))
}

/// Returns total live memory tracked by the global OGV ledger (`staging + active players`),
/// saturating to `u32::MAX`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_resident_bytes() -> u32 {
    REGISTRY.with(|r| r.borrow().resident_bytes_u32())
}

/// Returns the number of currently active OGV players in the global registry.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_active_players() -> u32 {
    REGISTRY.with(|r| r.borrow().active_players_u32())
}
