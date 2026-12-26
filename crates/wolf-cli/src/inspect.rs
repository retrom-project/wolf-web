use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use wolf_data::{
    CorpusStats, OpcodeFrequency, ParseOptions, TextEncoding, detect_legacy_encoding,
    parse_common_events, parse_database, parse_database_project, parse_game, parse_game_ini,
    parse_map, parse_tilesets,
};
use wolf_vfs::{WolfVersionInfo, WolfVfs};

use crate::mount::{discover_corpus_targets, mount_game_with_dxa_keys};

mod fingerprint;

pub use fingerprint::{
    GameFingerprint, GenerationBucket, HEAVY_OGV_THRESHOLD_BYTES, MediaSummary,
    classify_generation_bucket, compute_game_fingerprint,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaInventory {
    pub images: BTreeMap<String, usize>,
    pub audio: BTreeMap<String, usize>,
    pub video: BTreeMap<String, usize>,
    pub fonts: BTreeMap<String, usize>,
    pub other: BTreeMap<String, usize>,
}

impl MediaInventory {
    pub fn from_vfs(vfs: &WolfVfs) -> Self {
        let mut inv = Self::default();
        for entry in vfs.entries() {
            inv.record_path(&entry.path);
        }
        inv
    }

    pub fn record_path(&mut self, path: &str) {
        let file_name = path.rsplit('/').next().unwrap_or(path);
        let lower = file_name.to_ascii_lowercase();
        if lower.ends_with(".ttf.wolfx") {
            *self.fonts.entry("ttf.wolfx".into()).or_insert(0) += 1;
            return;
        }
        if lower.ends_with(".otf.wolfx") {
            *self.fonts.entry("otf.wolfx".into()).or_insert(0) += 1;
            return;
        }
        if lower.ends_with(".ttc.wolfx") {
            *self.fonts.entry("ttc.wolfx".into()).or_insert(0) += 1;
            return;
        }

        let ext = match lower.rsplit_once('.') {
            Some((_, e)) if !e.is_empty() => e.to_owned(),
            _ => "<none>".to_owned(),
        };

        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "bmp" | "tga" | "gif" | "webp" | "dds" => {
                *self.images.entry(ext).or_insert(0) += 1;
            }
            "ogg" | "mp3" | "wav" | "mid" | "midi" | "m4a" | "flac" | "wma" => {
                *self.audio.entry(ext).or_insert(0) += 1;
            }
            "mp4" | "wmv" | "avi" | "ogv" | "webm" | "mpg" | "mpeg" | "mkv" => {
                *self.video.entry(ext).or_insert(0) += 1;
            }
            "ttf" | "ttc" | "otf" | "woff" | "woff2" | "wolfx" => {
                *self.fonts.entry(ext).or_insert(0) += 1;
            }
            _ => {
                *self.other.entry(ext).or_insert(0) += 1;
            }
        }
    }

    pub fn merge(&mut self, other: &Self) {
        merge_counts(&mut self.images, &other.images);
        merge_counts(&mut self.audio, &other.audio);
        merge_counts(&mut self.video, &other.video);
        merge_counts(&mut self.fonts, &other.fonts);
        merge_counts(&mut self.other, &other.other);
    }

    pub fn compact_summary(&self) -> String {
        let mut parts = Vec::new();
        for (label, map) in [
            ("img", &self.images),
            ("aud", &self.audio),
            ("vid", &self.video),
            ("fnt", &self.fonts),
        ] {
            if !map.is_empty() {
                let items: Vec<String> = map.iter().map(|(k, v)| format!("{k}:{v}")).collect();
                parts.push(format!("{label}[{}]", items.join(",")));
            }
        }
        parts.join(" ")
    }
}

