use crate::ogg::{IncrementalOggParser, OggStreamCursor, scan_ogg};
use crate::player::{DecodeVideoResult, OgvPlayer};
use crate::registry::{
    AUDIO_DECODE_NEED_MORE_DATA, MAX_TOTAL_OGV_MEMORY_BYTES, Registry, VIDEO_SEEK_RELOAD_REQUIRED,
};
use crate::stream::{
    KeyframeAnchor, MAX_KEYFRAME_ANCHORS, STREAM_BUFFER_HIGH_WATER_BYTES,
    STREAM_BUFFER_LOW_WATER_BYTES, SparseKeyframeTable, StreamBufferState, StreamDecodeAudioResult,
    StreamDecodeVideoResult, StreamPushOutcome, StreamingOgvPlayer,
};
use crate::test_fixtures::{TINY_420_VORBIS_OGV, TINY_422_OGV, TINY_444_OGV};

/// Builds a synthetic multi-GOP Ogg Theora + Vorbis stream by keeping the header pages of
/// `TINY_420_VORBIS_OGV` and repeating its data pages `gop_count` times with monotonically
/// rebased Ogg page sequence numbers and granule positions.
fn build_multi_gop_ogv(base: &[u8], gop_count: usize) -> Vec<u8> {
    let idx = scan_ogg(base).expect("scan base ogv");
    let mut all_pages: Vec<(usize, usize, u8, i64, u32, u8)> = Vec::new();
    let mut pos = 0usize;
    while pos + 27 <= base.len() {
        assert_eq!(&base[pos..pos + 4], b"OggS");
        let header_type = base[pos + 5];
        let granulepos = i64::from_le_bytes(base[pos + 6..pos + 14].try_into().unwrap());
        let serial = u32::from_le_bytes(base[pos + 14..pos + 18].try_into().unwrap());
        let seg_count = base[pos + 26];
        let body_offset = pos + 27 + usize::from(seg_count);
        let body_len: usize = base[pos + 27..body_offset]
            .iter()
            .map(|&b| usize::from(b))
            .sum();
        let next_pos = body_offset + body_len;
        all_pages.push((pos, next_pos, header_type, granulepos, serial, seg_count));
        pos = next_pos;
    }

    let theora_serial = idx.theora_pages[0].serial;
    let vorbis_serial = idx.vorbis_pages.first().map(|p| p.serial);
    // In TINY_420_VORBIS_OGV: Theora keyframe_granule_shift = 6 (granule = (kf << 6) | offset).
    // Verify shift directly from Theora BOS identification header byte 40..42.
    let theora_bos = idx.theora_pages[0];
    let bos_body = &base[theora_bos.body_offset..theora_bos.body_offset + theora_bos.body_len];
    let kfgshift: u32 =
        (((u32::from(bos_body[40]) & 0x03) << 3) | ((u32::from(bos_body[41]) & 0xE0) >> 5)) & 0x1F;

    let mut header_pages = Vec::new();
    let mut data_pages = Vec::new();
    for page in all_pages {
        let (start, end, header_type, gp, serial, _seg_count) = page;
        let is_header = (header_type & 0x02) != 0 || gp == 0;
        if is_header {
            header_pages.push((start, end, header_type, gp, serial));
        } else {
            data_pages.push((start, end, header_type, gp, serial));
        }
    }

    let gop_video_frames: i64 = 4;
    let gop_vorbis_samples: i64 = idx.last_vorbis_granule.max(1);

    let mut out = Vec::new();
    let mut theora_seq = 0u32;
    let mut vorbis_seq = 0u32;

    for &(start, end, header_type, gp, serial) in &header_pages {
        let mut page = base[start..end].to_vec();
        page[5] = header_type & !0x04;
        page[6..14].copy_from_slice(&gp.to_le_bytes());
        let seq = if serial == theora_serial {
            let s = theora_seq;
            theora_seq += 1;
            s
        } else {
            let s = vorbis_seq;
            vorbis_seq += 1;
            s
        };
        page[18..22].copy_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&page);
    }

    for gop in 0..gop_count {
        let is_last_gop = gop + 1 == gop_count;
        for (i, &(start, end, header_type, gp, serial)) in data_pages.iter().enumerate() {
            let mut page = base[start..end].to_vec();
            let is_last_page = is_last_gop && i + 1 == data_pages.len();
            page[5] = if is_last_page {
                header_type
            } else {
                header_type & !0x04
            };
            let new_gp = if gp < 0 {
                -1i64
            } else if serial == theora_serial {
                let kf = gp >> kfgshift;
                let inter = gp & ((1i64 << kfgshift) - 1);
                ((kf + (gop as i64) * gop_video_frames) << kfgshift) | inter
            } else if Some(serial) == vorbis_serial {
                gp + (gop as i64) * gop_vorbis_samples
            } else {
                gp
            };
            page[6..14].copy_from_slice(&new_gp.to_le_bytes());
            let seq = if serial == theora_serial {
                let s = theora_seq;
                theora_seq += 1;
                s
            } else {
                let s = vorbis_seq;
                vorbis_seq += 1;
                s
            };
            page[18..22].copy_from_slice(&seq.to_le_bytes());
            out.extend_from_slice(&page);
        }
    }

    out
}

