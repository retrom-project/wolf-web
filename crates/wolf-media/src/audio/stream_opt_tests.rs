//! Unit tests for `LOOPSTART` hot-zone cache, bounded sparse seek anchor table, non-matching
//! timebase / container-overshoot anchor recovery, and unseekable container fallback.

use std::sync::Arc;

use symphonia::core::errors::{
    Error as SymphoniaError, Result as SymphoniaResult, unsupported_error,
};
use symphonia::core::formats::{Cue, FormatReader, Packet, SeekMode, SeekTo, SeekedTo, Track};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::Metadata;

use super::loop_cache::LoopHotCache;
use super::seek_anchors::{SeekAnchor, SeekAnchorTable};
use super::tests::{SYNTHETIC_ADTS_AAC_MONO, build_programmatic_flac};
use super::*;

struct OvershootOnceReader {
    inner: Box<dyn FormatReader>,
    overshoot_remaining: usize,
    overshoot_frames: u64,
}

impl FormatReader for OvershootOnceReader {
    fn try_new(
        _source: MediaSourceStream,
        _options: &symphonia::core::formats::FormatOptions,
    ) -> SymphoniaResult<Self> {
        unsupported_error("test wrapper cannot be constructed via try_new")
    }

    fn cues(&self) -> &[Cue] {
        self.inner.cues()
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.inner.metadata()
    }

    fn seek(&mut self, mode: SeekMode, to: SeekTo) -> SymphoniaResult<SeekedTo> {
        if self.overshoot_remaining > 0 {
            self.overshoot_remaining -= 1;
            let bumped = match to {
                SeekTo::TimeStamp { ts, track_id } => SeekTo::TimeStamp {
                    ts: ts.saturating_add(self.overshoot_frames),
                    track_id,
                },
                other => other,
            };
            return self.inner.seek(mode, bumped);
        }
        self.inner.seek(mode, to)
    }

    fn tracks(&self) -> &[Track] {
        self.inner.tracks()
    }

    fn next_packet(&mut self) -> SymphoniaResult<Packet> {
        self.inner.next_packet()
    }

    fn into_inner(self: Box<Self>) -> MediaSourceStream {
        self.inner.into_inner()
    }
}

struct UnseekableReader {
    inner: Box<dyn FormatReader>,
}

impl FormatReader for UnseekableReader {
    fn try_new(
        _source: MediaSourceStream,
        _options: &symphonia::core::formats::FormatOptions,
    ) -> SymphoniaResult<Self> {
        unsupported_error("test wrapper cannot be constructed via try_new")
    }

    fn cues(&self) -> &[Cue] {
        self.inner.cues()
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.inner.metadata()
    }

    fn seek(&mut self, _mode: SeekMode, _to: SeekTo) -> SymphoniaResult<SeekedTo> {
        Err(SymphoniaError::Unsupported(
            "simulated unseekable container",
        ))
    }

    fn tracks(&self) -> &[Track] {
        self.inner.tracks()
    }

    fn next_packet(&mut self) -> SymphoniaResult<Packet> {
        self.inner.next_packet()
    }

    fn into_inner(self: Box<Self>) -> MediaSourceStream {
        self.inner.into_inner()
    }
}

