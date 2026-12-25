//! Multi-loop mixer integration tests verifying Ogg Vorbis, Ogg Opus (`loop_start = 512` and
//! `loop_start = 100_000`), and MP3 streaming parity against `VoiceSource::Clip` across 3 full
//! loop wraps, seam continuity, hot-cache hits, and O(1) bounded wrap decode cost.
//!
//! All embedded audio fixtures are 100%-original synthetic mathematical sine waves generated
//! specifically for testing (no third-party assets).

use std::sync::Arc;

use crate::audio::{
    AudioDecodeLimits, AudioFormat, AudioStream, AudioStreamStats, LOOP_HOT_CACHE_FRAMES,
    decode_audio_with_hint, detect_audio_format,
};

use super::{PlayParams, SoftwareMixer};

fn decode_b64(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in bytes {
        if b == b'=' {
            break;
        }
        let Some(v) = val(b) else {
            continue;
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    out
}

struct MultiLoopReport {
    max_sample_diff: f32,
    max_seam_step_diff: f32,
    wrap_quantum_max_packets: u64,
    per_wrap_frames_decoded: Vec<u64>,
    per_wrap_packets_decoded: Vec<u64>,
    total_stats: AudioStreamStats,
}

struct MultiLoopCase<'a> {
    encoded: Arc<[u8]>,
    hint_ext: Option<&'a str>,
    params: PlayParams,
    mixer_rate: u32,
    loop_start: u64,
    loop_len: u64,
    wraps: usize,
    tolerance: f32,
}

fn run_multi_loop_parity_and_cost(case: MultiLoopCase<'_>) -> MultiLoopReport {
    let MultiLoopCase {
        encoded,
        hint_ext,
        params,
        mixer_rate,
        loop_start,
        loop_len,
        wraps,
        tolerance,
    } = case;
    let clip = Arc::new(
        decode_audio_with_hint(&encoded, hint_ext).expect("reference full decode must succeed"),
    );
    let source_rate = clip.sample_rate;
    let loop_end = loop_start + loop_len;
    assert!(
        (loop_end as usize) <= clip.frame_count(),
        "loop_end={loop_end} exceeds clip frames={}",
        clip.frame_count()
    );

    let mut clip_mixer = SoftwareMixer::new(mixer_rate).unwrap();
    let mut stream_mixer = SoftwareMixer::new(mixer_rate).unwrap();
    let _c_id = clip_mixer.play(Arc::clone(&clip), params).unwrap();
    let stream = AudioStream::open(encoded, hint_ext, AudioDecodeLimits::default()).unwrap();
    let s_id = stream_mixer.play_stream(stream, params).unwrap();

    let step = (f64::from(source_rate) / f64::from(mixer_rate)) * f64::from(params.pitch);
    let total_source_frames = loop_end as f64 + (wraps as f64) * (loop_len as f64) + 5_120.0;
    let total_output_frames = (total_source_frames / step).ceil() as usize;

    let mut clip_buf = [0.0f32; 128 * 2];
    let mut stream_buf = [0.0f32; 128 * 2];
    let mut rendered = 0usize;
    let mut prev_pos = stream_mixer.voice_position_frames(s_id).unwrap();
    let mut prev_clip_frame = [0.0f32; 2];
    let mut prev_stream_frame = [0.0f32; 2];
    let mut have_prev_frame = false;

    let mut max_sample_diff = 0.0f32;
    let mut max_seam_step_diff = 0.0f32;
    let mut wrap_quantum_max_packets = 0u64;
    let mut wrap_snapshots: Vec<AudioStreamStats> = Vec::new();

    while rendered < total_output_frames {
        let n = (total_output_frames - rendered).min(128);
        let stats_before = stream_mixer.voice_stream_stats(s_id).unwrap();
        clip_mixer.render_interleaved_f32(&mut clip_buf[..n * 2]);
        stream_mixer.render_interleaved_f32(&mut stream_buf[..n * 2]);
        let stats_after = stream_mixer.voice_stream_stats(s_id).unwrap();
        let cur_pos = stream_mixer.voice_position_frames(s_id).unwrap();

        let wrapped_this_quantum = prev_pos > (loop_end as f64 - 2048.0)
            && cur_pos < (loop_start as f64 + 2048.0)
            && cur_pos < prev_pos;
        if wrapped_this_quantum {
            let pkt_delta = stats_after.packets_decoded - stats_before.packets_decoded;
            wrap_quantum_max_packets = wrap_quantum_max_packets.max(pkt_delta);
            wrap_snapshots.push(stats_after);
        }

        let near_seam = wrapped_this_quantum
            || (cur_pos >= loop_start as f64 + (LOOP_HOT_CACHE_FRAMES as f64) - 512.0
                && cur_pos <= loop_start as f64 + (LOOP_HOT_CACHE_FRAMES as f64) + 512.0);

        for frame_i in 0..n {
            let c = [clip_buf[frame_i * 2], clip_buf[frame_i * 2 + 1]];
            let s = [stream_buf[frame_i * 2], stream_buf[frame_i * 2 + 1]];
            let diff = (c[0] - s[0]).abs().max((c[1] - s[1]).abs());
            assert!(
                diff <= tolerance,
                "sample mismatch at out_frame={} (src_pos={cur_pos:.1}): clip={c:?} stream={s:?} diff={diff}",
                rendered + frame_i
            );
            max_sample_diff = max_sample_diff.max(diff);
            if have_prev_frame && near_seam {
                let dc_l = c[0] - prev_clip_frame[0];
                let ds_l = s[0] - prev_stream_frame[0];
                let dc_r = c[1] - prev_clip_frame[1];
                let ds_r = s[1] - prev_stream_frame[1];
                let step_diff = (dc_l - ds_l).abs().max((dc_r - ds_r).abs());
                assert!(
                    step_diff <= tolerance * 2.0,
                    "seam discontinuity at out_frame={} (src_pos={cur_pos:.1}): step_diff={step_diff}",
                    rendered + frame_i
                );
                max_seam_step_diff = max_seam_step_diff.max(step_diff);
            }
            prev_clip_frame = c;
            prev_stream_frame = s;
            have_prev_frame = true;
        }

        prev_pos = cur_pos;
        rendered += n;
    }

    assert!(
        wrap_snapshots.len() >= wraps,
        "expected at least {wraps} loop wraps, observed {}",
        wrap_snapshots.len()
    );
    let mut per_wrap_frames_decoded = Vec::new();
    let mut per_wrap_packets_decoded = Vec::new();
    for pair in wrap_snapshots.windows(2) {
        per_wrap_frames_decoded.push(pair[1].frames_decoded - pair[0].frames_decoded);
        per_wrap_packets_decoded.push(pair[1].packets_decoded - pair[0].packets_decoded);
    }

    MultiLoopReport {
        max_sample_diff,
        max_seam_step_diff,
        wrap_quantum_max_packets,
        per_wrap_frames_decoded,
        per_wrap_packets_decoded,
        total_stats: stream_mixer.voice_stream_stats(s_id).unwrap(),
    }
}

#[test]
fn ogg_vorbis_three_loop_wraps_match_clip_with_hot_cache_and_o1_wrap_cost() {
    let bytes: Arc<[u8]> = Arc::from(decode_b64(SYNTHETIC_VORBIS_LONG_B64));
    assert_eq!(detect_audio_format(&bytes), Some(AudioFormat::OggVorbis));

    // Verify embedded LOOPSTART=6000 / LOOPLENGTH=16000 tags auto-configure the hot cache.
    let probe_stream = AudioStream::open(
        Arc::clone(&bytes),
        Some("ogg"),
        AudioDecodeLimits::default(),
    )
    .unwrap();
    assert_eq!(probe_stream.loop_start_frames(), Some(6_000));
    assert_eq!(probe_stream.loop_length_frames(), Some(16_000));
    assert!(probe_stream.loop_hot_cache_bytes() <= 32 * 1024);
    drop(probe_stream);

    // Native 22,050 Hz, 3 full wraps (loop [6000, 22000), crossing hot-cache seam at 10096).
    let report = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: Arc::clone(&bytes),
        hint_ext: Some("ogg"),
        params: PlayParams::bgm(),
        mixer_rate: 22_050,
        loop_start: 6_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    assert!(report.max_sample_diff <= 1e-4);
    assert!(report.max_seam_step_diff <= 2e-4);
    assert_eq!(report.total_stats.linear_fallback_seeks, 0);
    assert!(
        report.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 3,
        "expected >= 3x hot cache hits, got {:?}",
        report.total_stats
    );
    assert!(
        report.wrap_quantum_max_packets <= 1,
        "wrap quantum decoded {} packets (expected no synchronous priming spike)",
        report.wrap_quantum_max_packets
    );
    for &frames in &report.per_wrap_frames_decoded {
        // Loop body outside 4096 hot cache is ~11,904 frames + ~4,096 priming frames (+ packet rounding).
        assert!(
            frames <= 24_000,
            "Vorbis wrap decode cost exceeded O(1) bound: {frames} frames (stats={:?})",
            report.total_stats
        );
    }

    // Resampled 48 kHz + non-unity pitch across 3 full wraps.
    let resampled = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: bytes,
        hint_ext: Some("ogg"),
        params: PlayParams::bgm().with_pitch(1.23).with_pan(-60),
        mixer_rate: 48_000,
        loop_start: 6_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    assert_eq!(resampled.total_stats.linear_fallback_seeks, 0);
    assert!(resampled.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 2);
}

#[test]
fn ogg_opus_loop_start_512_and_100000_three_wraps_match_clip_with_o1_wrap_cost() {
    let bytes: Arc<[u8]> = Arc::from(decode_b64(SYNTHETIC_OPUS_LONG_B64));
    assert_eq!(detect_audio_format(&bytes), Some(AudioFormat::OggOpus));

    // Case A: loop_start = 512 (<= 4096, previously triggered linear-from-start reopen!).
    let report_512 = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: Arc::clone(&bytes),
        hint_ext: Some("opus"),
        params: PlayParams::bgm().with_loop_range(512, Some(16_000)),
        mixer_rate: 48_000,
        loop_start: 512,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    assert!(report_512.max_sample_diff <= 1e-4);
    assert!(report_512.max_seam_step_diff <= 2e-4);
    assert_eq!(
        report_512.total_stats.linear_fallback_seeks, 0,
        "Opus loop_start=512 must bypass linear-from-start degradation: {:?}",
        report_512.total_stats
    );
    assert!(
        report_512.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 3,
        "expected >= 3x hot cache hits for Opus loop_start=512, got {:?}",
        report_512.total_stats
    );
    assert!(
        report_512.wrap_quantum_max_packets <= 1,
        "Opus loop_start=512 wrap quantum decoded {} packets",
        report_512.wrap_quantum_max_packets
    );

    // Case B: loop_start = 100_000 (~200x larger loop_start, same 16,000-frame loop length).
    let report_100k = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: Arc::clone(&bytes),
        hint_ext: Some("opus"),
        params: PlayParams::bgm().with_loop_range(100_000, Some(16_000)),
        mixer_rate: 48_000,
        loop_start: 100_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    assert!(report_100k.max_sample_diff <= 1e-4);
    assert!(report_100k.max_seam_step_diff <= 2e-4);
    assert_eq!(
        report_100k.total_stats.linear_fallback_seeks, 0,
        "Opus loop_start=100_000 must not fall back to linear-from-start: {:?}",
        report_100k.total_stats
    );
    assert!(
        report_100k.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 3,
        "expected >= 3x hot cache hits for Opus loop_start=100_000, got {:?}",
        report_100k.total_stats
    );
    assert!(
        report_100k.wrap_quantum_max_packets <= 1,
        "Opus loop_start=100_000 wrap quantum decoded {} packets",
        report_100k.wrap_quantum_max_packets
    );

    // Assert wrap decode cost is strictly O(1) bounded constant (nowhere near O(loop_start = 100,000)).
    for (&frames_512, &pkts_512) in report_512
        .per_wrap_frames_decoded
        .iter()
        .zip(&report_512.per_wrap_packets_decoded)
    {
        assert!(
            frames_512 <= 25_000 && pkts_512 <= 28,
            "Opus loop_start=512 wrap cost exceeded O(1) bound: {frames_512} frames / {pkts_512} pkts"
        );
    }
    for (&frames_100k, &pkts_100k) in report_100k
        .per_wrap_frames_decoded
        .iter()
        .zip(&report_100k.per_wrap_packets_decoded)
    {
        // Post-hot-cache loop body (~11,904 frames) + O(1) Opus priming (~12,288 frames) << 100,000!
        assert!(
            frames_100k <= 32_000 && pkts_100k <= 35,
            "Opus loop_start=100_000 wrap cost scaled with loop_start: {frames_100k} frames / {pkts_100k} pkts"
        );
    }

    // Resampled 44.1 kHz + non-unity pitch across 3 wraps at loop_start = 100_000.
    let resampled = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: bytes,
        hint_ext: Some("opus"),
        params: PlayParams::bgm()
            .with_loop_range(100_000, Some(16_000))
            .with_pitch(1.15)
            .with_gain(0.85),
        mixer_rate: 44_100,
        loop_start: 100_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    assert_eq!(resampled.total_stats.linear_fallback_seeks, 0);
    assert!(resampled.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 2);
}

#[test]
fn mp3_three_loop_wraps_match_clip_with_hot_cache_and_o1_wrap_cost() {
    let bytes: Arc<[u8]> = Arc::from(decode_b64(SYNTHETIC_MP3_LONG_B64));
    assert_eq!(detect_audio_format(&bytes), Some(AudioFormat::Mp3));

    // Compare shallow loop_start = 6_000 vs deep loop_start = 24_000 with identical loop_length = 16_000.
    let report_early = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: Arc::clone(&bytes),
        hint_ext: Some("mp3"),
        params: PlayParams::bgm().with_loop_range(6_000, Some(16_000)),
        mixer_rate: 22_050,
        loop_start: 6_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    let report_late = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: Arc::clone(&bytes),
        hint_ext: Some("mp3"),
        params: PlayParams::bgm().with_loop_range(24_000, Some(16_000)),
        mixer_rate: 22_050,
        loop_start: 24_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });

    for (label, report) in [("early(6k)", &report_early), ("late(24k)", &report_late)] {
        assert!(
            report.max_sample_diff <= 1e-4,
            "MP3 {label} max_sample_diff={}",
            report.max_sample_diff
        );
        assert!(
            report.max_seam_step_diff <= 2e-4,
            "MP3 {label} max_seam_step_diff={}",
            report.max_seam_step_diff
        );
        assert_eq!(
            report.total_stats.linear_fallback_seeks, 0,
            "MP3 {label} should not use linear fallback: {:?}",
            report.total_stats
        );
        assert!(
            report.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 3,
            "MP3 {label} expected >= 3x hot cache hits, got {:?}",
            report.total_stats
        );
        assert!(
            report.wrap_quantum_max_packets <= 1,
            "MP3 {label} wrap quantum decoded {} packets",
            report.wrap_quantum_max_packets
        );
        for (&frames, &pkts) in report
            .per_wrap_frames_decoded
            .iter()
            .zip(&report.per_wrap_packets_decoded)
        {
            assert!(
                frames <= 24_000 && pkts <= 45,
                "MP3 {label} wrap cost exceeded O(1) bound: {frames} frames / {pkts} pkts"
            );
        }
    }

    // Resampled 44.1 kHz + non-unity pitch across 3 full MP3 wraps.
    let resampled = run_multi_loop_parity_and_cost(MultiLoopCase {
        encoded: bytes,
        hint_ext: Some("mp3"),
        params: PlayParams::bgm()
            .with_loop_range(24_000, Some(16_000))
            .with_pitch(1.17)
            .with_pan(45),
        mixer_rate: 44_100,
        loop_start: 24_000,
        loop_len: 16_000,
        wraps: 3,
        tolerance: 1e-4,
    });
    assert_eq!(resampled.total_stats.linear_fallback_seeks, 0);
    assert!(resampled.total_stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 2);
}

