//! Integration tests verifying streaming multi-version DXArchive decoding,
//! BasicData unprotection, `.mps` map reads, and `.ttf.wolfx` decryption across
//! the full 11-game local read-only WOLF RPG Editor corpus.

#![cfg(not(target_arch = "wasm32"))]

use encoding_rs::SHIFT_JIS;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use wolf_vfs::{
    is_valid_sfnt, ArchiveOptions, BasicDataKind, DxaArchive, FileSource, RandomAccessSource,
    SliceSource, WolfVersionHint, WolfVfs,
};
use zip::CompressionMethod;

const CORPUS_DIR: &str = "/data/game/testgame/retrom-runtime/wolf";
const WOLF_DAT_MAGIC: &[u8] = b"\x00W\x00\x00OL";
const WOLF_MPS_MAGIC: &[u8] = b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00WOLFM";

struct ReadStats {
    bytes_read: AtomicU64,
    read_calls: AtomicU64,
}

impl ReadStats {
    fn new() -> Self {
        Self {
            bytes_read: AtomicU64::new(0),
            read_calls: AtomicU64::new(0),
        }
    }

    fn bytes(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    fn calls(&self) -> u64 {
        self.read_calls.load(Ordering::Relaxed)
    }
}

struct CountingSource {
    inner: Arc<dyn RandomAccessSource>,
    stats: Arc<ReadStats>,
}

impl CountingSource {
    fn new(inner: Arc<dyn RandomAccessSource>, stats: Arc<ReadStats>) -> Self {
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
            "wolf-vfs-corpus-{label}-{}-{nanos}",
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

fn decode_zip_entry_name(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        s.to_owned()
    } else {
        let (cow, _, _) = SHIFT_JIS.decode(raw);
        cow.into_owned()
    }
}

struct PreparedZip {
    sources: Vec<(String, Arc<dyn RandomAccessSource>)>,
    total_wolf_bytes: u64,
    stats: Arc<ReadStats>,
    _temp_guard: Option<TempDirGuard>,
}

fn open_zip_streaming(zip_path: &Path) -> PreparedZip {
    let stats = Arc::new(ReadStats::new());
    let file_source: Arc<dyn RandomAccessSource> =
        Arc::new(FileSource::open(zip_path).expect("open zip FileSource"));
    let counted_zip: Arc<dyn RandomAccessSource> =
        Arc::new(CountingSource::new(file_source, Arc::clone(&stats)));

    let file = File::open(zip_path).expect("open zip file");
    let mut archive = zip::ZipArchive::new(file).expect("parse zip central directory");

    let mut sources: Vec<(String, Arc<dyn RandomAccessSource>)> =
        Vec::with_capacity(archive.len());
    let mut total_wolf_bytes: u64 = 0;
    let mut temp_guard: Option<TempDirGuard> = None;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("read zip entry");
        if entry.is_dir() {
            continue;
        }
        let name = decode_zip_entry_name(entry.name_raw());
        let is_wolf = name.to_ascii_lowercase().ends_with(".wolf");
        if is_wolf {
            total_wolf_bytes += entry.size();
        }

        let src: Arc<dyn RandomAccessSource> = match entry.compression() {
            CompressionMethod::Stored => {
                let slice = SliceSource::new(
                    Arc::clone(&counted_zip),
                    entry.data_start(),
                    entry.size(),
                )
                .expect("create SliceSource over stored zip member");
                Arc::new(slice)
            }
            _ => {
                // Stream-extract deflated entry to a temporary file so archives are still
                // opened via bounded random-access FileSource rather than full-file RAM buffers.
                let guard = temp_guard.get_or_insert_with(|| {
                    TempDirGuard::new(&format!("zip-{i}")).expect("create temp dir")
                });
                let extracted_path = guard.path().join(format!("entry-{i:05}.bin"));
                let mut out = File::create(&extracted_path).expect("create extracted temp file");
                io::copy(&mut entry, &mut out).expect("stream extract zip member");
                drop(out);
                let fs_src: Arc<dyn RandomAccessSource> = Arc::new(
                    FileSource::open(&extracted_path).expect("open extracted FileSource"),
                );
                Arc::new(CountingSource::new(fs_src, Arc::clone(&stats)))
            }
        };

        sources.push((name, src));
    }