fn build_wav_with_smpl(sample_rate: u32, frames: usize, loop_start: u32, loop_end: u32) -> Vec<u8> {
    let mut data = Vec::with_capacity(frames * 4);
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let l = ((2.0 * std::f32::consts::PI * 330.0 * t).sin() * 20_000.0).round() as i16;
        let r = ((2.0 * std::f32::consts::PI * 495.0 * t).cos() * 18_000.0).round() as i16;
        data.extend_from_slice(&l.to_le_bytes());
        data.extend_from_slice(&r.to_le_bytes());
    }
    let mut chunks = Vec::new();
    chunks.extend_from_slice(b"fmt ");
    chunks.extend_from_slice(&16u32.to_le_bytes());
    chunks.extend_from_slice(&1u16.to_le_bytes());
    chunks.extend_from_slice(&2u16.to_le_bytes());
    chunks.extend_from_slice(&sample_rate.to_le_bytes());
    chunks.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    chunks.extend_from_slice(&4u16.to_le_bytes());
    chunks.extend_from_slice(&16u16.to_le_bytes());
    chunks.extend_from_slice(b"data");
    chunks.extend_from_slice(&(data.len() as u32).to_le_bytes());
    chunks.extend_from_slice(&data);

    let mut smpl = [0u8; 60];
    smpl[28..32].copy_from_slice(&1u32.to_le_bytes());
    smpl[44..48].copy_from_slice(&loop_start.to_le_bytes());
    smpl[48..52].copy_from_slice(&loop_end.to_le_bytes());
    chunks.extend_from_slice(b"smpl");
    chunks.extend_from_slice(&(smpl.len() as u32).to_le_bytes());
    chunks.extend_from_slice(&smpl);

    let mut out = Vec::with_capacity(12 + chunks.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(&chunks);
    out
}

#[test]
fn loop_hot_cache_bounds_memory_captures_contiguously_and_preserves_on_tighten() {
    let mut cache = LoopHotCache::default();
    assert_eq!(cache.filled_frames(), 0);
    assert_eq!(cache.allocated_bytes(), 0);
    assert!(!cache.contains_frame(0));

    cache.configure(1000, None, None);
    let anchor = SeekAnchor {
        packet_ts: 900,
        exact_pcm_frame: 900,
        raw_cursor: 900,
    };
    cache.maybe_record_start_anchor(900, 1500, anchor);
    assert_eq!(cache.start_anchor(), Some(anchor));

    // Non-overlapping window is ignored.
    let early = vec![0.1f32; 500 * 2];
    cache.capture_from_window(0, &early);
    assert_eq!(cache.filled_frames(), 0);
    assert_eq!(cache.allocated_bytes(), 0);

    // Feed 5,000 sequential frames across chunked windows starting at 900.
    let mut cursor = 900u64;
    while cursor < 6000 {
        let mut chunk = Vec::with_capacity(512 * 2);
        for i in 0..512u64 {
            let f = (cursor + i) as f32;
            chunk.push(f);
            chunk.push(-f);
        }
        cache.capture_from_window(cursor, &chunk);
        cursor += 512;
    }

    assert_eq!(cache.filled_frames(), LOOP_HOT_CACHE_FRAMES);
    assert!(
        cache.allocated_bytes() <= 32 * 1024,
        "hot cache exceeded 32 KiB: {} bytes",
        cache.allocated_bytes()
    );
    assert_eq!(cache.get_frame(1000), Some([1000.0, -1000.0]));
    assert_eq!(cache.get_frame(5095), Some([5095.0, -5095.0]));
    assert_eq!(cache.get_frame(5096), None);
    assert_eq!(cache.resume_frame_after_cache(), Some(5096));

    // Tightening loop_end with unchanged loop_start preserves samples and anchor.
    cache.configure(1000, Some(10_000), None);
    assert_eq!(cache.filled_frames(), LOOP_HOT_CACHE_FRAMES);
    assert_eq!(cache.start_anchor(), Some(anchor));
    assert_eq!(cache.resume_frame_after_cache(), Some(5096));

    // Clamping total_frames inside the hot zone marks the full loop cached (no resume seek needed).
    cache.clamp_total_frames(3000);
    assert_eq!(cache.filled_frames(), 2000);
    assert_eq!(cache.resume_frame_after_cache(), None);
    assert_eq!(cache.get_frame(2999), Some([2999.0, -2999.0]));
    assert_eq!(cache.get_frame(3000), None);

    // Changing loop_start resets old samples; clear() releases allocation.
    cache.configure(2000, Some(8000), None);
    assert_eq!(cache.filled_frames(), 0);
    assert_eq!(cache.start_anchor(), None);
    cache.clear();
    assert_eq!(cache.allocated_bytes(), 0);
}

