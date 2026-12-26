use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use wolf_core::host::AssetHost;
use wolf_vfs::{RandomAccessSource, Result as VfsResult};

use super::WebHostBridge;
use super::video::{
    MAX_VIDEO_CHUNK_BYTES, OGV_HEADER_PROBE_BYTES, OGV_STREAMING_THRESHOLD_BYTES, is_ogv_path,
};

/// Virtual random-access source that synthesizes a large Ogg Theora file on the fly and counts
/// exact bytes read so tests can assert zero full-file materialization.
struct CountingVirtualOgvSource {
    prefix: Vec<u8>,
    total_len: u64,
    bytes_read: Arc<AtomicU64>,
}

impl RandomAccessSource for CountingVirtualOgvSource {
    fn len(&self) -> u64 {
        self.total_len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        if offset >= self.total_len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (self.total_len - offset).min(buf.len() as u64) as usize;
        for (i, slot) in buf[..avail].iter_mut().enumerate() {
            let pos = offset + i as u64;
            *slot = if (pos as usize) < self.prefix.len() {
                self.prefix[pos as usize]
            } else {
                (pos.wrapping_mul(31) ^ (pos >> 8)) as u8
            };
        }
        self.bytes_read.fetch_add(avail as u64, Ordering::Relaxed);
        Ok(avail)
    }
}

/// Minimal valid Ogg Theora BOS page advertising 640x480 dimensions for `probe_video_dimensions`.
fn minimal_theora_bos_page(width: u32, height: u32) -> Vec<u8> {
    let mut body = vec![0u8; 42];
    body[0] = 0x80;
    body[1..7].copy_from_slice(b"theora");
    body[7] = 3; // vmaj
    body[8] = 2; // vmin
    body[9] = 1; // vrev
    let fmbw = (width.div_ceil(16)) as u16;
    let fmbh = (height.div_ceil(16)) as u16;
    body[10..12].copy_from_slice(&fmbw.to_be_bytes());
    body[12..14].copy_from_slice(&fmbh.to_be_bytes());
    // 24-bit pic_width, 24-bit pic_height
    body[14] = ((width >> 16) & 0xFF) as u8;
    body[15] = ((width >> 8) & 0xFF) as u8;
    body[16] = (width & 0xFF) as u8;
    body[17] = ((height >> 16) & 0xFF) as u8;
    body[18] = ((height >> 8) & 0xFF) as u8;
    body[19] = (height & 0xFF) as u8;

    let mut page = Vec::with_capacity(28 + body.len());
    page.extend_from_slice(b"OggS");
    page.push(0); // version
    page.push(0x02); // BOS
    page.extend_from_slice(&0i64.to_le_bytes());
    page.extend_from_slice(&1u32.to_le_bytes());
    page.extend_from_slice(&0u32.to_le_bytes());
    page.extend_from_slice(&0u32.to_le_bytes());
    page.push(1); // 1 segment
    page.push(body.len() as u8);
    page.extend_from_slice(&body);
    page
}

#[test]
fn ogv_video_stream_reads_ranged_chunks_and_probes_dims_without_materializing_large_file() {
    assert_eq!(OGV_STREAMING_THRESHOLD_BYTES, 2 * 1024 * 1024);
    assert!(is_ogv_path("Video/intro_loop.OGV"));
    assert!(!is_ogv_path("Video/intro.webm"));

    let total_len: u64 = 128 * 1024 * 1024; // 128 MiB virtual .ogv
    let bytes_read = Arc::new(AtomicU64::new(0));
    let prefix = minimal_theora_bos_page(640, 480);
    let src: Arc<dyn RandomAccessSource> = Arc::new(CountingVirtualOgvSource {
        prefix: prefix.clone(),
        total_len,
        bytes_read: Arc::clone(&bytes_read),
    });

    let mut bridge = WebHostBridge::new("video-stream-test", 48_000).expect("bridge");
    bridge
        .mount_sources(vec![("Data/Video/huge_128mb.ogv".to_owned(), src)], &[])
        .expect("mount");

    // 1. Probing video dimensions must read ONLY <= 64 KiB (never materialize the 128 MiB file!).
    let dims = bridge
        .video_dimensions("Video/huge_128mb.ogv")
        .expect("probe dims");
    assert_eq!(dims, Some([640, 480]));
    assert!(
        bytes_read.load(Ordering::Relaxed) <= OGV_HEADER_PROBE_BYTES as u64 + 64,
        "dimension probe read {} bytes (expected <= {})",
        bytes_read.load(Ordering::Relaxed),
        OGV_HEADER_PROBE_BYTES + 64
    );

    // 2. Opening streaming source only inspects tiny WOLFX magic header (<= 64 B) and reports exact 128 MiB length.
    let before_open = bytes_read.load(Ordering::Relaxed);
    let opened_len = bridge
        .open_video_stream(7, "Video/huge_128mb.ogv")
        .expect("open video stream");
    assert_eq!(opened_len, total_len);
    assert!(
        bytes_read.load(Ordering::Relaxed) <= before_open + 64,
        "open_video_stream read {} extra bytes",
        bytes_read.load(Ordering::Relaxed) - before_open
    );
    assert_eq!(bridge.video_streams.len(), 1);

    // 3. Ranged chunk reads at arbitrary offsets (start, mid-file, near-EOF, past-EOF) work and
    //    clamp oversized requests to MAX_VIDEO_CHUNK_BYTES.
    let head = bridge
        .read_video_chunk(7, 0, 128 * 1024)
        .expect("read head");
    assert_eq!(head.len(), 128 * 1024);
    assert_eq!(&head[..prefix.len()], prefix.as_slice());

    let mid_offset = 64 * 1024 * 1024 + 513;
    let mid = bridge
        .read_video_chunk(7, mid_offset, 4096)
        .expect("read mid");
    assert_eq!(mid.len(), 4096);
    assert_eq!(
        mid[0],
        (mid_offset.wrapping_mul(31) ^ (mid_offset >> 8)) as u8
    );

    let clamped = bridge
        .read_video_chunk(7, 0, MAX_VIDEO_CHUNK_BYTES * 4)
        .expect("clamped read");
    assert_eq!(clamped.len(), MAX_VIDEO_CHUNK_BYTES);

    let tail = bridge
        .read_video_chunk(7, total_len - 100, 4096)
        .expect("tail read");
    assert_eq!(tail.len(), 100);

    let eof = bridge
        .read_video_chunk(7, total_len, 4096)
        .expect("eof read");
    assert!(eof.is_empty());

    // Total bytes ever read across the entire 128 MiB file remain tiny (~1.2 MiB << 128 MiB).
    assert!(bytes_read.load(Ordering::Relaxed) < 2 * 1024 * 1024);

    // 4. Closing removes the stream handle cleanly.
    bridge.close_video_stream(7);
    assert_eq!(bridge.video_streams.len(), 0);
    assert!(bridge.read_video_chunk(7, 0, 64).is_err());
}