fn push_range_chunked(
    player: &mut StreamingOgvPlayer,
    data: &[u8],
    start_offset: usize,
    chunk_size: usize,
) -> StreamPushOutcome {
    let mut pos = start_offset;
    let mut last_outcome = StreamPushOutcome::Ok;
    while pos < data.len() {
        let end = (pos + chunk_size).min(data.len());
        let outcome = player
            .push_chunk(&data[pos..end], usize::MAX)
            .expect("push_chunk");
        if outcome != StreamPushOutcome::Ok {
            last_outcome = outcome;
        }
        pos = end;
    }
    let eof_outcome = player.set_eof(usize::MAX).expect("set_eof");
    if eof_outcome != StreamPushOutcome::Ok {
        last_outcome = eof_outcome;
    }
    last_outcome
}

fn decode_all_buffered_video(player: &mut OgvPlayer) -> Vec<(f64, Vec<u8>)> {
    let mut out = Vec::new();
    loop {
        match player.decode_video_frame(false).expect("buffered decode") {
            DecodeVideoResult::Eof => break,
            DecodeVideoResult::DecodedFrame | DecodeVideoResult::DuplicateFrame => {
                out.push((player.last_video_pts_ms(), player.rgba_frame().to_vec()));
            }
        }
    }
    out
}

fn decode_all_buffered_audio(player: &mut OgvPlayer) -> Vec<f32> {
    let mut out = Vec::new();
    loop {
        let n = player.decode_audio(512).expect("buffered audio");
        if n == 0 {
            break;
        }
        out.extend_from_slice(player.audio_pcm());
    }
    out
}

type DecodedVideoFrames = Vec<(f64, Vec<u8>)>;
type StreamDecodeOutput = (StreamingOgvPlayer, DecodedVideoFrames, Vec<f32>);

fn stream_decode_video_and_audio_interleaved(data: &[u8], chunk_size: usize) -> StreamDecodeOutput {
    let mut player = StreamingOgvPlayer::new(data.len() as u64);
    let mut pos = 0usize;
    let mut eof_sent = false;
    let mut video_frames = Vec::new();
    let mut audio_samples = Vec::new();
    let mut video_done = false;
    let mut audio_done = false;
    let mut saw_early_frame_before_eof = false;

    while !video_done || !audio_done {
        if !eof_sent && pos < data.len() {
            let state = player.buffer_state();
            if matches!(
                state,
                StreamBufferState::NeedMoreData | StreamBufferState::NeedSeekReload
            ) {
                let end = (pos + chunk_size).min(data.len());
                player
                    .push_chunk(&data[pos..end], usize::MAX)
                    .expect("push chunk");
                pos = end;
            }
        } else if !eof_sent && pos >= data.len() {
            player.set_eof(usize::MAX).expect("set eof");
            eof_sent = true;
        }

        if !player.headers_ready() {
            continue;
        }
        if !player.metadata().has_audio {
            audio_done = true;
        }

        if !video_done {
            match player.decode_video_frame(false).expect("stream video") {
                StreamDecodeVideoResult::DecodedFrame | StreamDecodeVideoResult::DuplicateFrame => {
                    if !eof_sent {
                        saw_early_frame_before_eof = true;
                    }
                    video_frames.push((player.last_video_pts_ms(), player.rgba_frame().to_vec()));
                }
                StreamDecodeVideoResult::Eof => video_done = true,
                StreamDecodeVideoResult::NeedMoreData => {
                    if pos < data.len() {
                        let end = (pos + chunk_size).min(data.len());
                        player
                            .push_chunk(&data[pos..end], usize::MAX)
                            .expect("push chunk video");
                        pos = end;
                    } else if !eof_sent {
                        player.set_eof(usize::MAX).expect("set eof video");
                        eof_sent = true;
                    }
                }
            }
        }

        if !audio_done {
            match player.decode_audio(512).expect("stream audio") {
                StreamDecodeAudioResult::Frames(0) => audio_done = true,
                StreamDecodeAudioResult::Frames(_) => {
                    audio_samples.extend_from_slice(player.audio_pcm());
                }
                StreamDecodeAudioResult::NeedMoreData => {
                    if pos < data.len() {
                        let end = (pos + chunk_size).min(data.len());
                        player
                            .push_chunk(&data[pos..end], usize::MAX)
                            .expect("push chunk audio");
                        pos = end;
                    } else if !eof_sent {
                        player.set_eof(usize::MAX).expect("set eof audio");
                        eof_sent = true;
                    }
                }
            }
        }
    }

    if data.len() > chunk_size.saturating_mul(2).max(16 * 1024) {
        assert!(
            saw_early_frame_before_eof,
            "streaming player must decode first frame before EOF for chunk_size={chunk_size}"
        );
    }

    (player, video_frames, audio_samples)
}