#[test]
fn seek_anchor_table_enforces_256_cap_doubles_stride_and_binary_searches() {
    let mut table = SeekAnchorTable::new();
    assert_eq!(table.stride(), DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES);
    assert_eq!(table.len(), 0);

    // Feed 1,200 sequential checkpoints at initial default stride: must double stride & thin.
    for i in 0..1_200u64 {
        let frame = i * DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES;
        let ts = frame / 44 + i; // simulate non-sample timebase
        let _ = table.maybe_record(ts, frame, frame);
        assert!(
            table.len() <= MAX_SEEK_ANCHORS,
            "anchor table exceeded cap {} at step {i}: len={}",
            MAX_SEEK_ANCHORS,
            table.len()
        );
    }
    assert!(
        table.stride() > DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES,
        "expected stride doubling after >256 anchors, stride={}",
        table.stride()
    );
    assert!(table.len() >= MAX_SEEK_ANCHORS / 2);

    // Verify duplicate/non-increasing packet_ts is rejected.
    let mut small = SeekAnchorTable::with_config(100, 8);
    assert!(small.maybe_record(10, 0, 0));
    assert!(!small.maybe_record(10, 100, 100)); // non-increasing packet_ts
    assert!(!small.maybe_record(20, 50, 50)); // below stride
    assert!(small.maybe_record(20, 100, 100));
    for i in 2..40u64 {
        let _ = small.maybe_record(10 + i * 10, i * 100, i * 100);
        assert!(small.len() <= 8);
    }
    assert_eq!(small.stride(), 800);

    // Binary search nearest anchor <= max_frame and exact packet_ts lookup.
    let a0 = small.find_nearest_before(0).unwrap();
    assert_eq!(a0.exact_pcm_frame, 0);
    assert_eq!(a0.packet_ts, 10);
    let mid = small.find_nearest_before(2_500).unwrap();
    assert!(mid.exact_pcm_frame <= 2_500);
    assert!(2_500 - mid.exact_pcm_frame < small.stride());
    assert_eq!(small.find_by_packet_ts(mid.packet_ts), Some(mid));
    assert_eq!(small.find_by_packet_ts(999_999), None);
}

