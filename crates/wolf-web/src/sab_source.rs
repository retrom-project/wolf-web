//! On-demand [`wolf_vfs::RandomAccessSource`] backed by a synchronous host read callback
//! (`SharedArrayBuffer` + `Atomics.wait` in Web Workers) with a bounded 16 MiB 64 KiB block LRU cache.
//!
//! Large multi-hundred-MB `.wolf` archives are never materialized wholesale in memory:
//! archive headers/directories and scattered small reads hit the shared 16 MiB 64 KiB block cache,
//! while large sequential reads (`>= 2` blocks) stream directly without evicting hot directory blocks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use wolf_vfs::{RandomAccessSource, Result as VfsResult, VfsError};

/// Default cache block size (`64 KiB`).
pub const DEFAULT_BLOCK_SIZE: usize = 64 * 1024;
/// Default aggregate block cache budget (`16 MiB` = 256 blocks of 64 KiB).
pub const DEFAULT_CACHE_BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Maximum bytes requested in a single synchronous backend range read (`1 MiB`).
pub const MAX_SYNC_READ_CHUNK: usize = 1024 * 1024;
/// Multi-block reads at or above this multiplier of `block_size` stream directly without evicting cache.
pub const LARGE_READ_BYPASS_MULTIPLIER: usize = 2;

/// Synchronous random-access range reader supplied by the host environment.
///
/// On `wasm32`, this wraps the dedicated Worker's `SharedArrayBuffer` + `Atomics.wait`
/// bridge (`globalThis.wolfReadAt`) or Retrom's direct sync-group reader. On native
/// targets, tests can inject any in-memory or mock callback via [`FnRangeReader`].
pub trait SyncRangeReader: Send + Sync {
    /// Synchronously read up to `out.len()` bytes starting at `offset` into `out`,
    /// returning the number of bytes read (`0` at EOF).
    fn read_range(&self, offset: u64, out: &mut [u8]) -> VfsResult<usize>;
}

/// Closure adapter implementing [`SyncRangeReader`] for native unit tests and custom hosts.
pub struct FnRangeReader<F>(pub F);

impl<F> SyncRangeReader for FnRangeReader<F>
where
    F: Fn(u64, &mut [u8]) -> VfsResult<usize> + Send + Sync,
{
    fn read_range(&self, offset: u64, out: &mut [u8]) -> VfsResult<usize> {
        (self.0)(offset, out)
    }
}

/// Runtime telemetry for [`SharedBlockCache`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockCacheStats {
    /// Number of 64 KiB blocks currently resident in the cache.
    pub blocks: usize,
    /// Total cached bytes currently held across all files.
    pub bytes: usize,
    /// Cumulative block cache hits.
    pub hits: u64,
    /// Cumulative block cache misses.
    pub misses: u64,
    /// Cumulative LRU block evictions.
    pub evictions: u64,
    /// Cumulative large streaming reads that bypassed the block cache.
    pub bypass_reads: u64,
    /// Cumulative bytes actually requested from the underlying synchronous host reader.
    pub backend_bytes_read: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BlockKey {
    file_id: u32,
    block_index: u64,
}

struct LruBlockNode {
    key: BlockKey,
    data: Arc<[u8]>,
    prev: Option<usize>,
    next: Option<usize>,
}

struct BlockLruInner {
    max_bytes: usize,
    map: HashMap<BlockKey, usize>,
    nodes: Vec<Option<LruBlockNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    bypass_reads: u64,
    backend_bytes_read: u64,
}