#[test]
fn incremental_ogg_parser_handles_arbitrary_chunk_splits_and_resync() {
    let reference = scan_ogg(TINY_420_VORBIS_OGV).expect("scan reference");
    let mut ref_cursor = OggStreamCursor::new();
    let mut ref_theora_pkts = Vec::new();
    while let Some(pkt) = ref_cursor.next_packet(TINY_420_VORBIS_OGV, &reference.theora_pages) {
        ref_theora_pkts.push((pkt.data, pkt.b_o_s, pkt.e_o_s, pkt.granulepos));
    }

    // Prefix stream with garbage containing a false OggS sync (version = 1) and trailing "Ogg".
    let prefix = b"junk-header-OggS\x01-bad-Ogg";
    let mut with_prefix = Vec::with_capacity(prefix.len() + TINY_420_VORBIS_OGV.len());
    with_prefix.extend_from_slice(prefix);
    with_prefix.extend_from_slice(TINY_420_VORBIS_OGV);

    for chunk_size in [1usize, 3, 7, 513, 4096, 65_536] {
        let mut parser = IncrementalOggParser::new();
        let mut theora_q = crate::ogg::StreamingPacketQueue::new();
        let mut pages_seen = 0usize;

        for chunk in with_prefix.chunks(chunk_size) {
            parser.push_bytes(chunk).expect("push_bytes");
            while let Some(page) = parser.next_page().expect("next_page") {
                if pages_seen == 0 {
                    assert_eq!(page.byte_offset, prefix.len() as u64);
                }
                pages_seen += 1;
                if Some(page.serial) == parser.theora_serial() {
                    theora_q.push_page(page);
                }
            }
        }

        let mut got_pkts = Vec::new();
        while let Some(pkt) = theora_q.next_packet() {
            got_pkts.push((pkt.data, pkt.b_o_s, pkt.e_o_s, pkt.granulepos));
        }
        assert_eq!(
            got_pkts, ref_theora_pkts,
            "packet mismatch at chunk_size={chunk_size}"
        );
        assert_eq!(theora_q.queued_page_count(), 0);
    }
}

#[test]
fn streaming_matches_buffered_bit_exact_across_chunk_sizes_loop_and_seek() {
    let multi_gop = build_multi_gop_ogv(TINY_420_VORBIS_OGV, 24);
    let datasets: [(&str, &[u8]); 4] = [
        ("420_vorbis", TINY_420_VORBIS_OGV),
        ("422", TINY_422_OGV),
        ("444", TINY_444_OGV),
        ("multi_gop_420_vorbis", &multi_gop),
    ];

    for (name, bytes) in datasets {
        let mut ref_player = OgvPlayer::open(bytes.to_vec()).expect("open reference");
        let ref_video = decode_all_buffered_video(&mut ref_player);
        let ref_audio = decode_all_buffered_audio(&mut ref_player);

        for chunk_size in [513usize, 16 * 1024, 64 * 1024] {
            let (mut stream, got_video, got_audio) =
                stream_decode_video_and_audio_interleaved(bytes, chunk_size);
            assert_eq!(
                got_video, ref_video,
                "video mismatch for {name} chunk_size={chunk_size}"
            );
            assert_eq!(
                got_audio, ref_audio,
                "audio mismatch for {name} chunk_size={chunk_size}"
            );

            // Loop wrap to byte 0: verify NeedSeekReload + target_byte_offset == 0 and bit-exact replay.
            stream.seek_video_ms(0.0).expect("stream loop video");
            if stream.metadata().has_audio {
                stream.seek_audio_ms(0.0).expect("stream loop audio");
            }
            assert_eq!(stream.buffer_state(), StreamBufferState::NeedSeekReload);
            assert_eq!(stream.target_byte_offset(), 0);

            let outcome = push_range_chunked(&mut stream, bytes, 0, chunk_size);
            assert_eq!(outcome, StreamPushOutcome::SeekFrameReady);
            assert_eq!(stream.rgba_frame(), ref_video[0].1.as_slice());
            assert_eq!(stream.last_video_pts_ms(), ref_video[0].0);

            let mut looped_video = vec![(stream.last_video_pts_ms(), stream.rgba_frame().to_vec())];
            while let StreamDecodeVideoResult::DecodedFrame
            | StreamDecodeVideoResult::DuplicateFrame =
                stream.decode_video_frame(false).expect("loop decode")
            {
                looped_video.push((stream.last_video_pts_ms(), stream.rgba_frame().to_vec()));
            }
            assert_eq!(
                looped_video, ref_video,
                "looped video mismatch for {name} chunk_size={chunk_size}"
            );

            if stream.metadata().has_audio {
                let mut looped_audio = Vec::new();
                while let StreamDecodeAudioResult::Frames(n) =
                    stream.decode_audio(512).expect("loop audio")
                {
                    if n == 0 {
                        break;
                    }
                    looped_audio.extend_from_slice(stream.audio_pcm());
                }
                assert_eq!(
                    looped_audio, ref_audio,
                    "looped audio mismatch for {name} chunk_size={chunk_size}"
                );
            }
        }
    }
}

