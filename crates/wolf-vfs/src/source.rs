use crate::error::{Result, VfsError};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bounded, random-access read-only byte source.
///
/// Desktop/CLI backends wrap OS files (`pread` / `seek+read`), while Retrom's Web Worker
/// wraps a `SharedArrayBuffer` on-demand block cache over Public Content I/O.
/// Archives never need to materialize entire multi-hundred-MB `.wolf` files in RAM.
pub trait RandomAccessSource: Send + Sync {
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads up to `buf.len()` bytes starting at `offset`, returning bytes read.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;

    /// Reads exact `buf.len()` bytes at `offset`, failing on EOF/short read.
    fn read_exact_at(&self, offset: u64, mut buf: &mut [u8]) -> Result<()> {
        let mut pos = offset;
        while !buf.is_empty() {
            let n = self.read_at(pos, buf)?;
            if n == 0 {
                return Err(VfsError::CorruptArchive {
                    context: "source",
                    detail: format!("unexpected EOF at offset {pos} (source len {})", self.len()),
                });
            }
            pos = pos
                .checked_add(n as u64)
                .ok_or_else(|| VfsError::CorruptArchive {
                    context: "source",
                    detail: "offset overflow".into(),
                })?;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    /// Allocates and reads `len` bytes at `offset`, bounded by `limit`.
    fn read_vec_at(&self, offset: u64, len: usize, limit: usize) -> Result<Vec<u8>> {
        if len > limit {
            return Err(VfsError::BudgetExceeded {
                kind: "read_vec_at",
                actual: len as u64,
                limit: limit as u64,
            });
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| VfsError::CorruptArchive {
                context: "source",
                detail: "read range overflow".into(),
            })?;
        if end > self.len() {
            return Err(VfsError::CorruptArchive {
                context: "source",
                detail: format!("read range {offset}..{end} exceeds length {}", self.len()),
            });
        }
        let mut out = vec![0u8; len];
        self.read_exact_at(offset, &mut out)?;
        Ok(out)
    }
}

/// In-memory byte source (for tests, loose small files, or preloaded buffers).
#[derive(Clone)]
pub struct MemorySource {
    bytes: Arc<[u8]>,
}

impl MemorySource {
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self {
            bytes: bytes.into(),
        }
    }
}

impl RandomAccessSource for MemorySource {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= self.bytes.len() {
            return Ok(0);
        }
        let avail = &self.bytes[start..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        Ok(n)
    }
}

/// Zero-copy bounded sub-slice of another `RandomAccessSource`.
pub struct SliceSource {
    inner: Arc<dyn RandomAccessSource>,
    offset: u64,
    len: u64,
}

impl SliceSource {
    pub fn new(inner: Arc<dyn RandomAccessSource>, offset: u64, len: u64) -> Result<Self> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| VfsError::CorruptArchive {
                context: "slice",
                detail: "slice range overflow".into(),
            })?;
        if end > inner.len() {
            return Err(VfsError::CorruptArchive {
                context: "slice",
                detail: format!("slice {offset}..{end} exceeds inner len {}", inner.len()),
            });
        }
        Ok(Self { inner, offset, len })
    }
}

impl RandomAccessSource for SliceSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let max = usize::try_from(self.len - offset).unwrap_or(usize::MAX);
        let n = buf.len().min(max);
        self.inner.read_at(self.offset + offset, &mut buf[..n])
    }
}

/// Wrapper over a [`RandomAccessSource`] that adds each completed `read_at` byte count into
/// a shared atomic counter (`Ordering::Relaxed`).
pub struct CountingReadSource {
    inner: Arc<dyn RandomAccessSource>,
    counter: Arc<AtomicU64>,
}

impl CountingReadSource {
    pub fn new(inner: Arc<dyn RandomAccessSource>, counter: Arc<AtomicU64>) -> Self {
        Self { inner, counter }
    }
}

impl RandomAccessSource for CountingReadSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        self.counter.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct FileSource {
    file: std::fs::File,
    len: u64,
    #[cfg(not(unix))]
    lock: std::sync::Mutex<()>,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileSource {
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file,
            len,
            #[cfg(not(unix))]
            lock: std::sync::Mutex::new(()),
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl RandomAccessSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    #[cfg(unix)]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        use std::os::unix::fs::FileExt;
        Ok(self.file.read_at(buf, offset)?)
    }

    #[cfg(not(unix))]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        use std::io::{Read, Seek, SeekFrom};
        let _guard = self
            .lock
            .lock()
            .map_err(|_| VfsError::Io("file lock poisoned".into()))?;
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset))?;
        Ok(f.read(buf)?)
    }
}