impl BlockLruInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            bypass_reads: 0,
            backend_bytes_read: 0,
        }
    }

    fn get(&mut self, key: BlockKey) -> Option<Arc<[u8]>> {
        let Some(&idx) = self.map.get(&key) else {
            self.misses += 1;
            return None;
        };
        self.hits += 1;
        self.move_to_front(idx);
        self.nodes[idx].as_ref().map(|n| Arc::clone(&n.data))
    }

    fn insert(&mut self, key: BlockKey, data: Arc<[u8]>) {
        let len = data.len();
        if len == 0 || len > self.max_bytes {
            return;
        }
        if let Some(&idx) = self.map.get(&key) {
            if let Some(node) = self.nodes[idx].as_mut() {
                self.bytes = self.bytes.saturating_sub(node.data.len());
                node.data = data;
                self.bytes += len;
            }
            self.move_to_front(idx);
            self.evict_until_fits(0);
            return;
        }

        self.evict_until_fits(len);

        let idx = if let Some(slot) = self.free.pop() {
            slot
        } else {
            self.nodes.push(None);
            self.nodes.len() - 1
        };

        let old_head = self.head;
        self.nodes[idx] = Some(LruBlockNode {
            key,
            data,
            prev: None,
            next: old_head,
        });
        if let Some(h) = old_head
            && let Some(head_node) = self.nodes[h].as_mut()
        {
            head_node.prev = Some(idx);
        }
        self.head = Some(idx);
        if self.tail.is_none() {
            self.tail = Some(idx);
        }
        self.map.insert(key, idx);
        self.bytes += len;
    }

    fn evict_until_fits(&mut self, incoming_bytes: usize) {
        while self.bytes + incoming_bytes > self.max_bytes && self.tail.is_some() {
            self.evict_lru();
        }
    }

    fn evict_lru(&mut self) {
        let Some(tail_idx) = self.tail else {
            return;
        };
        let Some(node) = self.nodes[tail_idx].take() else {
            return;
        };
        self.tail = node.prev;
        if let Some(prev_idx) = node.prev {
            if let Some(prev_node) = self.nodes[prev_idx].as_mut() {
                prev_node.next = None;
            }
        } else {
            self.head = None;
        }
        self.map.remove(&node.key);
        self.bytes = self.bytes.saturating_sub(node.data.len());
        self.free.push(tail_idx);
        self.evictions += 1;
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        let (prev, next) = match self.nodes[idx].as_ref() {
            Some(node) => (node.prev, node.next),
            None => return,
        };
        if let Some(p) = prev
            && let Some(prev_node) = self.nodes[p].as_mut()
        {
            prev_node.next = next;
        }
        if let Some(n) = next
            && let Some(next_node) = self.nodes[n].as_mut()
        {
            next_node.prev = prev;
        }
        if self.tail == Some(idx) {
            self.tail = prev;
        }
        let old_head = self.head;
        if let Some(h) = old_head
            && let Some(head_node) = self.nodes[h].as_mut()
        {
            head_node.prev = Some(idx);
        }
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        self.head = Some(idx);
        if self.tail.is_none() {
            self.tail = Some(idx);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        self.bytes = 0;
    }

    fn stats(&self) -> BlockCacheStats {
        BlockCacheStats {
            blocks: self.map.len(),
            bytes: self.bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            bypass_reads: self.bypass_reads,
            backend_bytes_read: self.backend_bytes_read,
        }
    }
}

/// Shared bounded LRU block cache reused across all mounted [`SabRandomAccessSource`] files
/// so multi-archive split games remain strictly within a single aggregate memory budget
/// (default `16 MiB` of `64 KiB` blocks).
pub struct SharedBlockCache {
    block_size: usize,
    max_bytes: usize,
    inner: Mutex<BlockLruInner>,
}

impl Default for SharedBlockCache {
    fn default() -> Self {
        Self::new(DEFAULT_BLOCK_SIZE, DEFAULT_CACHE_BUDGET_BYTES)
    }
}

impl SharedBlockCache {
    /// Create a shared block cache with explicit `block_size` (min `4096`) and `max_bytes` cap.
    pub fn new(block_size: usize, max_bytes: usize) -> Self {
        let block_size = block_size.max(4096);
        Self {
            block_size,
            max_bytes,
            inner: Mutex::new(BlockLruInner::new(max_bytes)),
        }
    }

