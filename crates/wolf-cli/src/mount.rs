use std::fs::{self, File};
use std::io;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use wolf_data::{decode_text_document, TextEncoding};
use wolf_vfs::{
    ArchiveOptions, FileSource, MountPriority, RandomAccessSource, SliceSource, VfsError, WolfVfs,
};
use zip::CompressionMethod;

#[derive(Debug, Default)]
pub struct IoStats {
    bytes_read: AtomicU64,
    read_calls: AtomicU64,
}

impl IoStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bytes(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    pub fn calls(&self) -> u64 {
        self.read_calls.load(Ordering::Relaxed)
    }
}

/// Path-backed random-access source that opens the underlying file on demand instead of
/// holding an OS file descriptor per mounted file (`#43`: avoids `EMFILE` on packages with
/// >4096 loose or deflated entries).
struct LazyFileSource {
    path: PathBuf,
    len: u64,
}

impl LazyFileSource {
    fn from_path(path: PathBuf) -> io::Result<Self> {
        let len = fs::metadata(&path)?.len();
        Ok(Self { path, len })
    }

    fn from_path_with_len(path: PathBuf, len: u64) -> Self {
        Self { path, len }
    }
}

impl RandomAccessSource for LazyFileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> wolf_vfs::Result<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let mut file = File::open(&self.path).map_err(|e| VfsError::Io(e.to_string()))?;
        #[cfg(unix)]
        {
            let _ = &mut file;
            file.read_at(buf, offset)
                .map_err(|e| VfsError::Io(e.to_string()))
        }
        #[cfg(not(unix))]
        {
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| VfsError::Io(e.to_string()))?;
            file.read(buf).map_err(|e| VfsError::Io(e.to_string()))
        }
    }
}

struct CountingSource {
    inner: Arc<dyn RandomAccessSource>,
    stats: Arc<IoStats>,
}

impl CountingSource {
    fn new(inner: Arc<dyn RandomAccessSource>, stats: Arc<IoStats>) -> Self {
        Self { inner, stats }
    }
}

impl RandomAccessSource for CountingSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> wolf_vfs::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        self.stats.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        self.stats.read_calls.fetch_add(1, Ordering::Relaxed);
        Ok(n)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "wolf-cli-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Mounted game VFS with streaming I/O metrics and RAII temp cleanup for deflated ZIP entries.
pub struct MountedGame {
    pub label: String,
    pub vfs: WolfVfs,
    pub total_wolf_bytes: u64,
    pub io_stats: Arc<IoStats>,
    _temp_guard: Option<TempDirGuard>,
}

/// Mount either a game directory or a `.zip` package into a streaming `WolfVfs`.
///
/// STORED ZIP entries are wrapped in zero-copy `SliceSource` over `FileSource` (never loading
/// whole multi-hundred-MiB `.wolf` files into memory). Deflated entries are stream-extracted
/// to a temporary directory and opened through `FileSource`.
pub fn mount_game(path: &Path) -> Result<MountedGame, String> {
    mount_game_with_dxa_keys(path, &[])
}

/// Mount either a game directory or a `.zip` package into a streaming `WolfVfs`, optionally
/// registering caller-supplied custom DXA v8 key strings (`--dxa-key`).
pub fn mount_game_with_dxa_keys(path: &Path, dxa_keys: &[String]) -> Result<MountedGame, String> {
    let label = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("<unknown>")
        .to_owned();
    let archive_options = archive_options_with_keys(dxa_keys);

    if path.is_dir() {
        mount_dir(path, label, archive_options)
    } else if path.is_file() {
        mount_zip(path, label, archive_options)
    } else {
        Err(format!("path does not exist: {}", path.display()))
    }
}

fn archive_options_with_keys(dxa_keys: &[String]) -> ArchiveOptions {
    let mut opts = ArchiveOptions::default();
    for (idx, key) in dxa_keys.iter().enumerate() {
        if !key.is_empty() {
            opts.extra_v8_key_strings
                .push((format!("cli-custom-{}", idx + 1), key.as_bytes().to_vec()));
        }
    }
    opts
}