#[test]
fn streaming_mid_stream_seek_uses_sparse_anchors_and_matches_buffered_bit_exact() {
    let multi_gop = build_multi_gop_ogv(TINY_420_VORBIS_OGV, 20);
    let mut ref_player = OgvPlayer::open(multi_gop.clone()).expect("open ref");
    let _ = decode_all_buffered_video(&mut ref_player);
    let _ = decode_all_buffered_audio(&mut ref_player);

    let (mut stream, _, _) = stream_decode_video_and_audio_interleaved(&multi_gop, 513);
    assert!(
        stream.keyframe_anchor_count() >= 10,
        "expected >= 10 recorded keyframe anchors, got {}",
        stream.keyframe_anchor_count()
    );

    for target_ms in [205.0, 1705.0, 4205.0, 6305.0] {
        assert!(ref_player.seek_video_ms(target_ms).expect("ref seek video"));
        ref_player.seek_audio_ms(target_ms).expect("ref seek audio");

        stream.seek_video_ms(target_ms).expect("stream seek video");
        stream.seek_audio_ms(target_ms).expect("stream seek audio");
        assert_eq!(stream.buffer_state(), StreamBufferState::NeedSeekReload);
        let reload_offset = stream.target_byte_offset() as usize;
        if target_ms >= 1000.0 {
            assert!(
                reload_offset > 0,
                "expected sparse anchor offset > 0 for target_ms={target_ms}"
            );
        }

        let outcome = push_range_chunked(&mut stream, &multi_gop, reload_offset, 513);
        assert_eq!(outcome, StreamPushOutcome::SeekFrameReady);
        assert_eq!(
            stream.rgba_frame(),
            ref_player.rgba_frame(),
            "seeked RGBA mismatch at target_ms={target_ms}"
        );
        assert_eq!(stream.last_video_pts_ms(), ref_player.last_video_pts_ms());
        assert_eq!(stream.next_video_pts_ms(), ref_player.next_video_pts_ms());

        // Compare next 6 video frames after seek.
        for step in 0..6 {
            let r_ref = ref_player.decode_video_frame(false).expect("ref post-seek");
            let r_str = stream.decode_video_frame(false).expect("stream post-seek");
            assert_eq!(
                r_str,
                StreamDecodeVideoResult::from(r_ref),
                "post-seek video result mismatch at target_ms={target_ms} step={step}"
            );
            assert_eq!(stream.rgba_frame(), ref_player.rgba_frame());
            assert_eq!(stream.last_video_pts_ms(), ref_player.last_video_pts_ms());
        }

        // Compare next 1024 stereo audio frames after seek bit-for-bit.
        let ref_frames = ref_player.decode_audio(1024).expect("ref post-seek audio");
        let stream_frames = match stream.decode_audio(1024).expect("stream post-seek audio") {
            StreamDecodeAudioResult::Frames(n) => n,
            StreamDecodeAudioResult::NeedMoreData => {
                panic!("unexpected NeedMoreData after full reload at target_ms={target_ms}")
            }
        };
        assert_eq!(stream_frames, ref_frames);
        assert_eq!(
            stream.audio_pcm(),
            ref_player.audio_pcm(),
            "post-seek audio PCM mismatch at target_ms={target_ms}"
        );
        assert!((stream.last_audio_pts_ms() - ref_player.last_audio_pts_ms()).abs() <= 0.01);
    }
}

#[test]
fn sparse_keyframe_table_enforces_256_entry_cap_and_stride_thinning() {
    let mut table = SparseKeyframeTable::new();
    for i in 0..2000u64 {
        table.record(KeyframeAnchor {
            frame_index: i * 30,
            byte_offset: i * 4096,
            skip_packets: 0,
        });
        assert!(table.len() <= MAX_KEYFRAME_ANCHORS);
    }
    assert!(table.stride() >= 8);
    assert_eq!(table.find_nearest_before(0).unwrap().frame_index, 0);

    for probe in [0u64, 15, 300, 12_345, 59_970, 999_999] {
        let anchor = table.find_nearest_before(probe).expect("anchor");
        assert!(anchor.frame_index <= probe);
    }
}