    /// Block granularity in bytes (default `64 KiB`).
    #[inline]
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// Aggregate byte budget across all cached blocks (default `16 MiB`).
    #[inline]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Threshold at or above which reads bypass the block cache to protect hot metadata blocks.
    #[inline]
    pub fn bypass_threshold(&self) -> usize {
        self.block_size.saturating_mul(LARGE_READ_BYPASS_MULTIPLIER)
    }

    /// Inspect cache occupancy, hits, misses, evictions, and backend bytes read.
    pub fn stats(&self) -> BlockCacheStats {
        match self.inner.lock() {
            Ok(guard) => guard.stats(),
            Err(poisoned) => poisoned.into_inner().stats(),
        }
    }

    /// Clear all resident blocks while preserving cumulative counters.
    pub fn clear(&self) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clear();
    }

    fn get_cached(&self, key: BlockKey) -> VfsResult<Option<Arc<[u8]>>> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| VfsError::Io("SAB block cache lock poisoned".into()))?;
        Ok(guard.get(key))
    }

    fn insert_cached(&self, key: BlockKey, data: Arc<[u8]>, backend_bytes: u64) -> VfsResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| VfsError::Io("SAB block cache lock poisoned".into()))?;
        guard.backend_bytes_read = guard.backend_bytes_read.saturating_add(backend_bytes);
        guard.insert(key, data);
        Ok(())
    }

    fn record_bypass(&self, backend_bytes: u64) -> VfsResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| VfsError::Io("SAB block cache lock poisoned".into()))?;
        guard.bypass_reads = guard.bypass_reads.saturating_add(1);
        guard.backend_bytes_read = guard.backend_bytes_read.saturating_add(backend_bytes);
        Ok(())
    }
}

/// On-demand [`RandomAccessSource`] backed by a synchronous host read callback and a
/// bounded 16 MiB 64 KiB block LRU cache.
pub struct SabRandomAccessSource {
    file_id: u32,
    len: u64,
    reader: Arc<dyn SyncRangeReader>,
    cache: Arc<SharedBlockCache>,
}

impl SabRandomAccessSource {
    /// Construct a standalone [`SabRandomAccessSource`] with a dedicated 16 MiB 64 KiB block cache.
    pub fn new(len: u64, reader: impl SyncRangeReader + 'static) -> Self {
        Self::with_shared_cache(
            0,
            len,
            Arc::new(reader),
            Arc::new(SharedBlockCache::default()),
        )
    }

    /// Construct a [`SabRandomAccessSource`] sharing a single aggregate [`SharedBlockCache`]
    /// across all files in a Retrom session.
    pub fn with_shared_cache(
        file_id: u32,
        len: u64,
        reader: Arc<dyn SyncRangeReader>,
        cache: Arc<SharedBlockCache>,
    ) -> Self {
        Self {
            file_id,
            len,
            reader,
            cache,
        }
    }

    /// File identifier within the host manifest.
    #[inline]
    pub fn file_id(&self) -> u32 {
        self.file_id
    }

    /// Shared block cache backing this source.
    #[inline]
    pub fn cache(&self) -> &Arc<SharedBlockCache> {
        &self.cache
    }

    fn read_exact_from_backend(&self, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        let mut total = 0usize;
        while total < dst.len() {
            let chunk_len = (dst.len() - total).min(MAX_SYNC_READ_CHUNK);
            let n = self
                .reader
                .read_range(offset + total as u64, &mut dst[total..total + chunk_len])?;
            if n == 0 {
                break;
            }
            if n > chunk_len {
                return Err(VfsError::Io(format!(
                    "host range reader returned {n} bytes > requested {chunk_len}"
                )));
            }
            total += n;
        }
        Ok(total)
    }

