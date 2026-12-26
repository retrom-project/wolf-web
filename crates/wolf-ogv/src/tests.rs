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

fn verify_vorbis_audio_playback(player: &mut OgvPlayer, meta: &VideoMetadata) {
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
    assert!(
        total_audio_frames >= 2500,
        "got {total_audio_frames} frames"
    );
    assert!(peak > 0.05, "expected non-silent sine audio, peak={peak}");

    // Seek audio to 200ms and verify PTS alignment + non-empty decode.
    player.seek_audio_ms(200.0).expect("seek audio");
    let after = player.decode_audio(512).expect("decode audio after seek");
    assert!(after > 0);
    assert!((player.last_audio_pts_ms() - 200.0).abs() <= 1.0);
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
        assert!(
            player
                .seek_video_ms(205.0)
                .expect("seek video to dup-held frame")
        );
        assert_eq!(player.rgba_frame(), frames_rgba[1].as_slice());
        assert!(
            player
                .seek_video_ms(305.0)
                .expect("seek video to last frame")
        );
        assert_eq!(player.rgba_frame(), frames_rgba[2].as_slice());

        // Fast catch-up skip_rgba=true after rewinding to 0 advances PTS without error.
        assert!(player.seek_video_ms(0.0).expect("seek to start"));
        let res = player.decode_video_frame(true).expect("decode skip_rgba");
        assert_eq!(res, DecodeVideoResult::DecodedFrame);
        assert_eq!(player.last_video_pts_ms(), 100.0);

        if expect_audio {
            verify_vorbis_audio_playback(&mut player, &meta);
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

#[test]
fn reserved_pixel_format_is_rejected_defensively() {
    let y_plane = ImgPlane {
        width: 4,
        height: 2,
        stride: 4,
        data: vec![128; 8],
        data_offset: 0,
    };
    let planes = [y_plane.as_ref(), y_plane.as_ref(), y_plane.as_ref()];
    let mut out = vec![0u8; 4 * 2 * 4];
    let err = yuv::ycbcr_to_rgba(
        &planes,
        PixelFmt::Reserved,
        Colorspace::Unspecified,
        yuv::FrameRect {
            crop_x: 0,
            crop_y: 0,
            width: 4,
            height: 2,
        },
        &mut out,
    )
    .expect_err("reserved pixel format must fail");
    assert!(err.contains("reserved"));
    assert_eq!(registry::pixel_fmt_to_abi_code(PixelFmt::Reserved), 0);
    assert_eq!(registry::pixel_fmt_to_abi_code(PixelFmt::Pf420), 420);
    assert_eq!(registry::pixel_fmt_to_abi_code(PixelFmt::Pf422), 422);
    assert_eq!(registry::pixel_fmt_to_abi_code(PixelFmt::Pf444), 444);
}

#[test]
fn registry_staging_buffers_are_oom_safe_and_anti_aba() {
    let mut reg = registry::Registry::new();

    // Zero-length and oversized allocations fail cleanly with handle 0 (no panic).
    assert_eq!(reg.buf_alloc(0), 0);
    assert!(!reg.last_error().is_empty());
    assert_eq!(
        reg.buf_alloc((registry::MAX_OGV_BUFFER_BYTES as u32) + 1),
        0
    );
    assert!(reg.last_error().contains("invalid OGV buffer size"));

    // Staging buffer IDs are monotonic and never reused (anti-ABA).
    let b1 = reg.buf_alloc(16);
    assert_eq!(b1, 1);
    assert_eq!(reg.buf_slice(b1).map(<[u8]>::len), Some(16));
    assert!(reg.buf_free(b1));
    // Double-free and freeing invalid handle 0 are safe no-ops.
    assert!(!reg.buf_free(b1));
    assert!(!reg.buf_free(0));
    assert!(reg.buf_slice(b1).is_none());

    let b2 = reg.buf_alloc(16);
    assert_eq!(b2, 2);
    assert_ne!(b2, b1);
    assert_eq!(reg.open_buf(b1), 0);
}

#[test]
fn registry_players_clamp_audio_and_prevent_aba_reuse() {
    let mut reg = registry::Registry::new();

    let b1 = reg.buf_alloc(TINY_420_VORBIS_OGV.len() as u32);
    reg.buf_slice_mut(b1)
        .unwrap()
        .copy_from_slice(TINY_420_VORBIS_OGV);

    // Opening consumes staging buffer and produces monotonic player handle 1.
    let h1 = reg.open_buf(b1);
    assert_eq!(h1, 1);
    assert!(reg.buf_slice(b1).is_none());
    assert_eq!(reg.open_buf(b1), 0);

    // Extreme max_frames is clamped and never overflows i32.
    let decoded_frames = reg.decode_audio(h1, u32::MAX);
    assert!(decoded_frames > 0);
    assert!(decoded_frames <= registry::MAX_AUDIO_DECODE_FRAMES as i32);
    assert_eq!(reg.seek_video_ms(h1, 200.0), 1);
    assert_eq!(reg.seek_audio_ms(h1, 100.0), 0);

    // Closing player handle 1 invalidates it and next open gets monotonic handle 2 (anti-ABA).
    assert!(reg.close_player(h1));
    assert!(!reg.close_player(h1));
    assert_eq!(reg.decode_video_frame(h1, false), -1);
    assert_eq!(reg.decode_audio(h1, 256), -1);
    assert_eq!(reg.seek_video_ms(h1, 0.0), -1);
    assert_eq!(reg.seek_audio_ms(h1, 0.0), -1);
    assert_eq!(reg.pixel_format_code(h1), 0);

    let b2 = reg.buf_alloc(TINY_444_OGV.len() as u32);
    reg.buf_slice_mut(b2).unwrap().copy_from_slice(TINY_444_OGV);
    let h2 = reg.open_buf(b2);
    assert_eq!(h2, 2);
    assert_eq!(reg.pixel_format_code(h2), 444);
    assert_eq!(reg.pixel_format_code(h1), 0);
}

#[test]
fn registry_cumulative_staging_quota_rejects_excess() {
    assert_eq!(registry::MAX_OGV_BUFFER_BYTES, 256 * 1024 * 1024);
    assert_eq!(registry::MAX_TOTAL_OGV_STAGING_BYTES, 256 * 1024 * 1024);

    // Single allocation exceeding 256 MiB is rejected immediately.
    let mut default_reg = registry::Registry::new();
    assert_eq!(default_reg.buf_alloc(256 * 1024 * 1024 + 1), 0);
    assert!(default_reg.last_error().contains("invalid OGV buffer size"));
    assert_eq!(default_reg.staging_total_bytes(), 0);

    // Cumulative staging quota rejects additional buffers once total reaches the cap.
    let mut reg = registry::Registry::with_staging_limit(1024);
    let b1 = reg.buf_alloc(600);
    let b2 = reg.buf_alloc(424);
    assert_ne!(b1, 0);
    assert_ne!(b2, 0);
    assert_eq!(reg.staging_total_bytes(), 1024);

    assert_eq!(reg.buf_alloc(1), 0);
    assert!(reg.last_error().contains("quota exceeded"));
    assert_eq!(reg.staging_total_bytes(), 1024);
}

#[test]
fn registry_staging_quota_restored_after_buf_free() {
    let mut reg = registry::Registry::with_staging_limit(1024);
    let b1 = reg.buf_alloc(700);
    let b2 = reg.buf_alloc(324);
    assert_ne!(b1, 0);
    assert_ne!(b2, 0);
    assert_eq!(reg.staging_total_bytes(), 1024);
    assert_eq!(reg.buf_alloc(100), 0);

    // Freeing b1 releases 700 bytes; double-free does not alter accounting.
    assert!(reg.buf_free(b1));
    assert!(!reg.buf_free(b1));
    assert_eq!(reg.staging_total_bytes(), 324);

    let b3 = reg.buf_alloc(700);
    assert_ne!(b3, 0);
    assert_eq!(reg.staging_total_bytes(), 1024);

    assert!(reg.buf_free(b2));
    assert!(reg.buf_free(b3));
    assert_eq!(reg.staging_total_bytes(), 0);
}

#[test]
fn registry_staging_quota_restored_after_open_buf_failure() {
    let limit = TINY_444_OGV.len() + 8192;
    let mut reg = registry::Registry::with_staging_limit(limit);
    let b_corrupt = reg.buf_alloc(limit as u32);
    assert_ne!(b_corrupt, 0);
    assert_eq!(reg.staging_total_bytes(), limit);
    // Fill buffer with non-OGV payload so `OgvPlayer::open` fails.
    reg.buf_slice_mut(b_corrupt).unwrap().fill(0xAA);
    // Quota is full before open_buf.
    assert_eq!(reg.buf_alloc(1), 0);

    // `open_buf` fails on corrupt payload, yet MUST remove the staging entry and restore quota.
    assert_eq!(reg.open_buf(b_corrupt), 0);
    assert!(reg.buf_slice(b_corrupt).is_none());
    assert_eq!(reg.staging_total_bytes(), 0);
    assert_eq!(reg.active_players_resident_bytes(), 0);

    // Full quota is immediately usable again for a valid OGV stream.
    let b_valid = reg.buf_alloc(TINY_444_OGV.len() as u32);
    assert_ne!(b_valid, 0);
    assert_eq!(reg.staging_total_bytes(), TINY_444_OGV.len());
    reg.buf_slice_mut(b_valid)
        .unwrap()
        .copy_from_slice(TINY_444_OGV);
    let handle = reg.open_buf(b_valid);
    assert_ne!(handle, 0);
    assert_eq!(reg.staging_total_bytes(), 0);
    assert!(reg.active_players_resident_bytes() >= TINY_444_OGV.len() + 32 * 32 * 4);
    assert!(reg.close_player(handle));
    assert_eq!(reg.active_players_resident_bytes(), 0);
}

#[test]
fn ogg_stream_cursor_resets_skip_leading_continuation_after_all_255_continued_page() {
    let mut data = Vec::new();
    // Page 0: BOS Theora marker so scan_ogg recognizes the serial.
    let mut bos = b"\x80theora".to_vec();
    bos.resize(42, 0);
    data.extend_from_slice(&ogg_page(7, 0, 0x02, 0, &[&bos]));

    // Page 1: all-255 is_continued page (header_type = 0x01) with NO terminating segment (< 255).
    let mut page1 = Vec::new();
    page1.extend_from_slice(b"OggS");
    page1.push(0); // version
    page1.push(0x01); // is_continued
    page1.extend_from_slice(&(-1i64).to_le_bytes());
    page1.extend_from_slice(&7u32.to_le_bytes());
    page1.extend_from_slice(&1u32.to_le_bytes());
    page1.extend_from_slice(&0u32.to_le_bytes());
    page1.push(2); // 2 segments of 255 each
    page1.extend_from_slice(&[255, 255]);
    page1.extend_from_slice(&[0xAA; 510]);
    data.extend_from_slice(&page1);

    // Page 2: fresh !is_continued multi-255-segment packet (520 bytes).
    let mut fresh = vec![0x42u8; 520];
    fresh[0] = 0x00;
    fresh[519] = 0x77;
    data.extend_from_slice(&ogg_page(7, 2, 0x00, 0, &[&fresh]));

    let index = ogg::scan_ogg(&data).expect("scan_ogg");
    assert_eq!(index.theora_pages.len(), 3);

    let mut cursor = ogg::OggStreamCursor::new();
    cursor.seek_to_page(1, &index.theora_pages);
    let pkt = cursor
        .next_packet(&data, &index.theora_pages)
        .expect("fresh !is_continued packet on page 2 must not be swallowed");
    assert_eq!(pkt.data, fresh);
    assert!(cursor.next_packet(&data, &index.theora_pages).is_none());
}
