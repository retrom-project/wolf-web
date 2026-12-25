use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

struct CountingAudioSource {
    data: Vec<u8>,
    bytes_read: AtomicU64,
}

impl AudioByteSource for CountingAudioSource {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= self.data.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = (self.data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn make_large_wav_with_smpl(frames: usize, loop_start: u32, loop_end: u32) -> Vec<u8> {
    let data_bytes = frames * 2 * 2; // stereo 16-bit PCM
    let smpl_len = 60usize;
    let riff_size = (4 + 24 + 8 + data_bytes + 8 + smpl_len) as u32;
    let mut out = Vec::with_capacity(8 + riff_size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    // fmt chunk
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&44_100u32.to_le_bytes());
    out.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    // data chunk
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for i in 0..frames {
        let sample = if (i / 32) % 2 == 0 {
            10_000i16
        } else {
            -10_000i16
        };
        out.extend_from_slice(&sample.to_le_bytes());
        out.extend_from_slice(&sample.to_le_bytes());
    }
    // trailing smpl chunk
    out.extend_from_slice(b"smpl");
    out.extend_from_slice(&(smpl_len as u32).to_le_bytes());
    let mut smpl = [0u8; 60];
    smpl[28..32].copy_from_slice(&1u32.to_le_bytes()); // num_loops = 1
    smpl[44..48].copy_from_slice(&loop_start.to_le_bytes());
    smpl[48..52].copy_from_slice(&loop_end.to_le_bytes());
    out.extend_from_slice(&smpl);
    out
}

#[test]
fn streaming_audio_source_avoids_full_materialization_parses_smpl_and_reopens_cleanly() {
    // 256,000 stereo 16-bit frames = 1 MiB PCM data + trailing `smpl` loop chunk.
    let wav = make_large_wav_with_smpl(256_000, 1000, 5000);
    let total_len = wav.len() as u64;
    let spy = Arc::new(CountingAudioSource {
        data: wav.clone(),
        bytes_read: AtomicU64::new(0),
    });

    let mut stream =
        AudioStream::open_source(spy.clone(), Some("wav"), AudioDecodeLimits::default())
            .expect("open streaming wav");
    assert_eq!(stream.sample_rate(), 44_100);
    assert_eq!(stream.loop_start_frames(), Some(1000));
    assert_eq!(stream.loop_length_frames(), Some(4001));
    assert_eq!(stream.compressed_len(), wav.len());

    // Probing + first packet + trailing smpl chunk must read only a small fraction of the 1 MiB file.
    let read_at_open = spy.bytes_read.load(Ordering::Relaxed);
    assert!(
        read_at_open < total_len / 4,
        "expected bounded streaming probe, read {read_at_open} of {total_len} bytes"
    );

    // Seeking to 0 reopens via the shared Arc<dyn AudioByteSource> and returns identical frame 0.
    let f0 = stream.ensure_frame(0).unwrap().unwrap();
    stream.seek_to_frame(200_000).unwrap();
    let _ = stream.ensure_frame(200_000).unwrap().unwrap();
    stream.seek_to_frame(0).unwrap();
    let f0_again = stream.ensure_frame(0).unwrap().unwrap();
    assert_eq!(f0, f0_again);

    // Streaming duration_ms over source also avoids reading the entire WAV payload.
    let dur_spy = Arc::new(CountingAudioSource {
        data: wav,
        bytes_read: AtomicU64::new(0),
    });
    let dur_ms = audio_duration_ms_from_source(dur_spy.clone(), Some("wav")).unwrap();
    assert!((dur_ms as i64 - 5804).abs() <= 5, "dur_ms={dur_ms}");
    assert!(dur_spy.bytes_read.load(Ordering::Relaxed) < total_len / 4);
}

#[test]
fn malformed_undersized_riff_wav_streams_via_zero_copy_patch_overlay() {
    let mut wav = make_large_wav_with_smpl(64_000, 100, 2000);
    // Corrupt top-level RIFF size to be undersized (like legacy Windows WAV encoders).
    let bad_riff_size = (wav.len() as u32).saturating_sub(24);
    wav[4..8].copy_from_slice(&bad_riff_size.to_le_bytes());

    let spy = Arc::new(CountingAudioSource {
        data: wav,
        bytes_read: AtomicU64::new(0),
    });
    let mut stream =
        AudioStream::open_source(spy.clone(), Some("wav"), AudioDecodeLimits::default())
            .expect("repaired wav stream");
    let sample = stream.ensure_frame(0).unwrap().unwrap();
    assert!(sample[0].abs() > 0.1);
    assert!(
        spy.bytes_read.load(Ordering::Relaxed) < spy.len() / 2,
        "zero-copy patch overlay must not read the entire WAV file on open"
    );
}