    fn fetch_block(&self, block_index: u64) -> VfsResult<Arc<[u8]>> {
        let key = BlockKey {
            file_id: self.file_id,
            block_index,
        };
        if let Some(hit) = self.cache.get_cached(key)? {
            return Ok(hit);
        }

        let block_size = self.cache.block_size() as u64;
        let block_offset =
            block_index
                .checked_mul(block_size)
                .ok_or_else(|| VfsError::CorruptArchive {
                    context: "sab-cache",
                    detail: "block offset overflow".into(),
                })?;
        if block_offset >= self.len {
            return Ok(Arc::from([]));
        }
        let expected_len = (self.len - block_offset).min(block_size) as usize;
        let mut buf = vec![0u8; expected_len];
        let read = self.read_exact_from_backend(block_offset, &mut buf)?;
        if read != expected_len {
            return Err(VfsError::Io(format!(
                "short SAB block read at {block_offset}: expected {expected_len}, got {read}"
            )));
        }
        let arc: Arc<[u8]> = Arc::from(buf);
        self.cache
            .insert_cached(key, Arc::clone(&arc), read as u64)?;
        Ok(arc)
    }
}

impl RandomAccessSource for SabRandomAccessSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let avail = usize::try_from(self.len - offset).unwrap_or(usize::MAX);
        let to_read = buf.len().min(avail);

        // Large streaming reads bypass the block cache so sequential media/archive payloads
        // never evict hot DXArchive directory or header blocks.
        if to_read >= self.cache.bypass_threshold()
            || self.cache.max_bytes() < self.cache.block_size()
        {
            let read = self.read_exact_from_backend(offset, &mut buf[..to_read])?;
            self.cache.record_bypass(read as u64)?;
            return Ok(read);
        }

        let block_size = self.cache.block_size() as u64;
        let end = offset + to_read as u64;
        let start_block = offset / block_size;
        let end_block = (end - 1) / block_size;

        let mut written = 0usize;
        for block_index in start_block..=end_block {
            let block = self.fetch_block(block_index)?;
            let block_start = block_index * block_size;
            let slice_start = offset.saturating_sub(block_start) as usize;
            let slice_end = (end.saturating_sub(block_start) as usize).min(block.len());
            if slice_end > slice_start {
                let n = slice_end - slice_start;
                buf[written..written + n].copy_from_slice(&block[slice_start..slice_end]);
                written += n;
            }
        }
        Ok(written)
    }
}

/// WebAssembly synchronous host reader delegating to `globalThis.wolfReadAt(fileId, offset, out)`.
///
/// In `platform/web/wolf-worker.mjs`, `wolfReadAt` fulfills reads through Retrom's direct
/// sync-group channel when available, or via the `SharedArrayBuffer` + `Atomics.wait` slot.
#[cfg(target_arch = "wasm32")]
pub struct JsSabRangeReader {
    file_id: u32,
}

#[cfg(target_arch = "wasm32")]
impl JsSabRangeReader {
    /// Construct a reader bound to `file_id` in the Worker's manifest table.
    pub fn new(file_id: u32) -> Self {
        Self { file_id }
    }
}

#[cfg(target_arch = "wasm32")]
mod js_bridge {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(catch, js_name = wolfReadAt)]
        pub fn wolf_read_at(file_id: u32, offset: f64, out: &mut [u8]) -> Result<u32, JsValue>;
    }
}

#[cfg(target_arch = "wasm32")]
impl SyncRangeReader for JsSabRangeReader {
    fn read_range(&self, offset: u64, out: &mut [u8]) -> VfsResult<usize> {
        const MAX_SAFE_INT: u64 = (1u64 << 53) - 1;
        if offset > MAX_SAFE_INT {
            return Err(VfsError::Io(format!(
                "SAB read offset {offset} exceeds JS MAX_SAFE_INTEGER"
            )));
        }
        let read = js_bridge::wolf_read_at(self.file_id, offset as f64, out)
            .map_err(|err| VfsError::Io(format!("wolfReadAt failed: {err:?}")))?;
        Ok(read as usize)
    }
}

#[cfg(test)]
mod tests {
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
        let src =
            SabRandomAccessSource::with_shared_cache(7, 1024 * 1024, reader, Arc::clone(&cache));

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
}
