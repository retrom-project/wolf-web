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

use crate::player::OgvPlayer;
use crate::registry::Registry;

thread_local! {
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::new());
}

/// Allocates a staging buffer of `len` bytes inside safe Rust storage and returns its monotonic
/// handle (`> 0`), or `0` on invalid size / OOM without trapping WASM.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_buf_alloc(len: u32) -> u32 {
    REGISTRY.with(|r| r.borrow_mut().buf_alloc(len))
}

/// Returns the linear-memory pointer for a live staging buffer handle, or `0` if invalid.
///
/// # Borrow Contract
/// Call `ogv_buf_len(buf_id)` first, then call `ogv_buf_ptr(buf_id)` and immediately write
/// `bytes` into `new Uint8Array(ex.memory.buffer, ptr, len)` synchronously in the same JS turn
/// with zero intervening WASM calls. Do not retain the view after returning or calling `ogv_open_buf`.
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

/// Frees a staging buffer handle that was not consumed by `ogv_open_buf`.
/// Calling with `0`, an unknown handle, or a previously freed handle is a safe no-op.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_buf_free(buf_id: u32) {
    REGISTRY.with(|r| {
        r.borrow_mut().buf_free(buf_id);
    });
}

/// Consumes the staging buffer `buf_id` and opens an Ogg Theora (+ optional Vorbis) player.
/// Returns a monotonic player handle `> 0` on success, or `0` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_open_buf(buf_id: u32) -> u32 {
    REGISTRY.with(|r| r.borrow_mut().open_buf(buf_id))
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
/// or `-1` (error).
#[unsafe(no_mangle)]
pub extern "C" fn ogv_decode_video_frame(handle: u32, skip_rgba: u32) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().decode_video_frame(handle, skip_rgba != 0))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0.0, OgvPlayer::last_video_pts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_next_video_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .player(handle)
            .map_or(0.0, OgvPlayer::next_video_pts_ms)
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

/// Seeks video to `target_ms`. Returns `1` if a frame was decoded, `0` if empty/EOF, `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_seek_video_ms(handle: u32, target_ms: f64) -> i32 {
    REGISTRY.with(|r| r.borrow_mut().seek_video_ms(handle, target_ms))
}

/// Decodes up to `max_frames` stereo `f32` frames. Returns frame count `>= 0` or `-1` on error.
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
            .map_or(0.0, OgvPlayer::last_audio_pts_ms)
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