fn mount_dir(
    root: &Path,
    label: String,
    archive_options: ArchiveOptions,
) -> Result<MountedGame, String> {
    let io_stats = Arc::new(IoStats::new());
    let mut collected = Vec::new();
    collect_files(root, root, &mut collected)
        .map_err(|e| format!("failed to scan {}: {e}", root.display()))?;

    let mut total_wolf_bytes = 0u64;
    let mut sources: Vec<(String, Arc<dyn RandomAccessSource>)> =
        Vec::with_capacity(collected.len());
    for (rel, full) in collected {
        let is_wolf = rel.to_ascii_lowercase().ends_with(".wolf");
        let base_src: Arc<dyn RandomAccessSource> = if is_wolf {
            let fs_src = FileSource::open(&full)
                .map_err(|e| format!("failed to open {}: {e}", full.display()))?;
            total_wolf_bytes = total_wolf_bytes.saturating_add(fs_src.len());
            Arc::new(fs_src)
        } else {
            let lazy = LazyFileSource::from_path(full.clone())
                .map_err(|e| format!("failed to stat {}: {e}", full.display()))?;
            Arc::new(lazy)
        };
        let counted: Arc<dyn RandomAccessSource> =
            Arc::new(CountingSource::new(base_src, Arc::clone(&io_stats)));
        sources.push((rel, counted));
    }

    let mut vfs = WolfVfs::with_options(archive_options);
    vfs.mount_package_sources(sources)
        .map_err(|e| format!("failed to mount directory {}: {e}", root.display()))?;

    Ok(MountedGame {
        label,
        vfs,
        total_wolf_bytes,
        io_stats,
        _temp_guard: None,
    })
}

fn mount_zip(
    zip_path: &Path,
    label: String,
    archive_options: ArchiveOptions,
) -> Result<MountedGame, String> {
    let io_stats = Arc::new(IoStats::new());
    let file_source: Arc<dyn RandomAccessSource> = Arc::new(
        FileSource::open(zip_path)
            .map_err(|e| format!("failed to open {}: {e}", zip_path.display()))?,
    );
    let counted_zip: Arc<dyn RandomAccessSource> =
        Arc::new(CountingSource::new(file_source, Arc::clone(&io_stats)));

    let file = File::open(zip_path)
        .map_err(|e| format!("failed to open zip {}: {e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("failed to read zip {}: {e}", zip_path.display()))?;

    let mut sources: Vec<(String, Arc<dyn RandomAccessSource>)> =
        Vec::with_capacity(archive.len());
    let mut total_wolf_bytes = 0u64;
    let mut temp_guard: Option<TempDirGuard> = None;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry #{i} error: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_entry_name(entry.name_raw());
        if name.to_ascii_lowercase().ends_with(".wolf") {
            total_wolf_bytes = total_wolf_bytes.saturating_add(entry.size());
        }

        let src: Arc<dyn RandomAccessSource> = match entry.compression() {
            CompressionMethod::Stored => {
                let slice = SliceSource::new(
                    Arc::clone(&counted_zip),
                    entry.data_start(),
                    entry.size(),
                )
                .map_err(|e| format!("SliceSource error for {name}: {e}"))?;
                Arc::new(slice)
            }
            _ => {
                let guard = match temp_guard.as_mut() {
                    Some(g) => g,
                    None => {
                        let g = TempDirGuard::new("zip")
                            .map_err(|e| format!("failed to create temp dir: {e}"))?;
                        temp_guard.insert(g)
                    }
                };
                let extracted_path = guard.path().join(format!("entry-{i:05}.bin"));
                let mut out = File::create(&extracted_path)
                    .map_err(|e| format!("failed to create temp file: {e}"))?;
                let copied_len = io::copy(&mut entry, &mut out)
                    .map_err(|e| format!("failed to stream zip entry {name}: {e}"))?;
                drop(out);
                let is_wolf = name.to_ascii_lowercase().ends_with(".wolf");
                let fs_src: Arc<dyn RandomAccessSource> = if is_wolf {
                    Arc::new(
                        FileSource::open(&extracted_path)
                            .map_err(|e| format!("failed to open temp file for {name}: {e}"))?,
                    )
                } else {
                    Arc::new(LazyFileSource::from_path_with_len(extracted_path, copied_len))
                };
                Arc::new(CountingSource::new(fs_src, Arc::clone(&io_stats)))
            }
        };

        sources.push((name, src));
    }

    let mut vfs = WolfVfs::with_options(archive_options);
    vfs.mount_package_sources(sources)
        .map_err(|e| format!("failed to mount zip {}: {e}", zip_path.display()))?;

    // Suppress unused import warning on MountPriority if only used indirectly.
    let _ = MountPriority::Loose;

    Ok(MountedGame {
        label,
        vfs,
        total_wolf_bytes,
        io_stats,
        _temp_guard: temp_guard,
    })
}

fn decode_zip_entry_name(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        s.to_owned()
    } else {
        decode_text_document(raw, TextEncoding::Auto).0
    }
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(io::Error::other)?;
            if let Some(s) = rel.to_str() {
                out.push((s.replace('\\', "/"), path));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue43_lazy_file_source_reads_on_demand_without_holding_fd() {
        let dir = TempDirGuard::new("lazy-test").unwrap();
        let file_path = dir.path().join("sample.bin");
        fs::write(&file_path, b"0123456789abcdef").unwrap();

        let src = LazyFileSource::from_path_with_len(file_path, 16);
        assert_eq!(src.len(), 16);
        let mut buf = [0u8; 6];
        src.read_exact_at(4, &mut buf).unwrap();
        assert_eq!(&buf, b"456789");
        assert!(src.read_exact_at(14, &mut buf).is_err());
    }
}
