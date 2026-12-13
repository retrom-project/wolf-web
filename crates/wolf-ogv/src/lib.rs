//! Standalone lazy-loaded Ogg Theora + Vorbis WASM decoder sidecar for `wolf-web`.
//!
//! Compiled as its own self-contained `wolf-ogv.wasm` (zero JS imports) so games that do not
//! play `.ogv` videos download 0 extra bytes at startup.

pub mod ogg;
pub mod player;
pub mod yuv;

pub use player::{DecodeVideoResult, OgvPlayer, VideoMetadata};

#[cfg(target_arch = "wasm32")]
mod wasm_exports {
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
        REGISTRY.with(|r| r.borrow().get(handle).map_or(0.0, OgvPlayer::last_video_pts_ms))
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn ogv_next_video_pts_ms(handle: u32) -> f64 {
        REGISTRY.with(|r| r.borrow().get(handle).map_or(0.0, OgvPlayer::next_video_pts_ms))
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
        REGISTRY.with(|r| r.borrow().get(handle).map_or(0.0, OgvPlayer::last_audio_pts_ms))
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
}

#[cfg(test)]
mod test_fixtures;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{TINY_420_VORBIS_OGV, TINY_422_OGV, TINY_444_OGV};
    use theora_rs::{Colorspace, ImgPlane, PixelFmt};

