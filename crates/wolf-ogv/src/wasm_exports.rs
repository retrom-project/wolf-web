#![allow(unsafe_code)]

use std::cell::RefCell;

use theora_rs::PixelFmt;

use crate::player::{DecodeVideoResult, OgvPlayer};

struct Registry {
    players: Vec<Option<OgvPlayer>>,
    last_error: String,
}

impl Registry {
    const fn new() -> Self {
        Self {
            players: Vec::new(),
            last_error: String::new(),
        }
    }

    fn set_error(&mut self, msg: String) {
        self.last_error = msg;
    }

    fn insert(&mut self, player: OgvPlayer) -> u32 {
        for (idx, slot) in self.players.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(player);
                return (idx as u32) + 1;
            }
        }
        self.players.push(Some(player));
        self.players.len() as u32
    }

    fn get(&self, handle: u32) -> Option<&OgvPlayer> {
        let idx = handle.checked_sub(1)? as usize;
        self.players.get(idx)?.as_ref()
    }

    fn get_mut(&mut self, handle: u32) -> Option<&mut OgvPlayer> {
        let idx = handle.checked_sub(1)? as usize;
        self.players.get_mut(idx)?.as_mut()
    }

    fn remove(&mut self, handle: u32) {
        if let Some(idx) = handle.checked_sub(1).map(|i| i as usize)
            && let Some(slot) = self.players.get_mut(idx)
        {
            *slot = None;
        }
    }
}

thread_local! {
    static REGISTRY: RefCell<Registry> = const { RefCell::new(Registry::new()) };
}

/// Allocates a `len`-byte buffer in WASM linear memory for passing `.ogv` bytes to `ogv_open`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_alloc(len: u32) -> u32 {
    let len = len as usize;
    if len == 0 {
        return 0;
    }
    let mut buf = vec![0u8; len].into_boxed_slice();
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as u32
}

/// Frees a buffer previously returned by `ogv_alloc` without calling `ogv_open`.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_free(ptr: u32, len: u32) {
    if ptr == 0 || len == 0 {
        return;
    }
    let len = len as usize;
    // SAFETY: `ptr`/`len` must originate from `ogv_alloc(len)`.
    unsafe {
        let slice = std::ptr::slice_from_raw_parts_mut(ptr as *mut u8, len);
        drop(Box::from_raw(slice));
    }
}

/// Takes ownership of the `ogv_alloc`-allocated `.ogv` buffer (`ptr`, `len`) and opens an
/// Ogg Theora (+ optional Vorbis) player. Returns handle `> 0` on success, or `0` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_open(ptr: u32, len: u32) -> u32 {
    if ptr == 0 || len == 0 {
        REGISTRY.with(|r| r.borrow_mut().set_error("empty OGV buffer".to_string()));
        return 0;
    }
    // SAFETY: transfers ownership of the boxed slice allocated by `ogv_alloc(len)`.
    let data = unsafe {
        let slice = std::ptr::slice_from_raw_parts_mut(ptr as *mut u8, len as usize);
        Box::from_raw(slice).into_vec()
    };
    match OgvPlayer::open(data) {
        Ok(player) => REGISTRY.with(|r| r.borrow_mut().insert(player)),
        Err(err) => {
            REGISTRY.with(|r| r.borrow_mut().set_error(err));
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_close(handle: u32) {
    REGISTRY.with(|r| r.borrow_mut().remove(handle));
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_width(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().get(handle).map_or(0, |p| p.metadata().width))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_height(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().get(handle).map_or(0, |p| p.metadata().height))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_fps_num(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().get(handle).map_or(0, |p| p.metadata().fps_num))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_fps_den(handle: u32) -> u32 {
    REGISTRY.with(|r| r.borrow().get(handle).map_or(1, |p| p.metadata().fps_den))
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_duration_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0.0, |p| p.metadata().duration_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_pixel_format(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| match p.metadata().pixel_fmt {
                PixelFmt::Pf420 | PixelFmt::Reserved => 420,
                PixelFmt::Pf422 => 422,
                PixelFmt::Pf444 => 444,
            })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_has_audio(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| u32::from(p.metadata().has_audio))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_sample_rate(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| p.metadata().audio_sample_rate)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_channels(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| p.metadata().audio_channels)
    })
}

/// Decodes the next video frame. Returns `1` (decoded), `2` (duplicate frame), `0` (EOF),
/// or `-1` (error).
#[unsafe(no_mangle)]
pub extern "C" fn ogv_decode_video_frame(handle: u32, skip_rgba: u32) -> i32 {
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        let Some(player) = reg.get_mut(handle) else {
            reg.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.decode_video_frame(skip_rgba != 0) {
            Ok(DecodeVideoResult::Eof) => 0,
            Ok(DecodeVideoResult::DecodedFrame) => 1,
            Ok(DecodeVideoResult::DuplicateFrame) => 2,
            Err(err) => {
                reg.set_error(err);
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0.0, OgvPlayer::last_video_pts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_next_video_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0.0, OgvPlayer::next_video_pts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_rgba_ptr(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| p.rgba_frame().as_ptr() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_video_rgba_len(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| p.rgba_frame().len() as u32)
    })
}

/// Seeks video to `target_ms`. Returns `1` if a frame was decoded, `0` if empty/EOF, `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_seek_video_ms(handle: u32, target_ms: f64) -> i32 {
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        let Some(player) = reg.get_mut(handle) else {
            reg.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.seek_video_ms(target_ms) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(err) => {
                reg.set_error(err);
                -1
            }
        }
    })
}

/// Decodes up to `max_frames` stereo `f32` frames. Returns frame count `>= 0` or `-1` on error.
#[unsafe(no_mangle)]
pub extern "C" fn ogv_decode_audio(handle: u32, max_frames: u32) -> i32 {
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        let Some(player) = reg.get_mut(handle) else {
            reg.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.decode_audio(max_frames as usize) {
            Ok(frames) => frames as i32,
            Err(err) => {
                reg.set_error(err);
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_pcm_ptr(handle: u32) -> u32 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0, |p| p.audio_pcm().as_ptr() as u32)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_audio_pts_ms(handle: u32) -> f64 {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle)
            .map_or(0.0, OgvPlayer::last_audio_pts_ms)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_seek_audio_ms(handle: u32, target_ms: f64) -> i32 {
    REGISTRY.with(|r| {
        let mut reg = r.borrow_mut();
        let Some(player) = reg.get_mut(handle) else {
            reg.set_error("invalid OGV handle".to_string());
            return -1;
        };
        match player.seek_audio_ms(target_ms) {
            Ok(()) => 0,
            Err(err) => {
                reg.set_error(err);
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_last_error_ptr() -> u32 {
    REGISTRY.with(|r| r.borrow().last_error.as_ptr() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn ogv_last_error_len() -> u32 {
    REGISTRY.with(|r| r.borrow().last_error.len() as u32)
}