#[test]
fn sparse_anchor_table_recovers_non_matching_timebase_overshoot_and_unseekable_fallback() {
    // 300,000-frame multi-block FLAC stream (> 2x DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES = 131_072).
    let flac = build_programmatic_flac(22_050, 2, 300_000, 1024, &[]);
    let clip = decode_audio(&flac).unwrap();
    let encoded: Arc<[u8]> = Arc::from(flac.as_slice());

    let mut stream = AudioStream::open(
        Arc::clone(&encoded),
        Some("flac"),
        AudioDecodeLimits::default(),
    )
    .unwrap();
    // Sequentially scan across two full anchor strides so checkpoints at 0, ~131k, ~262k populate.
    let mut cursor = 0u64;
    while cursor < 295_000 {
        let _ = stream.ensure_frame(cursor).unwrap().unwrap();
        stream.discard_before(cursor);
        cursor += 4096;
    }
    assert!(
        stream.seek_anchor_count() >= 3,
        "expected >= 3 sparse anchors over 295k frames, got {}",
        stream.seek_anchor_count()
    );
    assert_eq!(
        stream.seek_anchor_stride(),
        DEFAULT_SEEK_ANCHOR_STRIDE_FRAMES
    );

    // (a) Non-matching timebase (`!ts_matches_frames`): uses anchor near 262,144 instead of frame 0.
    stream.ts_matches_frames = false;
    let before_non_match = stream.stats();
    stream.seek_to_frame(280_000).unwrap();
    let after_non_match = stream.stats();
    assert_eq!(
        after_non_match.anchor_seeks - before_non_match.anchor_seeks,
        1
    );
    assert_eq!(after_non_match.linear_fallback_seeks, 0);
    let frames_used = after_non_match.frames_decoded - before_non_match.frames_decoded;
    assert!(
        frames_used < 35_000,
        "expected bounded local anchor catch-up (< 35k frames), decoded {frames_used}"
    );
    for off in 0..256u64 {
        let f = 280_000 + off;
        let got = stream.ensure_frame(f).unwrap().unwrap();
        let exp = [
            clip.samples[f as usize * 2],
            clip.samples[f as usize * 2 + 1],
        ];
        assert!((got[0] - exp[0]).abs() < 1e-6);
        assert!((got[1] - exp[1]).abs() < 1e-6);
    }

    // (b) Container seek overshoot (`raw_start > target_frame`): recovers via sparse anchor table.
    stream.ts_matches_frames = true;
    let prev_format = std::mem::replace(
        &mut stream.format,
        Box::new(OvershootOnceReader {
            inner: decode::probe_byte_source(
                Arc::clone(&stream.source),
                Some("flac"),
                Some(AudioFormat::Flac),
            )
            .unwrap()
            .format,
            overshoot_remaining: 1,
            overshoot_frames: 12_000,
        }),
    );
    drop(prev_format);
    let before_overshoot = stream.stats();
    stream.seek_to_frame(275_000).unwrap();
    let after_overshoot = stream.stats();
    assert_eq!(
        after_overshoot.anchor_seeks - before_overshoot.anchor_seeks,
        1
    );
    assert_eq!(after_overshoot.linear_fallback_seeks, 0);
    let overshoot_frames = after_overshoot.frames_decoded - before_overshoot.frames_decoded;
    assert!(
        overshoot_frames < 35_000,
        "overshoot recovery should stay local (< 35k frames), decoded {overshoot_frames}"
    );
    for off in 0..256u64 {
        let f = 275_000 + off;
        let got = stream.ensure_frame(f).unwrap().unwrap();
        let exp = [
            clip.samples[f as usize * 2],
            clip.samples[f as usize * 2 + 1],
        ];
        assert!((got[0] - exp[0]).abs() < 1e-6);
        assert!((got[1] - exp[1]).abs() < 1e-6);
    }

    // (c) Underlying container supports zero random packet seeking -> linear fallback only here.
    stream.format = Box::new(UnseekableReader {
        inner: decode::probe_byte_source(
            Arc::clone(&stream.source),
            Some("flac"),
            Some(AudioFormat::Flac),
        )
        .unwrap()
        .format,
    });
    let before_unseekable = stream.stats();
    stream.seek_to_frame(50_000).unwrap();
    let after_unseekable = stream.stats();
    assert_eq!(
        after_unseekable.linear_fallback_seeks - before_unseekable.linear_fallback_seeks,
        1
    );
    for off in 0..128u64 {
        let f = 50_000 + off;
        let got = stream.ensure_frame(f).unwrap().unwrap();
        let exp = [
            clip.samples[f as usize * 2],
            clip.samples[f as usize * 2 + 1],
        ];
        assert!((got[0] - exp[0]).abs() < 1e-6);
        assert!((got[1] - exp[1]).abs() < 1e-6);
    }
}