#[test]
fn streaming_backpressure_and_sliding_window_stay_bounded_under_continuous_feed() {
    assert_eq!(STREAM_BUFFER_HIGH_WATER_BYTES, 8 * 1024 * 1024);
    assert_eq!(STREAM_BUFFER_LOW_WATER_BYTES, 2 * 1024 * 1024);

    // Construct a > 9 MiB synthetic video stream (TINY_444_OGV data pages repeated).
    let gop_count = 17_000usize;
    let big_ogv = build_multi_gop_ogv(TINY_444_OGV, gop_count);
    assert!(
        big_ogv.len() > 9 * 1024 * 1024,
        "expected > 9 MiB synthetic stream, got {} bytes",
        big_ogv.len()
    );

    let mut reg = Registry::new();
    let total = big_ogv.len() as u64;
    let handle = reg.stream_open(total as u32, (total >> 32) as u32);
    assert_ne!(handle, 0);

    // Phase 1: push without decoding until BackpressureFull triggers at 8 MiB high-water.
    let mut pos = 0usize;
    let chunk_size = 128 * 1024;
    let mut hit_backpressure = false;
    while pos < big_ogv.len() {
        let state = reg.stream_buffer_state(handle);
        if state == StreamBufferState::BackpressureFull as i32 {
            hit_backpressure = true;
            break;
        }
        let end = (pos + chunk_size).min(big_ogv.len());
        let slice = &big_ogv[pos..end];
        let buf_id = reg.buf_alloc(slice.len() as u32);
        assert_ne!(buf_id, 0);
        reg.buf_slice_mut(buf_id).unwrap().copy_from_slice(slice);
        assert_eq!(reg.stream_push_chunk(handle, buf_id), 0);
        pos = end;
    }
    assert!(
        hit_backpressure,
        "must hit BackpressureFull at 8 MiB high-water"
    );
    let resident_at_high = reg.active_players_resident_bytes();
    assert!(
        resident_at_high >= STREAM_BUFFER_HIGH_WATER_BYTES,
        "resident {resident_at_high} should be >= 8 MiB at high-water"
    );
    assert!(
        resident_at_high <= 16 * 1024 * 1024,
        "resident {resident_at_high} exceeded 16 MiB ceiling"
    );

    // Phase 2: decode frames continuously while respecting BackpressureFull; verify consumed pages
    // release memory below 2 MiB low-water and peak memory stays <= 16 MiB for the entire stream.
    let mut cleared_backpressure = false;
    let mut peak_resident = resident_at_high;
    let mut decoded_frames = 0usize;
    let mut eof_sent = false;

    loop {
        let state = reg.stream_buffer_state(handle);
        if state == StreamBufferState::NeedMoreData as i32 {
            cleared_backpressure = true;
            if pos < big_ogv.len() {
                let end = (pos + chunk_size).min(big_ogv.len());
                let slice = &big_ogv[pos..end];
                let buf_id = reg.buf_alloc(slice.len() as u32);
                assert_ne!(buf_id, 0);
                reg.buf_slice_mut(buf_id).unwrap().copy_from_slice(slice);
                assert_eq!(reg.stream_push_chunk(handle, buf_id), 0);
                pos = end;
            } else if !eof_sent {
                assert_eq!(reg.stream_set_eof(handle), 0);
                eof_sent = true;
            }
        }
        peak_resident = peak_resident.max(reg.active_players_resident_bytes());

        let r = reg.decode_video_frame(handle, true);
        if r == StreamDecodeVideoResult::Eof as i32 {
            break;
        }
        if r == StreamDecodeVideoResult::NeedMoreData as i32 {
            if pos < big_ogv.len() {
                let end = (pos + chunk_size).min(big_ogv.len());
                let slice = &big_ogv[pos..end];
                let buf_id = reg.buf_alloc(slice.len() as u32);
                reg.buf_slice_mut(buf_id).unwrap().copy_from_slice(slice);
                assert_eq!(reg.stream_push_chunk(handle, buf_id), 0);
                pos = end;
            } else if !eof_sent {
                assert_eq!(reg.stream_set_eof(handle), 0);
                eof_sent = true;
            }
            continue;
        }
        assert!(r == 1 || r == 2, "unexpected decode return {r}");
        decoded_frames += 1;
    }

    assert!(cleared_backpressure, "must drain below 2 MiB low-water");
    assert!(decoded_frames >= gop_count * 3);
    assert!(
        peak_resident <= 16 * 1024 * 1024,
        "peak resident {peak_resident} exceeded 16 MiB bound"
    );
    // After draining all pages, only the tiny 32x32 RGBA buffer + sparse anchors remain.
    assert!(reg.active_players_resident_bytes() < 64 * 1024);

    assert!(reg.close_player(handle));
    assert_eq!(reg.active_players_resident_bytes(), 0);
    assert_eq!(reg.staging_total_bytes(), 0);
    assert_eq!(reg.total_memory_bytes(), 0);
}

