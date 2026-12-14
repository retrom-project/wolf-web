use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

fn pattern_byte(offset: u64) -> u8 {
    ((offset.wrapping_mul(31).wrapping_add(17)) & 0xFF) as u8
}

fn make_virtual_reader(total_len: u64, calls: Arc<AtomicU64>) -> impl SyncRangeReader {
    FnRangeReader(move |offset: u64, out: &mut [u8]| {
        calls.fetch_add(1, Ordering::Relaxed);
        if offset >= total_len {
            return Ok(0);
        }
        let n = out.len().min((total_len - offset) as usize);
        for (i, slot) in out[..n].iter_mut().enumerate() {
            *slot = pattern_byte(offset + i as u64);
        }
        Ok(n)
    })
}

#[test]
fn large_virtual_archive_reads_only_touched_blocks_and_hits_cache() {
    // Simulate a 512 MiB .wolf archive with zero full-file allocation!
    let virtual_len: u64 = 512 * 1024 * 1024;
    let calls = Arc::new(AtomicU64::new(0));
    let src = SabRandomAccessSource::new(
        virtual_len,
        make_virtual_reader(virtual_len, Arc::clone(&calls)),
    );

    let mut header = [0u8; 64];
    src.read_exact_at(0, &mut header).unwrap();
    for (i, &b) in header.iter().enumerate() {
        assert_eq!(b, pattern_byte(i as u64));
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Repeat read inside block 0 hits cache with 0 backend calls.
    let mut header2 = [0u8; 32];
    src.read_exact_at(16, &mut header2).unwrap();
    assert_eq!(&header2, &header[16..48]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Cross-block read spanning the boundary between blocks 100 and 101.
    let cross_off = 101 * DEFAULT_BLOCK_SIZE as u64 - 128;
    let mut cross = [0u8; 256];
    src.read_exact_at(cross_off, &mut cross).unwrap();
    for (i, &b) in cross.iter().enumerate() {
        assert_eq!(b, pattern_byte(cross_off + i as u64));
    }
    assert_eq!(calls.load(Ordering::Relaxed), 3);

    let stats = src.cache().stats();
    assert_eq!(stats.blocks, 3);
    assert_eq!(stats.bytes, 3 * DEFAULT_BLOCK_SIZE);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 3);
    assert_eq!(stats.backend_bytes_read, 3 * DEFAULT_BLOCK_SIZE as u64);
}

#[test]
fn lru_eviction_respects_budget_and_large_reads_bypass_cache() {
    let block = 4096;
    let budget = block * 2; // 2 blocks max
    let cache = Arc::new(SharedBlockCache::new(block, budget));
    let calls = Arc::new(AtomicU64::new(0));
    let reader: Arc<dyn SyncRangeReader> =
        Arc::new(make_virtual_reader(1024 * 1024, Arc::clone(&calls)));
    let src = SabRandomAccessSource::with_shared_cache(7, 1024 * 1024, reader, Arc::clone(&cache));

    let mut buf = [0u8; 16];
    // Touch block 0, block 1, refresh block 0, then touch block 2 -> block 1 evicted.
    src.read_exact_at(0, &mut buf).unwrap();
    src.read_exact_at(block as u64, &mut buf).unwrap();
    src.read_exact_at(0, &mut buf).unwrap();
    src.read_exact_at((block * 2) as u64, &mut buf).unwrap();

    let stats = cache.stats();
    assert_eq!(stats.blocks, 2);
    assert_eq!(stats.bytes, budget);
    assert_eq!(stats.evictions, 1);

    // Block 0 is still hot (hit); large 3-block streaming read bypasses cache without evicting block 0.
    let mut big = vec![0u8; block * 3];
    src.read_exact_at((block * 10) as u64, &mut big).unwrap();
    for (i, &b) in big.iter().enumerate() {
        assert_eq!(b, pattern_byte((block * 10 + i) as u64));
    }
    assert_eq!(cache.stats().bypass_reads, 1);
    assert_eq!(cache.stats().evictions, 1);

    let calls_before = calls.load(Ordering::Relaxed);
    src.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(
        calls.load(Ordering::Relaxed),
        calls_before,
        "hot block 0 should still be cached"
    );
}

#[test]
fn eof_clamping_and_partial_last_block_work() {
    let total = 5000u64; // smaller than 64 KiB
    let calls = Arc::new(AtomicU64::new(0));
    let src = SabRandomAccessSource::new(total, make_virtual_reader(total, calls));

    let mut buf = [0u8; 64];
    let n = src.read_at(4990, &mut buf).unwrap();
    assert_eq!(n, 10);
    for (i, &b) in buf[..10].iter().enumerate() {
        assert_eq!(b, pattern_byte(4990 + i as u64));
    }
    assert_eq!(src.read_at(5000, &mut buf).unwrap(), 0);
}