fn merge_counts(dst: &mut BTreeMap<String, usize>, src: &BTreeMap<String, usize>) {
    for (k, &v) in src {
        *dst.entry(k.clone()).or_insert(0) += v;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParseFailure {
    pub path: String,
    pub error: String,
    pub head_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseSummary {
    pub path: String,
    pub version: u8,
    pub compressed: bool,
    pub is_utf8: bool,
    pub types: usize,
    pub rows: usize,
    pub project_types: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameReport {
    pub label: String,
    pub vfs_version: WolfVersionInfo,
    pub total_wolf_bytes: u64,
    pub streamed_bytes: u64,
    pub streamed_reads: u64,
    pub effective_encoding: TextEncoding,
    pub game_is_utf8: bool,
    pub native_version_word: Option<i16>,
    pub logical_resolution: Option<(u32, u32)>,
    pub tile_size: Option<u8>,
    pub game_string_count: Option<u32>,
    pub title: String,
    pub font: String,
    pub has_game_ini: bool,
    pub ini_encoding: Option<TextEncoding>,
    pub databases: Vec<DatabaseSummary>,
    pub tileset_version: Option<u8>,
    pub tileset_images_per_set: Option<usize>,
    pub tileset_count: usize,
    pub common_version: Option<u8>,
    pub common_compressed: Option<bool>,
    pub common_events: usize,
    pub maps_total: usize,
    pub maps_parsed: usize,
    pub map_versions: BTreeMap<u32, usize>,
    pub stats: CorpusStats,
    pub media: MediaInventory,
    #[serde(default)]
    pub fingerprint: GameFingerprint,
    pub failures: Vec<ParseFailure>,
}

impl GameReport {
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty() && self.maps_parsed == self.maps_total
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorpusReport {
    pub root: String,
    pub games: Vec<GameReport>,
    pub stats: CorpusStats,
    pub media: MediaInventory,
    pub top_opcodes: Vec<OpcodeFrequency>,
    pub total_failures: usize,
}

impl CorpusReport {
    pub fn is_ok(&self) -> bool {
        self.total_failures == 0 && !self.games.is_empty()
    }
}

/// Inspect a single game directory or `.zip` package via streaming `WolfVfs` + `wolf-data`.
pub fn inspect_game(path: &Path, options: &ParseOptions) -> Result<GameReport, String> {
    inspect_game_with_dxa_keys(path, options, &[])
}

struct GameDatInspection {
    effective_encoding: TextEncoding,
    game_is_utf8: bool,
    native_version_word: Option<i16>,
    logical_resolution: Option<(u32, u32)>,
    tile_size: Option<u8>,
    game_string_count: Option<u32>,
    title: String,
    font: String,
}

struct TilesetInspection {
    version: Option<u8>,
    images_per_set: Option<usize>,
    count: usize,
}

struct CommonEventInspection {
    version: Option<u8>,
    compressed: Option<bool>,
    count: usize,
}

fn inspect_game_ini(
    vfs: &WolfVfs,
    options: &ParseOptions,
    failures: &mut Vec<ParseFailure>,
) -> (bool, Option<TextEncoding>, Option<Vec<u8>>) {
    if !vfs.exists("Game.ini") {
        return (false, None, None);
    }
    match vfs.read_bytes("Game.ini") {
        Ok(bytes) => {
            let ini_encoding = match parse_game_ini(&bytes, options) {
                Ok(ini) => Some(ini.encoding),
                Err(err) => {
                    failures.push(make_failure("Game.ini", &err.to_string(), &bytes));
                    None
                }
            };
            (true, ini_encoding, Some(bytes))
        }
        Err(err) => {
            failures.push(make_failure("Game.ini", &err.to_string(), &[]));
            (true, None, None)
        }
    }
}

fn detect_game_dat_encoding(
    game: &wolf_data::GameConfig,
    options: &ParseOptions,
    ini_raw_bytes: Option<&[u8]>,
) -> TextEncoding {
    if options.encoding != TextEncoding::Auto {
        return options.encoding;
    }
    if game.is_utf8 {
        return TextEncoding::Utf8;
    }
    // Sample localized user-facing text first (title, primary font, Game.ini)
    // rather than default fallback_fonts, which often remain CP932 Windows
    // font names even in GBK/Big5 localized titles.
    let mut samples: Vec<&[u8]> = Vec::new();
    if !game.title.raw_bytes().is_ascii() {
        samples.push(game.title.raw_bytes());
    }
    if !game.font.raw_bytes().is_ascii() {
        samples.push(game.font.raw_bytes());
    }
    if let Some(ini_bytes) = ini_raw_bytes
        && !ini_bytes.is_ascii()
    {
        samples.push(ini_bytes);
    }
    if samples.is_empty() {
        for s in &game.extra_strings {
            if !s.raw_bytes().is_ascii() {
                samples.push(s.raw_bytes());
            }
        }
    }
    if samples.is_empty() {
        for s in &game.fallback_fonts {
            if !s.raw_bytes().is_ascii() {
                samples.push(s.raw_bytes());
            }
        }
    }
    detect_legacy_encoding(&samples)
}

fn inspect_game_dat(
    vfs: &WolfVfs,
    options: &ParseOptions,
    parsed_root_game: Option<Vec<u8>>,
    ini_raw_bytes: Option<&[u8]>,
    stats: &mut CorpusStats,
    failures: &mut Vec<ParseFailure>,
) -> GameDatInspection {
    let mut out = GameDatInspection {
        effective_encoding: options.encoding,
        game_is_utf8: false,
        native_version_word: None,
        logical_resolution: None,
        tile_size: None,
        game_string_count: None,
        title: String::new(),
        font: String::new(),
    };
    let game_dat_bytes_res = match parsed_root_game {
        Some(bytes) => Ok(bytes),
        None => vfs.read_basic_data_auto("BasicData/Game.dat"),
    };
    match game_dat_bytes_res {
        Ok(bytes) => match parse_game(&bytes, options) {
            Ok(game) => {
                out.game_is_utf8 = game.is_utf8;
                out.native_version_word = game.native_version_word();
                out.logical_resolution = game.logical_resolution();
                out.tile_size = game.tile_size();
                out.game_string_count = Some(game.string_count);
                out.effective_encoding = detect_game_dat_encoding(&game, options, ini_raw_bytes);
                out.title = game.title.decode_with(out.effective_encoding).0;
                out.font = game.font.decode_with(out.effective_encoding).0;
                stats.record_game(&game);
            }
            Err(err) => failures.push(make_failure("BasicData/Game.dat", &err.to_string(), &bytes)),
        },
        Err(err) => failures.push(make_failure("BasicData/Game.dat", &err.to_string(), &[])),
    }
    out
}

fn inspect_databases(
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
    stats: &mut CorpusStats,
    failures: &mut Vec<ParseFailure>,
) -> Vec<DatabaseSummary> {
    let mut databases = Vec::new();
    for (dat_path, proj_path, required) in [
        (
            "BasicData/SysDatabase.dat",
            "BasicData/SysDatabase.project",
            true,
        ),
        (
            "BasicData/DataBase.dat",
            "BasicData/DataBase.project",
            false,
        ),
        (
            "BasicData/CDataBase.dat",
            "BasicData/CDataBase.project",
            false,
        ),
    ] {
        if !required && !vfs.exists(dat_path) {
            continue;
        }
        match vfs.read_basic_data_auto(dat_path) {
            Ok(bytes) => match parse_database(&bytes, parse_opts) {
                Ok(parsed) => {
                    let db = &parsed.value;
                    stats.record_database(db);
                    let row_total: usize = db.types.iter().map(|t| t.rows.len()).sum();

                    // Optional companion `.project` (auto-unprotects WOLF Pro `.project`).
                    let project_types = if vfs.exists(proj_path) {
                        vfs.read_basic_data_auto(proj_path)
                            .ok()
                            .and_then(|pb| parse_database_project(&pb, db.is_utf8, parse_opts).ok())
                            .map(|p| p.types.len())
                    } else {
                        None
                    };

                    databases.push(DatabaseSummary {
                        path: dat_path.to_owned(),
                        version: db.version,
                        compressed: db.compressed,
                        is_utf8: db.is_utf8,
                        types: db.types.len(),
                        rows: row_total,
                        project_types,
                    });
                }
                Err(err) => failures.push(make_failure(dat_path, &err.to_string(), &bytes)),
            },
            Err(err) => failures.push(make_failure(dat_path, &err.to_string(), &[])),
        }
    }
    databases
}

fn inspect_tilesets(
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
    stats: &mut CorpusStats,
    failures: &mut Vec<ParseFailure>,
) -> TilesetInspection {
    match vfs.read_basic_data_auto("BasicData/TileSetData.dat") {
        Ok(bytes) => match parse_tilesets(&bytes, parse_opts) {
            Ok(ts) => {
                stats.record_tilesets(&ts);
                TilesetInspection {
                    version: Some(ts.version),
                    images_per_set: Some(ts.images_per_set),
                    count: ts.tilesets.len(),
                }
            }
            Err(err) => {
                failures.push(make_failure(
                    "BasicData/TileSetData.dat",
                    &err.to_string(),
                    &bytes,
                ));
                TilesetInspection {
                    version: None,
                    images_per_set: None,
                    count: 0,
                }
            }
        },
        Err(err) => {
            failures.push(make_failure(
                "BasicData/TileSetData.dat",
                &err.to_string(),
                &[],
            ));
            TilesetInspection {
                version: None,
                images_per_set: None,
                count: 0,
            }
        }
    }
}

fn refine_encoding_from_common_events(
    common: &wolf_data::CommonEvents,
    effective_encoding: &mut TextEncoding,
) {
    let mut script_samples: Vec<&[u8]> = Vec::new();
    for ev in &common.events {
        if !ev.name.raw_bytes().is_ascii() {
            script_samples.push(ev.name.raw_bytes());
        }
        for cmd in &ev.commands {
            if cmd.opcode == 101 {
                for s in &cmd.strings {
                    if !s.raw_bytes().is_ascii() {
                        script_samples.push(s.raw_bytes());
                    }
                }
            }
            if script_samples.len() >= 128 {
                break;
            }
        }
        if script_samples.len() >= 128 {
            break;
        }
    }
    if !script_samples.is_empty() {
        *effective_encoding = detect_legacy_encoding(&script_samples);
    }
}

fn inspect_common_events(
    vfs: &WolfVfs,
    options: &ParseOptions,
    parse_opts: &ParseOptions,
    game_dat: &mut GameDatInspection,
    ini_raw_bytes: Option<&[u8]>,
    stats: &mut CorpusStats,
    failures: &mut Vec<ParseFailure>,
) -> CommonEventInspection {
    match vfs.read_basic_data_auto("BasicData/CommonEvent.dat") {
        Ok(bytes) => match parse_common_events(&bytes, parse_opts) {
            Ok(parsed) => {
                // If Game.dat title/font/ini were pure ASCII on a legacy 2.x game under Auto,
                // refine `effective_encoding` from real CommonEvent script text.
                if options.encoding == TextEncoding::Auto
                    && !game_dat.game_is_utf8
                    && game_dat.title.is_ascii()
                    && game_dat.font.is_ascii()
                    && ini_raw_bytes.is_none_or(<[u8]>::is_ascii)
                {
                    refine_encoding_from_common_events(
                        &parsed.value,
                        &mut game_dat.effective_encoding,
                    );
                }

                stats.record_common_events(&parsed.value);
                CommonEventInspection {
                    version: Some(parsed.value.version),
                    compressed: Some(parsed.value.compressed),
                    count: parsed.value.events.len(),
                }
            }
            Err(err) => {
                failures.push(make_failure(
                    "BasicData/CommonEvent.dat",
                    &err.to_string(),
                    &bytes,
                ));
                CommonEventInspection {
                    version: None,
                    compressed: None,
                    count: 0,
                }
            }
        },
        Err(err) => {
            failures.push(make_failure(
                "BasicData/CommonEvent.dat",
                &err.to_string(),
                &[],
            ));
            CommonEventInspection {
                version: None,
                compressed: None,
                count: 0,
            }
        }
    }
}

fn inspect_maps(
    vfs: &WolfVfs,
    parse_opts: &ParseOptions,
    stats: &mut CorpusStats,
    failures: &mut Vec<ParseFailure>,
) -> (usize, usize) {
    // EVERY `.mps` map in the VFS (WOLF 1.x games may store maps outside `MapData/`, e.g. `マップデータ/`)
    let map_paths: Vec<String> = vfs
        .list("")
        .into_iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".mps"))
        .collect();
    let maps_total = map_paths.len();
    let mut maps_parsed = 0usize;

    for map_path in &map_paths {
        match vfs.read_bytes(map_path) {
            Ok(raw_bytes) => {
                let bytes = wolf_vfs::unprotect_map_data(&raw_bytes);
                match parse_map(&bytes, parse_opts) {
                    Ok(parsed) => {
                        maps_parsed += 1;
                        stats.record_map(&parsed.value);
                    }
                    Err(err) => failures.push(make_failure(map_path, &err.to_string(), &bytes)),
                }
            }
            Err(err) => failures.push(make_failure(map_path, &err.to_string(), &[])),
        }
    }

    (maps_total, maps_parsed)
}

/// Inspect a single game directory or `.zip` package with optional custom DXA v8 key strings.
pub fn inspect_game_with_dxa_keys(
    path: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
) -> Result<GameReport, String> {
    let mounted = mount_game_with_dxa_keys(path, dxa_keys)?;
    let vfs = &mounted.vfs;
    let vfs_version = vfs.detect_wolf_version();
    let vfs_entries = vfs.entries();
    let media = MediaInventory::from_vfs(vfs);

    let mut stats = CorpusStats::new();
    let mut failures = Vec::new();

    // 0. Resolve `BasicData/Game.dat` or pre-2.0 root `Game.dat` fallback (#26).
    let game_dat_path = if vfs.exists("BasicData/Game.dat") {
        Some("BasicData/Game.dat")
    } else if vfs.exists("Game.dat") {
        Some("Game.dat")
    } else {
        None
    };
    let parsed_root_game = match game_dat_path {
        Some("Game.dat") => vfs
            .read_bytes("Game.dat")
            .ok()
            .and_then(|raw| {
                wolf_vfs::unprotect_basic_data(&raw, wolf_vfs::BasicDataKind::GameDat).ok()
            })
            .and_then(|bytes| parse_game(&bytes, options).ok().map(|_| bytes)),
        _ => None,
    };
    if game_dat_path != Some("BasicData/Game.dat")
        && parsed_root_game.is_none()
        && (vfs.exists("Game.dat")
            || vfs.exists("BasicData/SysDataBaseBasic.dat")
            || vfs.exists("BasicData/SysDataBaseBasic.project"))
    {
        let head = vfs.read_bytes("Game.dat").unwrap_or_default();
        failures.push(make_failure(
            "Game.dat",
            "unsupported legacy format: WOLF RPG Editor alpha/pre-2.0 layout detected (unparseable root Game.dat / BasicData/SysDataBaseBasic.dat without BasicData/Game.dat)",
            &head,
        ));
        let fingerprint = compute_game_fingerprint(
            &vfs_version,
            &vfs_entries,
            false,
            false,
            None,
            options.encoding,
        );
        return Ok(GameReport {
            label: mounted.label,
            vfs_version,
            total_wolf_bytes: mounted.total_wolf_bytes,
            streamed_bytes: mounted.io_stats.bytes(),
            streamed_reads: mounted.io_stats.calls(),
            effective_encoding: options.encoding,
            game_is_utf8: false,
            native_version_word: None,
            logical_resolution: None,
            tile_size: None,
            game_string_count: None,
            title: String::new(),
            font: String::new(),
            has_game_ini: vfs.exists("Game.ini"),
            ini_encoding: None,
            databases: Vec::new(),
            tileset_version: None,
            tileset_images_per_set: None,
            tileset_count: 0,
            common_version: None,
            common_compressed: None,
            common_events: 0,
            maps_total: 0,
            maps_parsed: 0,
            map_versions: BTreeMap::new(),
            stats,
            media,
            fingerprint,
            failures,
        });
    }

    let (has_game_ini, ini_encoding, ini_raw_bytes) = inspect_game_ini(vfs, options, &mut failures);
    let mut game_dat = inspect_game_dat(
        vfs,
        options,
        parsed_root_game,
        ini_raw_bytes.as_deref(),
        &mut stats,
        &mut failures,
    );
    let parse_opts = ParseOptions {
        limits: options.limits,
        encoding: game_dat.effective_encoding,
        cjk_hint: None,
    };
    let databases = inspect_databases(vfs, &parse_opts, &mut stats, &mut failures);
    let tilesets = inspect_tilesets(vfs, &parse_opts, &mut stats, &mut failures);
    let common = inspect_common_events(
        vfs,
        options,
        &parse_opts,
        &mut game_dat,
        ini_raw_bytes.as_deref(),
        &mut stats,
        &mut failures,
    );
    let (maps_total, maps_parsed) = inspect_maps(vfs, &parse_opts, &mut stats, &mut failures);
    let map_versions = stats.map_versions.clone();
    let fingerprint = compute_game_fingerprint(
        &vfs_version,
        &vfs_entries,
        game_dat.game_string_count.is_some(),
        game_dat.game_is_utf8,
        game_dat.native_version_word,
        game_dat.effective_encoding,
    );

    Ok(GameReport {
        label: mounted.label,
        vfs_version,
        total_wolf_bytes: mounted.total_wolf_bytes,
        streamed_bytes: mounted.io_stats.bytes(),
        streamed_reads: mounted.io_stats.calls(),
        effective_encoding: game_dat.effective_encoding,
        game_is_utf8: game_dat.game_is_utf8,
        native_version_word: game_dat.native_version_word,
        logical_resolution: game_dat.logical_resolution,
        tile_size: game_dat.tile_size,
        game_string_count: game_dat.game_string_count,
        title: game_dat.title,
        font: game_dat.font,
        has_game_ini,
        ini_encoding,
        databases,
        tileset_version: tilesets.version,
        tileset_images_per_set: tilesets.images_per_set,
        tileset_count: tilesets.count,
        common_version: common.version,
        common_compressed: common.compressed,
        common_events: common.count,
        maps_total,
        maps_parsed,
        map_versions,
        stats,
        media,
        fingerprint,
        failures,
    })
}

/// Inspect every `.zip` game package or unpacked game directory discovered under `dir`.
pub fn inspect_corpus(dir: &Path, options: &ParseOptions) -> Result<CorpusReport, String> {
    inspect_corpus_with_options(dir, options, &[], false)
}

/// Inspect every `.zip` game package or unpacked game directory discovered under `dir` with
/// optional custom DXA v8 keys.
pub fn inspect_corpus_with_dxa_keys(
    dir: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
) -> Result<CorpusReport, String> {
    inspect_corpus_with_options(dir, options, dxa_keys, false)
}

/// Inspect every `.zip` game package or unpacked game directory discovered under `dir` with
/// optional custom DXA v8 keys and recursive directory discovery.
pub fn inspect_corpus_with_options(
    dir: &Path,
    options: &ParseOptions,
    dxa_keys: &[String],
    recursive: bool,
) -> Result<CorpusReport, String> {
    let targets = discover_corpus_targets(dir, recursive)?;

    let mut games = Vec::with_capacity(targets.len());
    let mut stats = CorpusStats::new();
    let mut media = MediaInventory::default();
    let mut total_failures = 0usize;

    for target in &targets {
        let report = match inspect_game_with_dxa_keys(target, options, dxa_keys) {
            Ok(r) => r,
            Err(err) => {
                let label = target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("<unknown>")
                    .to_owned();
                GameReport {
                    label,
                    vfs_version: WolfVersionInfo {
                        primary_hint: wolf_vfs::WolfVersionHint::Unknown,
                        profiles: Vec::new(),
                        archive_count: 0,
                        is_split_archive: false,
                        has_game_ini: false,
                        has_wolfx_files: false,
                        total_entries: 0,
                    },
                    total_wolf_bytes: 0,
                    streamed_bytes: 0,
                    streamed_reads: 0,
                    effective_encoding: options.encoding,
                    game_is_utf8: false,
                    native_version_word: None,
                    logical_resolution: None,
                    tile_size: None,
                    game_string_count: None,
                    title: String::new(),
                    font: String::new(),
                    has_game_ini: false,
                    ini_encoding: None,
                    databases: Vec::new(),
                    tileset_version: None,
                    tileset_images_per_set: None,
                    tileset_count: 0,
                    common_version: None,
                    common_compressed: None,
                    common_events: 0,
                    maps_total: 0,
                    maps_parsed: 0,
                    map_versions: BTreeMap::new(),
                    stats: CorpusStats::new(),
                    media: MediaInventory::default(),
                    fingerprint: GameFingerprint::default(),
                    failures: vec![ParseFailure {
                        path: "<mount>".into(),
                        error: err,
                        head_hex: String::new(),
                    }],
                }
            }
        };
        stats.merge(&report.stats);
        media.merge(&report.media);
        total_failures += report.failures.len();
        games.push(report);
    }

    let top_opcodes = stats.top_opcodes(usize::MAX);

    Ok(CorpusReport {
        root: dir.display().to_string(),
        games,
        stats,
        media,
        top_opcodes,
        total_failures,
    })
}

fn make_failure(path: &str, error: &str, bytes: &[u8]) -> ParseFailure {
    let head: Vec<String> = bytes.iter().take(48).map(|b| format!("{b:02x}")).collect();
    ParseFailure {
        path: path.to_owned(),
        error: error.to_owned(),
        head_hex: head.join(" "),
    }
}

pub fn format_game_report_human(r: &GameReport) -> String {
    let mut out = String::new();
    let res = r
        .logical_resolution
        .map_or_else(|| "unknown".into(), |(w, h)| format!("{w}x{h}"));
    let ver = r
        .native_version_word
        .map_or_else(|| "?".into(), |v| v.to_string());
    let _ = writeln!(
        out,
        "Game: {} [{}]",
        r.label,
        if r.is_ok() { "OK" } else { "FAIL" }
    );
    let _ = writeln!(out, "  Title: {:?} | Font: {:?}", r.title, r.font);
    let _ = writeln!(
        out,
        "  VFS: {:?} (archives={}, entries={}, streamed={:.2}/{:.2} MiB, {} reads)",
        r.vfs_version.primary_hint,
        r.vfs_version.archive_count,
        r.vfs_version.total_entries,
        r.streamed_bytes as f64 / (1024.0 * 1024.0),
        r.total_wolf_bytes as f64 / (1024.0 * 1024.0),
        r.streamed_reads,
    );
    let _ = writeln!(
        out,
        "  Game.dat: utf8={} enc={} ver_word={} res={} tile={:?} strings={:?} ini={}",
        r.game_is_utf8,
        r.effective_encoding.as_str(),
        ver,
        res,
        r.tile_size,
        r.game_string_count,
        r.has_game_ini,
    );
    let _ = writeln!(
        out,
        "  Data: dbs={} tilesets={} (ver={:?}, {} imgs) common={} (ver={:?}, {} cmds) maps={}/{} ({:?}, {} evs, {} pages, {} cmds)",
        r.databases.len(),
        r.tileset_count,
        r.tileset_version.map(|v| format!("0x{v:02x}")),
        r.tileset_images_per_set.unwrap_or(0),
        r.common_events,
        r.common_version.map(|v| format!("0x{v:02x}")),
        r.stats.common_command_count,
        r.maps_parsed,
        r.maps_total,
        r.map_versions,
        r.stats.map_event_count,
        r.stats.map_page_count,
        r.stats.map_command_count,
    );
    let _ = writeln!(out, "  Media: {}", r.media.compact_summary());
    let _ = writeln!(
        out,
        "  Fingerprint: {} heavy_media={} (ogv={} max={}B midi={} wolfx_fonts={} sav={})",
        r.fingerprint.generation_bucket,
        r.fingerprint.has_heavy_media,
        r.fingerprint.media_summary.ogv_count,
        r.fingerprint.media_summary.max_ogv_bytes,
        r.fingerprint.media_summary.has_midi,
        r.fingerprint.media_summary.wolfx_font_count,
        r.fingerprint.media_summary.prebundled_native_sav_count,
    );
    if !r.failures.is_empty() {
        let _ = writeln!(out, "  Failures ({}):", r.failures.len());
        for f in r.failures.iter().take(20) {
            let _ = writeln!(out, "    - {}: {} [head: {}]", f.path, f.error, f.head_hex);
        }
        if r.failures.len() > 20 {
            let _ = writeln!(out, "    ... and {} more", r.failures.len() - 20);
        }
    }
    out
}

pub fn format_corpus_report_human(report: &CorpusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== WOLF Corpus Report: {} ({} games, {} failures) ===\n",
        report.root,
        report.games.len(),
        report.total_failures
    );
    for g in &report.games {
        out.push_str(&format_game_report_human(g));
        out.push('\n');
    }
    out.push_str("=== Aggregated Stats ===\n");
    let _ = writeln!(
        out,
        "Games: {} | Databases: {} ({} types, {} rows) | TileSets: {} | CommonEvents: {} ({} cmds) | Maps: {} ({} events, {} pages, {} cmds)",
        report.stats.games_counted,
        report.stats.database_count,
        report.stats.database_types,
        report.stats.database_rows,
        report.stats.tileset_count,
        report.stats.common_event_count,
        report.stats.common_command_count,
        report.stats.map_count,
        report.stats.map_event_count,
        report.stats.map_page_count,
        report.stats.map_command_count,
    );
    let _ = writeln!(
        out,
        "Total Commands: {} | Route Commands: {} | Unique Opcodes: {}",
        report.stats.total_command_count,
        report.stats.route_command_count,
        report.stats.unique_opcode_count(),
    );
    let _ = writeln!(
        out,
        "Aggregated Media: {}\n",
        report.media.compact_summary()
    );
    out.push_str("=== Global Opcode Frequency Table ===\n");
    for item in &report.top_opcodes {
        let _ = writeln!(
            out,
            "  {:>4}  {:<22}  {}",
            item.opcode,
            item.name.as_deref().unwrap_or("<Unknown>"),
            item.count
        );
    }
    out
}