#[test]
fn registry_unified_memory_ledger_enforces_quota_and_recovers_on_close() {
    assert_eq!(MAX_TOTAL_OGV_MEMORY_BYTES, 256 * 1024 * 1024);

    // Measure a single buffered TINY_444_OGV player's exact resident footprint.
    let single_resident = OgvPlayer::open(TINY_444_OGV.to_vec())
        .expect("open")
        .resident_bytes();
    assert!(single_resident >= TINY_444_OGV.len() + 32 * 32 * 4);

    // Set unified quota to fit 2 buffered players + 1 staging buffer, but reject a 3rd player.
    let limit = single_resident * 2 + TINY_444_OGV.len() + 2048;
    let mut reg = Registry::with_memory_limit(limit);

    let open_buffered = |r: &mut Registry| -> u32 {
        let b = r.buf_alloc(TINY_444_OGV.len() as u32);
        if b == 0 {
            return 0;
        }
        r.buf_slice_mut(b).unwrap().copy_from_slice(TINY_444_OGV);
        r.open_buf(b)
    };

    let h1 = open_buffered(&mut reg);
    assert_ne!(h1, 0);
    assert_eq!(reg.staging_total_bytes(), 0);
    assert_eq!(reg.active_players_resident_bytes(), single_resident);

    let h2 = open_buffered(&mut reg);
    assert_ne!(h2, 0);
    assert_eq!(reg.active_players_resident_bytes(), single_resident * 2);

    // A 3rd buffered player MUST fail gracefully without panic/OOM trap and without leaking staging.
    let h3_fail = open_buffered(&mut reg);
    assert_eq!(h3_fail, 0);
    assert!(reg.last_error().contains("quota exceeded"));
    assert_eq!(reg.staging_total_bytes(), 0);
    assert_eq!(reg.active_players_resident_bytes(), single_resident * 2);

    // Staging allocation that would push staging + active_players over limit MUST also fail cleanly.
    let over_buf = reg.buf_alloc((limit - reg.total_memory_bytes() + 1) as u32);
    assert_eq!(over_buf, 0);
    assert!(reg.last_error().contains("quota exceeded"));

    // Streaming player chunk push exceeding remaining headroom MUST fail cleanly without leaking staging.
    let s1 = reg.stream_open(TINY_444_OGV.len() as u32, 0);
    assert_ne!(s1, 0);
    let sb = reg.buf_alloc(TINY_444_OGV.len() as u32);
    assert_ne!(sb, 0);
    reg.buf_slice_mut(sb).unwrap().copy_from_slice(TINY_444_OGV);
    assert_eq!(reg.stream_push_chunk(s1, sb), -1);
    assert!(reg.last_error().contains("quota exceeded"));
    assert_eq!(reg.staging_total_bytes(), 0);

    // Closing h1 frees exact resident quota so opening a new buffered player succeeds immediately.
    assert!(reg.close_player(h1));
    assert!(reg.close_player(s1));
    assert_eq!(reg.active_players_resident_bytes(), single_resident);

    let h3_ok = open_buffered(&mut reg);
    assert_ne!(h3_ok, 0);
    assert_eq!(reg.active_players_resident_bytes(), single_resident * 2);

    // Closing all remaining players returns the ledger to exact 0.
    assert!(reg.close_player(h2));
    assert!(reg.close_player(h3_ok));
    assert_eq!(reg.active_players_resident_bytes(), 0);
    assert_eq!(reg.staging_total_bytes(), 0);
    assert_eq!(reg.total_memory_bytes(), 0);
}

#[test]
fn registry_streaming_abi_handles_need_more_data_and_seek_reload_codes() {
    let mut reg = Registry::new();
    let total = TINY_420_VORBIS_OGV.len() as u64;
    let h = reg.stream_open(total as u32, (total >> 32) as u32);
    assert_ne!(h, 0);
    assert_eq!(
        reg.stream_buffer_state(h),
        StreamBufferState::NeedMoreData as i32
    );
    assert_eq!(
        reg.decode_video_frame(h, false),
        StreamDecodeVideoResult::NeedMoreData as i32
    );
    assert_eq!(reg.decode_audio(h, 512), AUDIO_DECODE_NEED_MORE_DATA);

    // Push all bytes in 513B chunks.
    for chunk in TINY_420_VORBIS_OGV.chunks(513) {
        let b = reg.buf_alloc(chunk.len() as u32);
        reg.buf_slice_mut(b).unwrap().copy_from_slice(chunk);
        assert_eq!(reg.stream_push_chunk(h, b), StreamPushOutcome::Ok as i32);
    }
    assert_eq!(reg.stream_set_eof(h), StreamPushOutcome::Ok as i32);
    assert_eq!(reg.stream_buffer_state(h), StreamBufferState::Ready as i32);
    assert_eq!(reg.pixel_format_code(h), 420);

    // Seek via registry returns VIDEO_SEEK_RELOAD_REQUIRED and exposes target offset.
    assert_eq!(reg.seek_video_ms(h, 205.0), VIDEO_SEEK_RELOAD_REQUIRED);
    assert_eq!(reg.seek_audio_ms(h, 205.0), 0);
    assert_eq!(
        reg.stream_buffer_state(h),
        StreamBufferState::NeedSeekReload as i32
    );
    let offset = reg.stream_target_byte_offset(h) as usize;
    let b = reg.buf_alloc((TINY_420_VORBIS_OGV.len() - offset) as u32);
    reg.buf_slice_mut(b)
        .unwrap()
        .copy_from_slice(&TINY_420_VORBIS_OGV[offset..]);
    assert_eq!(
        reg.stream_push_chunk(h, b),
        StreamPushOutcome::SeekFrameReady as i32
    );
    let p = reg.player(h).expect("player exists");
    assert_eq!(p.rgba_frame().len(), 32 * 32 * 4);
    assert!((p.last_video_pts_ms() - 100.0).abs() < 1.0);
    assert!((p.next_video_pts_ms() - 300.0).abs() < 1.0);
    assert!(reg.decode_audio(h, 256) > 0);
    let p = reg.player(h).expect("player exists");
    assert!(!p.audio_pcm().is_empty());
    assert!((p.last_audio_pts_ms() - 205.0).abs() <= 1.0);
    assert!(reg.close_player(h));
    assert_eq!(reg.total_memory_bytes(), 0);
}