    fn ogg_page(
        serial: u32,
        seqno: u32,
        header_type: u8,
        granulepos: i64,
        packets: &[&[u8]],
    ) -> Vec<u8> {
        let mut segs = Vec::new();
        let mut body = Vec::new();
        for pkt in packets {
            let mut rem = pkt.len();
            if rem == 0 {
                segs.push(0u8);
            } else {
                while rem >= 255 {
                    segs.push(255u8);
                    rem -= 255;
                }
                segs.push(rem as u8);
            }
            body.extend_from_slice(pkt);
        }
        let mut out = Vec::with_capacity(27 + segs.len() + body.len());
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(header_type);
        out.extend_from_slice(&granulepos.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&seqno.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // crc (unchecked by scanner)
        out.push(segs.len() as u8);
        out.extend_from_slice(&segs);
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn rejects_invalid_and_empty_inputs() {
        assert!(OgvPlayer::open(Vec::new()).is_err());
        assert!(OgvPlayer::open(b"not an ogg stream".to_vec()).is_err());
    }

    #[test]
    fn decodes_and_seeks_420_422_and_444_theora_streams() {
        let cases = [
            (TINY_420_VORBIS_OGV, PixelFmt::Pf420, true),
            (TINY_422_OGV, PixelFmt::Pf422, false),
            (TINY_444_OGV, PixelFmt::Pf444, false),
        ];
        for (bytes, expected_fmt, expect_audio) in cases {
            let mut player = OgvPlayer::open(bytes.to_vec()).expect("open synthetic ogv");
            let meta = player.metadata();
            assert_eq!(meta.width, 32);
            assert_eq!(meta.height, 32);
            assert_eq!(meta.pixel_fmt, expected_fmt);
            assert_eq!(meta.fps_num, 10);
            assert_eq!(meta.fps_den, 1);
            assert_eq!(meta.has_audio, expect_audio);
            assert!(player.keyframe_count() >= 1);

            let mut frames_rgba = Vec::new();
            let mut frames_pts = Vec::new();
            loop {
                match player.decode_video_frame(false).expect("decode frame") {
                    DecodeVideoResult::Eof => break,
                    DecodeVideoResult::DecodedFrame | DecodeVideoResult::DuplicateFrame => {
                        let rgba = player.rgba_frame();
                        assert_eq!(rgba.len(), 32 * 32 * 4);
                        assert_eq!(rgba[3], 255);
                        frames_rgba.push(rgba.to_vec());
                        frames_pts.push(player.last_video_pts_ms());
                    }
                }
            }
            // libtheora encodes the 0.4s @ 10fps stream as 3 coded packets spanning 4 frame
            // intervals (pts 0ms, 100ms held 2x via DUP_COUNT, 300ms -> total 400ms).
            assert_eq!(player.total_video_frames(), 4);
            assert!((meta.duration_ms - 400.0).abs() < 1.0);
            assert_eq!(frames_rgba.len(), 3);
            assert_eq!(frames_pts, vec![0.0, 100.0, 300.0]);
            assert_ne!(frames_rgba[0], frames_rgba[2]);

            // Seek into the DUP_COUNT-held middle frame (205ms -> packet 1) and final frame (305ms -> packet 2).
            assert!(player.seek_video_ms(205.0).expect("seek video to dup-held frame"));
            assert_eq!(player.rgba_frame(), frames_rgba[1].as_slice());
            assert!(player.seek_video_ms(305.0).expect("seek video to last frame"));
            assert_eq!(player.rgba_frame(), frames_rgba[2].as_slice());

            // Fast catch-up skip_rgba=true after rewinding to 0 advances PTS without error.
            assert!(player.seek_video_ms(0.0).expect("seek to start"));
            let res = player.decode_video_frame(true).expect("decode skip_rgba");
            assert_eq!(res, DecodeVideoResult::DecodedFrame);
            assert_eq!(player.last_video_pts_ms(), 100.0);

            if expect_audio {
                assert_eq!(meta.audio_sample_rate, 8000);
                assert_eq!(meta.audio_channels, 2);
                let mut total_audio_frames = 0usize;
                let mut peak = 0.0f32;
                loop {
                    let n = player.decode_audio(1024).expect("decode audio");
                    if n == 0 {
                        break;
                    }
                    total_audio_frames += n;
                    for &s in player.audio_pcm() {
                        peak = peak.max(s.abs());
                    }
                }
                assert!(total_audio_frames >= 2500, "got {total_audio_frames} frames");
                assert!(peak > 0.05, "expected non-silent sine audio, peak={peak}");

                // Seek audio to 200ms and verify PTS alignment + non-empty decode.
                player.seek_audio_ms(200.0).expect("seek audio");
                let after = player.decode_audio(512).expect("decode audio after seek");
                assert!(after > 0);
                assert!((player.last_audio_pts_ms() - 200.0).abs() <= 1.0);
            }
        }
    }

    #[test]
    fn handles_zero_byte_duplicate_frames_and_seek_onto_dup() {
        let mut ogv = TINY_444_OGV.to_vec();
        // Extract Theora stream serial from the BOS page (offset 14..18).
        let serial = u32::from_le_bytes(ogv[14..18].try_into().unwrap());
        // Append an extra Ogg page with a 0-byte duplicate packet (granulepos = -1 -> +1 frame).
        let dup_page = ogg_page(serial, 99, 0x04, -1, &[&[]]);
        ogv.extend_from_slice(&dup_page);

        let mut player = OgvPlayer::open(ogv).expect("open ogv with dup frame");
        assert_eq!(player.total_video_frames(), 5);
        for _ in 0..3 {
            assert_eq!(
                player.decode_video_frame(false).unwrap(),
                DecodeVideoResult::DecodedFrame
            );
        }
        let last_coded = player.rgba_frame().to_vec();
        assert_eq!(
            player.decode_video_frame(false).unwrap(),
            DecodeVideoResult::DuplicateFrame
        );
        assert_eq!(player.last_video_pts_ms(), 400.0);
        // Seeking directly onto the duplicate frame (index 4 -> 400ms) must still populate RGBA from last coded frame.
        assert!(player.seek_video_ms(405.0).unwrap());
        assert_eq!(player.rgba_frame(), last_coded.as_slice());
    }

    #[test]
    fn yuv_to_rgba_supports_negative_stride_and_crop() {
        // 4x2 luma stored bottom-up (negative stride), white-ish Y=235, Cb=128, Cr=128.
        let y_plane = ImgPlane {
            width: 4,
            height: 2,
            stride: -4,
            data: vec![16, 16, 16, 16, 235, 235, 235, 235],
            data_offset: 4, // row 0 is at offset 4 (235 = white), row 1 is at offset 0 (16 = black)
        };
        let c_plane = ImgPlane {
            width: 4,
            height: 2,
            stride: -4,
            data: vec![128; 8],
            data_offset: 4,
        };
        let planes = [y_plane.as_ref(), c_plane.as_ref(), c_plane.as_ref()];
        let mut out = vec![0u8; 2 * 2 * 4];
        yuv::ycbcr_to_rgba(
            &planes,
            PixelFmt::Pf444,
            Colorspace::Unspecified,
            yuv::FrameRect {
                crop_x: 1,
                crop_y: 0,
                width: 2,
                height: 2,
            },
            &mut out,
        )
        .unwrap();
        // Top row should be white (255,255,255,255), bottom row black (0,0,0,255).
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);
        assert_eq!(&out[8..12], &[0, 0, 0, 255]);
    }
}