const SYNTHETIC_VORBIS_LONG_B64: &str = concat!(
    "T2dnUwACAAAAAAAAAAA4hQ6DAAAAAJKeIqQBHgF2b3JiaXMAAAAAASJWAAAAAAAAHp0AAAAAAACpAU9nZ1MAAAAAAAAAAAAA",
    "OIUOgwEAAABwyaILDmX////////////////FA3ZvcmJpcwwAAABMYXZmNjEuNy4xMDMDAAAAHwAAAGVuY29kZXI9TGF2YzYx",
    "LjE5LjEwMSBsaWJ2b3JiaXMOAAAATE9PUFNUQVJUPTYwMDAQAAAATE9PUExFTkdUSD0xNjAwMAEFdm9yYmlzIkJDVgEAQAAA",
    "GEIQKgWtY446yBUhjBmioELKKccdQtAhoyRDiDrGNccYY0e5ZIpCyYHQkFUAAEAAAKQcV1BySS3nnHOjGFfMcegg55xz5SBn",
    "zHEJJeecc44555JyjjHnnHOjGFcOcikt55xzgRRHinGnGOecc6QcR4pxqBjnnHNtMbeScs4555xz5iCHUnKuNeecc6QYZw5y",
    "CyXnnHPGIGfMcesg55xzjDW31HLOOeecc84555xzzjnnnHOMMeecc84555xzbjHnFnOuOeecc8455xxzzjnnnHMgNGQVAJAA",
    "AKChKIriKA4QGrIKAMgAABBAcRRHkRRLsRzL0SQNCA1ZBQAAAQAIAACgSIakSIqlWI5maZ4meqIomqIqq7JpyrIsy7Lrui4Q",
    "GrIKAEgAAFBRFMVwFAcIDVkFAGQAAAhgKIqjOI7kWJKlWZ4HhIasAgCAAAAEAABQDEexFE3xJM/yPM/zPM/zPM/zPM/zPM/z",
    "PM/zPA0IDVkFACAAAACCKGQYA0JDVgEAQAAACCEaGUOdUhJcChZCHBFDHULOQ6mlg+AphSVj0lOsQQghfO89995774HQkFUA",
    "ABAAAGEUOIiBxyQIIYRiFCdEcaYgCCGE5SRYynnoJAjdgxBCuJx7y7n33nsgNGQVAAAIAMAghBBCCCGEEEIIKaSUUkgppphi",
    "iinHHHPMMccggwwy6KCTTjrJpJJOOsoko45Saym1FFNMseUWY6211pxzr0EpY4wxxhhjjDHGGGOMMcYYIwgNWQUAgAAAEAYZ",
    "ZJBBCCGEFFJIKaaYcswxxxwDQkNWAQCAAAACAAAAHEVSJEdyJEeSJMmSLEmTPMuzPMuzPE3URE0VVdVVbdf2bV/2bd/VZd/2",
    "ZdvVZV2WZd21bV3WXV3XdV3XdV3XdV3XdV3XdV3XgdCQVQCABACAjuQ4juQ4juRIjqRIChAasgoAkAEAEACAoziK40iO5FiO",
    "JVmSJmmWZ3mWp3maqIkeEBqyCgAABAAQAAAAAACAoiiKoziOJFmWpmmep3qiKJqqqoqmqaqqapqmaZqmaZqmaZqmaZqmaZqm",
    "aZqmaZqmaZqmaZqmaZqmaQKhIasAAAkAAB3HcRxHcRzHcSRHkiQgNGQVACADACAAAENRHEVyLMeSNEuzPMvTRM/0XFE2dVNX",
    "bSA0ZBUAAAgAIAAAAAAAAMdzPMdzPMmTPMtzPMeTPEnTNE3TNE3TNE3TNE3TNE3TNE3TNE3TNE3TNE3TNE3TNE3TNE3TNE3T",
    "NE0DQkNWAgBkAAAQk5BKTrFXRinGJLReKqQUk9R7qJhiTDrtqUIGKQe5h0ohpaDT3jKlkFIMe6eYQsgY6qGDkDGFsNfac8+9",
    "9x4IDVkRAEQBAADGIMYQY8gxJiWDEjHHJGRSIueclE5KJqWkVlrMpISYSouRc05KJyWTUloLqWWSSmslpgIAAAIcAAACLIRC",
    "Q1YEAFEAAIgxSCmkFFJKMaeYQ0opx5RjSCnlnHJOOceYdBAq5xh0DkqklHKOOaeccxIyB5VzDkImnQAAgAAHAIAAC6HQkBUB",
    "QJwAAICQc4oxCBFjEEIJKYVQUqqck9JBSamDklJJqcWSUoyVc1I6CSl1ElIqKcVYUootpFRjaS3X0lKNLcacW4y9hpRiLanV",
    "WlqrucVYc4s198g5Sp2U1jopraXWak2t1dpJaS2k1mJpLcbWYs0pxpwzKa2FlmIrqcXYYss1tZhzaS3XFGPPKcaea6y5x5yD",
    "MK3VnFrLOcWYe8yx55hzD5JzlDoprXVSWkut1ZpaqzWT0lpprcaQWostxpxbizFnUlosqcVYWooxxZhziy3X0FquKcacU4s5",
    "x1qDkrH2XlqrOcWYe4qt55hzMDbHnjtKuZbWei6t9V5zLkLW3ItoLefUag8qxp5zzsHY3IMQreWcauw9xdh77jkY23Pwrdbg",
    "W81FyJyD0Ln4pnswRtXag8y1CJlzEDroInTwyXiUai6t5Vxa6z3WGnzNOQjRWu4pxt5Ti73XnpuwvQchWss9xdiDijH4mnMw",
    "OudiVK3Bx5yDkLUWoXsvSucglKq1B5lrUDLXInTwxeigiy8AAGDAAQAgwIQyUGjIigAgTgCAQcg5pRiESikIoYSUQigpVYxJ",
    "yJiDkjEnpZRSWggltYoxCJljUjLHpIQSWioltBJKaamU0loopbWWWowptRZDKamFUlorpbSWWqoxtVZjxJiUzDkpmWNSSimt",
    "lVJaqxyTkjEoqYOQSikpxVJSi5VzUjLoqHQQSiqpxFRSaa2k0lIppcWSUmwpxVRbi7WGUlosqcRWUmoxtVRbizHXiDEpGXNS",
    "MueklFJSK6W0ljknpYOOSuagpJJSa6WkFDPmpHQOSsogo1JSii2lElMopbWSUmylpNZajLWm1FotJbVWUmqxlBJbizHXFktN",
    "nZTWSioxhlJaazHmmlqLMZQSWykpxpJKbK3FmltsOYZSWiypxFZKarHVlmNrsebUUo0ptZpbbLnGlFOPtfacWqs1tVRja7Hm",
    "WFtvtdacOymthVJaKyXFmFqLscVYcygltpJSbKWkGFtsubYWYw+htFhKarGkEmNrMeYYW46ptVpbbLmm1GKttfYcW249pRZr",
    "i7Hm0lKNNdfeY005FQAAMOAAABBgQhkoNGQlABAFAAAYwxhjEBqlnHNOSoOUc85JyZyDEEJKmXMQQkgpc05CSi1lzkFIqbVQ",
    "SkqtxRZKSam1FgsAAChwAAAIsEFTYnGAQkNWAgBRAACIMUoxBqExRinnIDTGKMUYhEopxpyTUCnFmHNQMsecg1BK5pxzEEoJ",
    "IZRSSkohhFJKSakAAIACBwCAABs0JRYHKDRkRQAQBQAAGGOcM84hCp2lzlIkqaPWUWsopRpLjJ3GVnvrudMae225N5RKjanW",
    "jmvLudXeaU09txwLAAA7cAAAO7AQCg1ZCQDkAQAQxijFmHPOGYUYc8455wxSjDnnnHOKMeecgxBCxZhzzkEIIXPOOQihhJI5",
    "5xyEEEronINQSimldM5BCKGUUjrnIIRSSimdcxBKKaWUAgCAChwAAAJsFNmcYCSo0JCVAEAeAABgDELOSWmtYcw5CC3V2DDG",
    "HJSUYoucg5BSi7lGzEFIKcagOygptRhs8J2ElFqLOQeTUos1596DSKm1moPOPdVWc8+995xirDXn3nMvAAB3wQEA7MBGkc0J",
    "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",
); // 5878 bytes