#[test]
fn streaming_rejects_non_theora_ogg_fail_fast_after_bos_phase() {
    let mut non_theora = Vec::new();
    // BOS page for an unrelated logical stream (not Theora) followed by a non-BOS data page.
    let make_page = |header_type: u8, seqno: u32, payload: &[u8]| -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(b"OggS");
        p.push(0);
        p.push(header_type);
        p.extend_from_slice(&0i64.to_le_bytes());
        p.extend_from_slice(&42u32.to_le_bytes());
        p.extend_from_slice(&seqno.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes());
        p.push(1);
        p.push(payload.len() as u8);
        p.extend_from_slice(payload);
        p
    };
    non_theora.extend_from_slice(&make_page(0x02, 0, b"\x01vorbis_dummy_bos"));
    non_theora.extend_from_slice(&make_page(0x00, 1, b"data_page"));

    let mut player = StreamingOgvPlayer::new(non_theora.len() as u64);
    let err = player
        .push_chunk(&non_theora, usize::MAX)
        .expect_err("non-Theora Ogg must fail fast");
    assert!(err.contains("no Ogg Theora"));
}

#[test]
fn streaming_theora_vorbis_video_only_never_deadlocks_under_autoplay_suspended_audio() {
    // Build a > 9 MiB Theora + Vorbis interleaved stream (~761 B per GOP -> 13,000 GOPs ~= 9.9 MiB).
    let gop_count = 13_000usize;
    let big_av_ogv = build_multi_gop_ogv(TINY_420_VORBIS_OGV, gop_count);
    assert!(
        big_av_ogv.len() > 9 * 1024 * 1024,
        "expected > 9 MiB Theora+Vorbis stream, got {} bytes",
        big_av_ogv.len()
    );

    let mut reg = Registry::new();
    let total = big_av_ogv.len() as u64;
    let handle = reg.stream_open(total as u32, (total >> 32) as u32);
    assert_ne!(handle, 0);

    let chunk_size = 128 * 1024;
    let mut pos = 0usize;
    let mut eof_sent = false;
    let mut peak_resident = 0usize;
    let mut decoded_frames = 0usize;
    let mut saw_backpressure = false;

    // Phase 1: push chunks until BackpressureFull triggers before any decoding (worst-case start).
    while pos < big_av_ogv.len() {
        if reg.stream_buffer_state(handle) == StreamBufferState::BackpressureFull as i32 {
            saw_backpressure = true;
            break;
        }
        let end = (pos + chunk_size).min(big_av_ogv.len());
        let slice = &big_av_ogv[pos..end];
        let buf_id = reg.buf_alloc(slice.len() as u32);
        assert_ne!(buf_id, 0);
        reg.buf_slice_mut(buf_id).unwrap().copy_from_slice(slice);
        assert_eq!(reg.stream_push_chunk(handle, buf_id), 0);
        pos = end;
        peak_resident = peak_resident.max(reg.active_players_resident_bytes());
    }
    assert!(saw_backpressure, "expected BackpressureFull at 8 MiB");
    assert!(reg.player(handle).expect("player").metadata().has_audio);

    // Phase 2: simulate autoplay-suspended AudioContext (ZERO decode_audio calls!).
    // Drive ONLY via stream_buffer_state() (strictly obeying BackpressureFull, exactly like
    // ogv-worker.mjs!) — video MUST drain stale unconsumed Vorbis pages and play completely to EOF
    // with zero deadlocks and peak resident <= 16 MiB.
    let mut stall_guard = 0usize;
    loop {
        let state = reg.stream_buffer_state(handle);
        if state == StreamBufferState::NeedMoreData as i32 {
            if pos < big_av_ogv.len() {
                let end = (pos + chunk_size).min(big_av_ogv.len());
                let slice = &big_av_ogv[pos..end];
                let buf_id = reg.buf_alloc(slice.len() as u32);
                assert_ne!(buf_id, 0);
                reg.buf_slice_mut(buf_id).unwrap().copy_from_slice(slice);
                assert_eq!(reg.stream_push_chunk(handle, buf_id), 0);
                pos = end;
            } else if !eof_sent {
                assert_eq!(reg.stream_set_eof(handle), 0);
                eof_sent = true;
            }
        }
        peak_resident = peak_resident.max(reg.active_players_resident_bytes());

        let r = reg.decode_video_frame(handle, true);
        if r == StreamDecodeVideoResult::Eof as i32 {
            break;
        }
        if r == StreamDecodeVideoResult::NeedMoreData as i32 {
            stall_guard += 1;
            assert!(
                stall_guard < 256,
                "video deadlocked under autoplay-suspended audio (state={}, pos={}/{}, resident={})",
                reg.stream_buffer_state(handle),
                pos,
                big_av_ogv.len(),
                reg.active_players_resident_bytes()
            );
            continue;
        }
        assert!(r == 1 || r == 2, "unexpected decode video result {r}");
        stall_guard = 0;
        decoded_frames += 1;
    }

    assert_eq!(pos, big_av_ogv.len());
    assert!(decoded_frames >= gop_count * 3);
    assert!(
        peak_resident <= 16 * 1024 * 1024,
        "peak resident {peak_resident} exceeded 16 MiB bound"
    );

    // Verify that after autoplay-suspended video-only playback dropped stale Vorbis pages,
    // a subsequent paired audio-sync seek (simulating user gesture unlocking AudioContext)
    // reloads cleanly from sparse anchors and decodes valid audio PCM + video frame.
    let unlock_ms = 2_000.0;
    assert_eq!(
        reg.seek_video_ms(handle, unlock_ms),
        VIDEO_SEEK_RELOAD_REQUIRED
    );
    assert_eq!(reg.seek_audio_ms(handle, unlock_ms), 0);
    assert_eq!(
        reg.stream_buffer_state(handle),
        StreamBufferState::NeedSeekReload as i32
    );
    let mut reload_pos = reg.stream_target_byte_offset(handle) as usize;
    assert!(
        reload_pos > 0,
        "expected sparse anchor offset > 0 after unlock"
    );
    let mut seek_done = false;
    while reload_pos < big_av_ogv.len() && !seek_done {
        let end = (reload_pos + chunk_size).min(big_av_ogv.len());
        let slice = &big_av_ogv[reload_pos..end];
        let buf_id = reg.buf_alloc(slice.len() as u32);
        assert_ne!(buf_id, 0);
        reg.buf_slice_mut(buf_id).unwrap().copy_from_slice(slice);
        let outcome = reg.stream_push_chunk(handle, buf_id);
        assert!(outcome >= 0);
        if outcome == StreamPushOutcome::SeekFrameReady as i32 {
            seek_done = true;
        }
        reload_pos = end;
    }
    assert!(seek_done, "paired unlock seek must complete cleanly");
    assert!(
        reg.decode_audio(handle, 512) > 0,
        "Vorbis audio must decode cleanly after unlock seek"
    );

    assert!(reg.close_player(handle));
    assert_eq!(reg.total_memory_bytes(), 0);
}