#[test]
fn wav_smpl_tags_auto_configure_hot_cache_within_32kib_and_wrap_with_zero_spike() {
    let wav = build_wav_with_smpl(44_100, 60_000, 10_000, 49_999);
    let clip = decode_audio(&wav).unwrap();
    let mut stream = AudioStream::open(
        Arc::from(wav.as_slice()),
        Some("wav"),
        AudioDecodeLimits::default(),
    )
    .unwrap();
    assert_eq!(stream.loop_start_frames(), Some(10_000));
    assert_eq!(stream.loop_length_frames(), Some(40_000));

    // First sequential pass opportunistically populates [10_000, 14_096) at zero extra decode cost.
    for f in (0..50_000u64).step_by(256) {
        let _ = stream.ensure_frame(f).unwrap().unwrap();
        stream.discard_before(f);
    }
    assert_eq!(stream.loop_hot_cache_frames(), LOOP_HOT_CACHE_FRAMES);
    assert!(stream.loop_hot_cache_bytes() <= 32 * 1024);

    // Wrapping back to loop_start (10_000) incurs zero synchronous seek/decode spike.
    let before_wrap = stream.stats();
    stream.seek_to_frame(10_000).unwrap();
    let after_wrap = stream.stats();
    assert_eq!(after_wrap.packets_decoded, before_wrap.packets_decoded);
    assert_eq!(after_wrap.container_seeks, before_wrap.container_seeks);

    // Serving [10_000, 14_096) hits hot cache while stepping pending seek incrementally.
    for f in 10_000..14_096u64 {
        let got = stream.ensure_frame(f).unwrap().unwrap();
        let exp = [
            clip.samples[f as usize * 2],
            clip.samples[f as usize * 2 + 1],
        ];
        assert!((got[0] - exp[0]).abs() < 1e-6);
        assert!((got[1] - exp[1]).abs() < 1e-6);
        if (f - 10_000) % 128 == 127 {
            stream.step_pending_loop_seek(1).unwrap();
        }
    }
    let after_hot = stream.stats();
    assert_eq!(
        after_hot.hot_cache_hits - before_wrap.hot_cache_hits,
        LOOP_HOT_CACHE_FRAMES as u64
    );

    // Handoff at 14_096 is already primed with zero extra packet decode stall.
    let before_handoff = stream.stats();
    let handoff = stream.ensure_frame(14_096).unwrap().unwrap();
    let after_handoff = stream.stats();
    assert_eq!(
        after_handoff.packets_decoded,
        before_handoff.packets_decoded
    );
    let exp = [clip.samples[14_096 * 2], clip.samples[14_096 * 2 + 1]];
    assert!((handoff[0] - exp[0]).abs() < 1e-6);
    assert!((handoff[1] - exp[1]).abs() < 1e-6);
}

#[test]
fn raw_adts_unseekable_loop_uses_hot_cache_and_falls_back_linearly_cleanly() {
    let encoded: Arc<[u8]> = Arc::from(SYNTHETIC_ADTS_AAC_MONO);
    let clip = Arc::new(decode_audio(SYNTHETIC_ADTS_AAC_MONO).unwrap());
    let total = clip.frame_count();
    let params = crate::mixer::PlayParams::bgm();

    let mut clip_mixer = crate::mixer::SoftwareMixer::new(clip.sample_rate).unwrap();
    let mut stream_mixer = crate::mixer::SoftwareMixer::new(clip.sample_rate).unwrap();
    clip_mixer.play(Arc::clone(&clip), params).unwrap();
    let stream = AudioStream::open(
        Arc::clone(&encoded),
        Some("aac"),
        AudioDecodeLimits::default(),
    )
    .unwrap();
    let voice_id = stream_mixer.play_stream(stream, params).unwrap();

    // Render 3 full loop wraps in 128-frame AudioWorklet chunks.
    let target_frames = total * 3 + 512;
    let mut c_buf = [0.0f32; 256];
    let mut s_buf = [0.0f32; 256];
    let mut rendered = 0usize;
    while rendered < target_frames {
        let n = (target_frames - rendered).min(128);
        clip_mixer.render_interleaved_f32(&mut c_buf[..n * 2]);
        stream_mixer.render_interleaved_f32(&mut s_buf[..n * 2]);
        for i in 0..n * 2 {
            assert!(
                (c_buf[i] - s_buf[i]).abs() <= 1e-4,
                "ADTS mismatch at frame {}",
                rendered + i / 2
            );
        }
        rendered += n;
    }

    let stats = stream_mixer.voice_stream_stats(voice_id).unwrap();
    assert!(
        stats.hot_cache_hits >= (LOOP_HOT_CACHE_FRAMES as u64) * 2,
        "expected hot cache hits across wraps, got {stats:?}"
    );
}