const SYNTHETIC_OPUS_LONG_B64: &str = concat!(
    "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",
); // 15247 bytes

const SYNTHETIC_MP3_LONG_B64: &str = concat!(
    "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",
    "EGiuuh+7H/////2VC7Yl8OM7VYRADmBwAiaGJWJwV5GQg2HFcxVkvTfxBbMGIAAaALV448NyjPtiXw496mAQAuYIwB5pkmLn",
    "KYwY4F4E//NARPIFgCsUAGv9EAtQWiwA3/JgFBhnmRGqkB8YGYAIYAIrtrj+S8DViD+OoXnLJhwB5gVA7GFIHEaBBW5jnAbG",
    "BQAqYEIAq73acSkxt7//zj62y7cPiAAwDAfiAAAwVhADHYF6NbX/80JE6wVYKxYAf7kgCqhaLADfsmAPcw6wvzBfAPX+oI1i",
    "u4cDqmk20BdboYoHEg+iEkEOYxrJaa+uGbkYEDy5p2aIgPOCETHQVcjbnk4AVoEUAUCxLSM+EiDcEbROF5uJyJmcG8yTLqP/",
    "80Bk6QVoKyJQe54hCsBSQAD3PEHxwHiUJ5TYySSMf5fMi4cRN0Voqpf/PoAwSPn6rfygAE7QgAwg8JIBhgkBQICcvMx8LV8a",
    "digZst8Zdvk8BgCChzEh5iICht2FxicEhMB6Ds8TgP/zQkTlBLAnKACvAAAKKFpIAV4AALwOkI3IczTTPJaXtDIUr3f/Rygl",
    "WINH1v/+xzs8CJuDnVv//+8gx5bRLEW/gMBpOO/9YHIMeapTEGE2FyMpzP0W0TFThehISwooW4hS0pVcrldGlf/zQGTqDNi/",
    "QBXNtAAZcTZcCZ14AIWWLhQoCqIKOChuILiCuhHQjvmLBYNNkIIkpYVOIhUTNWqhQ2hQs0ia2MFVTEFNRTMuMTAwVVVVVVVV",
    "VVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVV//NCZHAGCD7yAOeMAIYIaeQByQABVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVV",
    "VVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVV",
); // 8481 bytes