    PreparedZip {
        sources,
        total_wolf_bytes,
        stats,
        _temp_guard: temp_guard,
    }
}

#[test]
#[ignore = "requires local read-only WOLF corpus at /data/game/testgame/retrom-runtime/wolf"]
fn streams_and_verifies_all_corpus_games() {
    let corpus_dir = Path::new(CORPUS_DIR);
    assert!(
        corpus_dir.is_dir(),
        "corpus directory not found: {}",
        corpus_dir.display()
    );

    let mut zip_paths: Vec<PathBuf> = fs::read_dir(corpus_dir)
        .expect("read corpus dir")
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
        })
        .collect();
    zip_paths.sort();

    assert!(
        zip_paths.len() >= 19,
        "expected at least 19 zip games in {}, found {}",
        CORPUS_DIR,
        zip_paths.len()
    );

    let required_basic_data = [
        ("BasicData/Game.dat", BasicDataKind::GameDat),
        ("BasicData/CommonEvent.dat", BasicDataKind::CommonEvent),
        ("BasicData/SysDatabase.dat", BasicDataKind::DataBase),
        ("BasicData/TileSetData.dat", BasicDataKind::TileSetData),
    ];

    let mut total_wolfx_verified = 0usize;

    for zip_path in &zip_paths {
        let game_label = zip_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        let prepared = open_zip_streaming(zip_path);

        let mut vfs = WolfVfs::new();
        vfs.mount_package_sources(prepared.sources)
            .unwrap_or_else(|e| panic!("[{game_label}] mount_package_sources failed: {e}"));

        let version_info = vfs.detect_wolf_version();
        assert!(
            version_info.archive_count >= 1,
            "[{game_label}] expected at least 1 mounted DXA archive"
        );
        assert_ne!(
            version_info.primary_hint,
            WolfVersionHint::Unknown,
            "[{game_label}] version hint should not be Unknown: {version_info:?}"
        );

        let mut basic_sizes = Vec::new();
        for (rel_path, kind) in required_basic_data {
            assert!(
                vfs.exists(rel_path),
                "[{game_label}] missing required file {rel_path}"
            );
            let with_data = format!("Data/{rel_path}");
            assert!(
                vfs.exists(&with_data),
                "[{game_label}] Data/ alias missing for {with_data}"
            );
            assert!(
                vfs.exists(&rel_path.to_ascii_lowercase()),
                "[{game_label}] case-insensitive lookup failed for {rel_path}"
            );

            let clean = vfs
                .read_basic_data(rel_path, kind)
                .unwrap_or_else(|e| panic!("[{game_label}] read_basic_data({rel_path}) failed: {e}"));
            let clean_auto = vfs
                .read_basic_data_auto(&with_data.to_ascii_uppercase())
                .unwrap_or_else(|e| {
                    panic!("[{game_label}] read_basic_data_auto({with_data}) failed: {e}")
                });
            assert_eq!(
                clean, clean_auto,
                "[{game_label}] read_basic_data vs read_basic_data_auto mismatch on {rel_path}"
            );
            assert!(
                clean.starts_with(WOLF_DAT_MAGIC),
                "[{game_label}] {rel_path} unexpected header bytes: {:02x?}",
                &clean[..clean.len().min(32)]
            );
            basic_sizes.push(clean.len());
        }

        let maps: Vec<String> = vfs
            .list("MapData")
            .into_iter()
            .filter(|p| p.to_ascii_lowercase().ends_with(".mps"))
            .collect();
        assert!(
            !maps.is_empty(),
            "[{game_label}] expected at least one MapData/*.mps entry"
        );
        let first_map_bytes = vfs
            .read_bytes(&maps[0])
            .unwrap_or_else(|e| panic!("[{game_label}] read_bytes({}) failed: {e}", maps[0]));
        assert!(
            first_map_bytes.starts_with(WOLF_MPS_MAGIC),
            "[{game_label}] {} unexpected map header bytes: {:02x?}",
            maps[0],
            &first_map_bytes[..first_map_bytes.len().min(32)]
        );

        // Measure streaming I/O efficiency right after mounting + BasicData + first map read.
        let bytes_read_core = prepared.stats.bytes();
        let read_calls_core = prepared.stats.calls();
        if prepared.total_wolf_bytes >= 50 * 1024 * 1024 {
            assert!(
                bytes_read_core < prepared.total_wolf_bytes / 5,
                "[{game_label}] streaming I/O budget violated: read {} bytes out of {} total .wolf bytes",
                bytes_read_core,
                prepared.total_wolf_bytes
            );
        }

        // Verify all .wolfx font assets when present.
        let wolfx_entries: Vec<String> = vfs
            .entries()
            .into_iter()
            .filter(|e| e.path.to_ascii_lowercase().ends_with(".wolfx"))
            .map(|e| e.path)
            .collect();
        for wolfx_path in &wolfx_entries {
            let decrypted = vfs
                .read_wolfx(wolfx_path, &[])
                .unwrap_or_else(|e| panic!("[{game_label}] read_wolfx({wolfx_path}) failed: {e}"));
            assert!(
                !decrypted.is_empty(),
                "[{game_label}] decrypted wolfx {wolfx_path} is empty"
            );
            let lower = wolfx_path.to_ascii_lowercase();
            if lower.ends_with(".ttf.wolfx") || lower.ends_with(".otf.wolfx") {
                assert!(
                    is_valid_sfnt(&decrypted),
                    "[{game_label}] decrypted font {wolfx_path} failed SFNT validation (head={:02x?})",
                    &decrypted[..decrypted.len().min(16)]
                );
            }
            total_wolfx_verified += 1;
        }

        let primary_profile = &version_info.profiles[0];
        println!(
            "OK | {game_label} | profile={primary_profile:?} hint={:?} | archives={} entries={} maps={} wolfx={} | basic_dat={:?} | streamed={:.2} MiB / {:.2} MiB ({} reads)",
            version_info.primary_hint,
            version_info.archive_count,
            version_info.total_entries,
            maps.len(),
            wolfx_entries.len(),
            basic_sizes,
            bytes_read_core as f64 / (1024.0 * 1024.0),
            prepared.total_wolf_bytes as f64 / (1024.0 * 1024.0),
            read_calls_core,
        );
    }

    assert!(
        total_wolfx_verified >= 21,
        "expected at least 21 verified .wolfx fonts across corpus, got {total_wolfx_verified}"
    );
    println!(
        "ALL {}/{} CORPUS GAMES PASSED ({total_wolfx_verified} .wolfx assets verified).",
        zip_paths.len(),
        zip_paths.len()
    );
}