#[test]
fn streaming_cross_track_hysteresis_does_not_deadlock_starved_track() {
    // Tight custom watermarks: high=256 KiB, low=64 KiB on multi-GOP Theora+Vorbis stream.
    let av = build_multi_gop_ogv(TINY_420_VORBIS_OGV, 450);
    assert!(av.len() > 300 * 1024);
    let mut player = StreamingOgvPlayer::with_watermarks(av.len() as u64, 256 * 1024, 64 * 1024);

    // Push past high-water (256 KiB) to engage backpressure_active.
    let mut pos = 0usize;
    while pos < av.len() && player.buffer_state() != StreamBufferState::BackpressureFull {
        let end = (pos + 32 * 1024).min(av.len());
        player
            .push_chunk(&av[pos..end], usize::MAX)
            .expect("push chunk");
        pos = end;
    }
    assert_eq!(player.buffer_state(), StreamBufferState::BackpressureFull);

    // Drain ONLY video packets until theora_queue empties while vorbis_queue retains data.
    let mut drained_video = 0usize;
    while matches!(
        player.decode_video_frame(true).expect("decode"),
        StreamDecodeVideoResult::DecodedFrame | StreamDecodeVideoResult::DuplicateFrame
    ) {
        drained_video += 1;
    }
    assert!(drained_video > 0);
    // Once video is starved (0 packets), buffer_state MUST NOT stay deadlocked in BackpressureFull!
    assert_eq!(player.buffer_state(), StreamBufferState::NeedMoreData);
}

#[test]
fn registry_ledger_resident_bytes_and_active_players_track_lifecycle_and_reset_on_close() {
    let mut reg = Registry::new();
    assert_eq!(reg.resident_bytes_u32(), 0);
    assert_eq!(reg.active_players_u32(), 0);

    let total = TINY_420_VORBIS_OGV.len() as u64;
    let handle = reg.stream_open(total as u32, (total >> 32) as u32);
    assert_ne!(handle, 0);
    assert_eq!(reg.active_players_u32(), 1);

    let buf_id = reg.buf_alloc(TINY_420_VORBIS_OGV.len() as u32);
    assert_ne!(buf_id, 0);
    assert!(reg.resident_bytes_u32() >= TINY_420_VORBIS_OGV.len() as u32);
    reg.buf_slice_mut(buf_id)
        .expect("staging slice")
        .copy_from_slice(TINY_420_VORBIS_OGV);
    assert!(reg.stream_push_chunk(handle, buf_id) >= 0);
    assert_eq!(reg.active_players_u32(), 1);
    assert!(
        reg.resident_bytes_u32() > 0,
        "expected non-zero ledger resident bytes while player holds buffered stream data"
    );

    assert!(reg.close_player(handle));
    assert_eq!(reg.active_players_u32(), 0);
    assert_eq!(reg.resident_bytes_u32(), 0);
}