fn verify_media_signature(path: &str, bytes: &[u8]) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        bytes.starts_with(b"\x89PNG\r\n\x1a\n")
    } else if lower.ends_with(".ogg") {
        bytes.starts_with(b"OggS")
    } else if lower.ends_with(".wav") {
        bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WAVE"
    } else if lower.ends_with(".bmp") {
        bytes.starts_with(b"BM")
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        bytes.starts_with(&[0xFF, 0xD8, 0xFF])
    } else {
        true
    }
}

#[test]
#[ignore = "requires local read-only WOLF corpus at /data/game/testgame/retrom-runtime/wolf"]
fn verifies_aes_boundary_media_and_all_split_archives() {
    let corpus_dir = Path::new(CORPUS_DIR);
    let mut zip_paths: Vec<PathBuf> = fs::read_dir(corpus_dir)
        .expect("read corpus dir")
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
        })
        .collect();
    zip_paths.sort();
    assert!(zip_paths.len() >= 19);

    for zip_path in &zip_paths {
        let game_label = zip_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        let prepared = open_zip_streaming(zip_path);

        // Inspect every .wolf archive directly to cover:
        // - lowest data_offset entries (inside & straddling AES-CTR [64..64+body_len))
        // - a large compressed entry (>32 KiB, exercising segmented Huffman & large DX-LZ)
        // - every split archive in multi-archive games (14 in 妹とご主人さま, 30 in Drago Noka)
        let mut wolf_checked = 0usize;
        let mut aes_head_checked = 0usize;
        let mut segmented_huff_checked = 0usize;
        let mut media_checked = 0usize;

        for (raw_name, src) in &prepared.sources {
            if !raw_name.to_ascii_lowercase().ends_with(".wolf") {
                continue;
            }
            let archive = DxaArchive::open(Arc::clone(src), &ArchiveOptions::default())
                .unwrap_or_else(|e| panic!("[{game_label}] open({raw_name}) failed: {e}"));
            wolf_checked += 1;

            let mut by_offset: Vec<_> = archive.entries().filter(|e| e.size > 0).collect();
            by_offset.sort_by_key(|e| e.data_offset);

            // Read first 3 members by offset (exercises offset=64 and AES-CTR boundary straddling).
            for entry in by_offset.iter().take(3) {
                let bytes = archive.read_entry(entry).unwrap_or_else(|e| {
                    panic!(
                        "[{game_label}] {raw_name}: read_entry('{}' @ off={}) failed: {e}",
                        entry.path, entry.data_offset
                    )
                });
                assert_eq!(bytes.len() as u64, entry.size);
                assert!(
                    verify_media_signature(&entry.path, &bytes),
                    "[{game_label}] {raw_name}: bad media magic for '{}': {:02x?}",
                    entry.path,
                    &bytes[..bytes.len().min(16)]
                );
                aes_head_checked += 1;
            }

            // Pick a large Huffman-compressed entry (> 32 KiB) if present to force segmented Huffman.
            if let Some(seg) = by_offset
                .iter()
                .find(|e| e.huffman_size.is_some() && e.size > 32 * 1024 && e.size <= 8 * 1024 * 1024)
            {
                let bytes = archive.read_entry(seg).unwrap_or_else(|e| {
                    panic!(
                        "[{game_label}] {raw_name}: segmented huffman read('{}') failed: {e}",
                        seg.path
                    )
                });
                assert_eq!(bytes.len() as u64, seg.size);
                assert!(
                    verify_media_signature(&seg.path, &bytes),
                    "[{game_label}] {raw_name}: bad media magic on segmented '{}'",
                    seg.path
                );
                segmented_huff_checked += 1;
            }

            // Verify at least one media entry (.png/.ogg/.wav/.bmp/.jpg) per archive if present.
            if let Some(media) = by_offset.iter().find(|e| {
                let l = e.path.to_ascii_lowercase();
                (l.ends_with(".png")
                    || l.ends_with(".ogg")
                    || l.ends_with(".wav")
                    || l.ends_with(".bmp")
                    || l.ends_with(".jpg"))
                    && e.size <= 16 * 1024 * 1024
            }) {
                let bytes = archive.read_entry(media).unwrap_or_else(|e| {
                    panic!(
                        "[{game_label}] {raw_name}: media read('{}') failed: {e}",
                        media.path
                    )
                });
                assert_eq!(bytes.len() as u64, media.size);
                assert!(
                    verify_media_signature(&media.path, &bytes),
                    "[{game_label}] {raw_name}: invalid media signature for '{}' (head={:02x?})",
                    media.path,
                    &bytes[..bytes.len().min(16)]
                );
                media_checked += 1;
            }
        }

        // Also check optional BasicData/DataBase.dat & BasicData/CDataBase.dat through WolfVfs.
        let mut vfs = WolfVfs::new();
        vfs.mount_package_sources(prepared.sources)
            .unwrap_or_else(|e| panic!("[{game_label}] mount failed: {e}"));
        for opt_db in ["BasicData/DataBase.dat", "BasicData/CDataBase.dat"] {
            if vfs.exists(opt_db) {
                let clean = vfs
                    .read_basic_data_auto(opt_db)
                    .unwrap_or_else(|e| panic!("[{game_label}] {opt_db} failed: {e}"));
                assert!(
                    clean.starts_with(WOLF_DAT_MAGIC),
                    "[{game_label}] {opt_db} unexpected header: {:02x?}",
                    &clean[..clean.len().min(32)]
                );
            }
        }

        assert!(wolf_checked >= 1);
        assert!(aes_head_checked >= 1);
        assert!(media_checked >= 1, "[{game_label}] expected at least 1 media entry");
        println!(
            "DEEP OK | {game_label} | archives={wolf_checked} head_entries={aes_head_checked} seg_huff={segmented_huff_checked} media_ok={media_checked}"
        );
    }
}
