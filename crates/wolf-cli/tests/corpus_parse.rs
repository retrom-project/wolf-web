use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use wolf_cli::{
    BootOptions, MediaInventory, boot_corpus, boot_game, format_boot_corpus_report_human,
    format_boot_report_human, format_corpus_report_human, format_game_report_human, inspect_corpus,
    inspect_game,
};
use wolf_core::host::ExecutionMode;
use wolf_data::ParseOptions;
use wolf_media::{RgbaImage, decode_image, encode_png};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

const CORPUS_DIR: &str = "/data/game/testgame/retrom-runtime/wolf";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "wolf-cli-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        if let Err(err) = fs::create_dir_all(&path) {
            panic!("failed to create temp dir {}: {err}", path.display());
        }
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    push_u32(out, (bytes.len() + 1) as u32);
    out.extend_from_slice(bytes);
    out.push(0);
}

fn synthetic_game_dat() -> Vec<u8> {
    let mut out = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00];
    let mut cfg = vec![0u8; 20];
    cfg[0] = 32;
    cfg[17] = 1; // 640x480
    push_u32(&mut out, cfg.len() as u32);
    out.extend_from_slice(&cfg);
    push_u32(&mut out, 8);
    push_str(&mut out, "SyntheticGame");
    push_str(&mut out, "0000-0000");
    push_u32(&mut out, 0); // decrypt key
    push_str(&mut out, "TestFont");
    push_str(&mut out, "");
    push_str(&mut out, "");
    push_str(&mut out, "");
    push_str(&mut out, "CharaChip/hero.png");
    let size_pos = out.len();
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    push_u32(&mut out, 15);
    out.extend_from_slice(&[0u8; 30]);
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    let declared = (out.len() - 1) as u32;
    out[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
    out
}

fn synthetic_database() -> Vec<u8> {
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00, 0xC1,
    ];
    push_u32(&mut out, 1);
    out.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut out, 0);
    push_u32(&mut out, 1);
    push_u32(&mut out, 1000);
    push_u32(&mut out, 1);
    out.extend_from_slice(&7i32.to_le_bytes());
    out.push(0xC1);
    out
}

fn synthetic_tilesets() -> Vec<u8> {
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00, 0xD1,
    ];
    push_u32(&mut out, 1);
    push_str(&mut out, "Main");
    for i in 0..16 {
        push_str(&mut out, if i == 0 { "MapChip/base.png" } else { "" });
    }
    out.push(0xFF);
    push_u32(&mut out, 16);
    out.extend_from_slice(&[0u8; 16]);
    out.push(0xFF);
    push_u32(&mut out, 16);
    out.extend_from_slice(&[0u8; 64]);
    out.push(0xCF);
    out
}

fn synthetic_common_events() -> Vec<u8> {
    let mut out = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x43, 0x00, 0x8F,
    ];
    push_u32(&mut out, 1);
    out.push(0x8E);
    push_u32(&mut out, 0);
    out.extend_from_slice(&[0u8; 11]);
    push_str(&mut out, "Init");
    push_u32(&mut out, 1);
    // Single Message(101) command (no v3.5 extension byte).
    out.push(1);
    push_u32(&mut out, 101);
    out.push(0);
    out.push(1);
    push_str(&mut out, "Hello");
    out.push(0);
    push_str(&mut out, "");
    push_str(&mut out, "");
    out.push(0x8F);
    for _ in 0..4 {
        push_u32(&mut out, 0);
    }
    out.extend_from_slice(&[0u8; 29]);
    for _ in 0..100 {
        push_str(&mut out, "");
    }
    out.push(0x91);
    push_str(&mut out, "");
    out.push(0x91);
    out.push(0x8F);
    out
}

fn synthetic_map() -> Vec<u8> {
    let mut out = vec![0u8; 10];
    out.extend_from_slice(b"WOLFM\0");
    out.extend_from_slice(&[0, 0, 0, 0]);
    push_u32(&mut out, 100);
    out.push(0x65);
    push_str(&mut out, "Town");
    push_u32(&mut out, 0);
    push_u32(&mut out, 2);
    push_u32(&mut out, 2);
    push_u32(&mut out, 0);
    out.extend_from_slice(&[0u8; 2 * 2 * 3 * 4]);
    out.push(0x66);
    out
}

#[test]
fn inspect_synthetic_directory_and_stored_zip() {
    let tmp = TempDir::new("synthetic");
    let game_dir = tmp.path.join("MyGame");
    fs::create_dir_all(game_dir.join("Data/BasicData")).unwrap();
    fs::create_dir_all(game_dir.join("Data/MapData")).unwrap();
    fs::create_dir_all(game_dir.join("Data/Picture")).unwrap();
    fs::create_dir_all(game_dir.join("Data/BGM")).unwrap();

    fs::write(
        game_dir.join("Game.ini"),
        b"WindowModeFlag=1\r\nSEandBGM=3\r\n",
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/Game.dat"),
        synthetic_game_dat(),
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/SysDatabase.dat"),
        synthetic_database(),
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/TileSetData.dat"),
        synthetic_tilesets(),
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/CommonEvent.dat"),
        synthetic_common_events(),
    )
    .unwrap();
    fs::write(game_dir.join("Data/MapData/Map001.mps"), synthetic_map()).unwrap();
    fs::write(game_dir.join("Data/Picture/bg.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    fs::write(game_dir.join("Data/BGM/theme.ogg"), b"OggS").unwrap();
    fs::write(game_dir.join("Data/font.ttf.wolfx"), b"WOLFX").unwrap();

    // 1. Directory inspection.
    let dir_report = inspect_game(&game_dir, &ParseOptions::default()).unwrap();
    assert!(dir_report.is_ok(), "failures: {:?}", dir_report.failures);
    assert_eq!(dir_report.title, "SyntheticGame");
    assert_eq!(dir_report.logical_resolution, Some((640, 480)));
    assert_eq!(dir_report.databases.len(), 1);
    assert_eq!(dir_report.tileset_count, 1);
    assert_eq!(dir_report.common_events, 1);
    assert_eq!(dir_report.maps_parsed, 1);
    assert_eq!(dir_report.stats.total_command_count, 1);
    assert_eq!(dir_report.stats.opcode_counts.get(&101), Some(&1));
    assert_eq!(dir_report.media.images.get("png"), Some(&1));
    assert_eq!(dir_report.media.audio.get("ogg"), Some(&1));
    assert_eq!(dir_report.media.fonts.get("ttf.wolfx"), Some(&1));

    let json = serde_json::to_string(&dir_report).unwrap();
    assert!(json.contains("SyntheticGame"));
    let human = format_game_report_human(&dir_report);
    assert!(human.contains("[OK]"));

    // 2. STORED ZIP inspection.
    let zip_path = tmp.path.join("MyGame.zip");
    {
        let file = File::create(&zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (rel, data) in [
            ("Game.ini", b"WindowModeFlag=1\r\n".to_vec()),
            ("Data/BasicData/Game.dat", synthetic_game_dat()),
            ("Data/BasicData/SysDatabase.dat", synthetic_database()),
            ("Data/BasicData/TileSetData.dat", synthetic_tilesets()),
            ("Data/BasicData/CommonEvent.dat", synthetic_common_events()),
            ("Data/MapData/Map001.mps", synthetic_map()),
        ] {
            zw.start_file(rel, opts).unwrap();
            zw.write_all(&data).unwrap();
        }
        zw.finish().unwrap();
    }
    let zip_report = inspect_game(&zip_path, &ParseOptions::default()).unwrap();
    assert!(zip_report.is_ok(), "failures: {:?}", zip_report.failures);
    assert_eq!(zip_report.maps_parsed, 1);
    assert_eq!(zip_report.common_events, 1);

    // 3. Corpus directory inspection over the temp dir (contains MyGame + MyGame.zip).
    let corpus = inspect_corpus(&tmp.path, &ParseOptions::default()).unwrap();
    assert!(corpus.is_ok());
    assert_eq!(corpus.games.len(), 2);
    assert_eq!(corpus.stats.total_command_count, 2);
    let corpus_human = format_corpus_report_human(&corpus);
    assert!(corpus_human.contains("Global Opcode Frequency Table"));
}

#[test]
fn media_inventory_classifies_extensions() {
    let mut inv = MediaInventory::default();
    for path in [
        "Picture/a.PNG",
        "Picture/b.jpg",
        "Picture/c.bmp",
        "Picture/d.gif",
        "Picture/e.tga",
        "BGM/a.ogg",
        "BGM/b.mp3",
        "SE/c.wav",
        "BGM/d.mid",
        "Movie/intro.mp4",
        "Font/a.ttf",
        "Font/b.ttc",
        "Font/c.ttf.wolfx",
    ] {
        inv.record_path(path);
    }
    assert_eq!(inv.images.len(), 5);
    assert_eq!(inv.audio.len(), 4);
    assert_eq!(inv.video.get("mp4"), Some(&1));
    assert_eq!(inv.fonts.get("ttf"), Some(&1));
    assert_eq!(inv.fonts.get("ttc"), Some(&1));
    assert_eq!(inv.fonts.get("ttf.wolfx"), Some(&1));
}

#[test]
fn boot_synthetic_game_and_dump_png_frame() {
    let tmp = TempDir::new("boot-synthetic");
    let game_dir = tmp.path.join("BootGame");
    fs::create_dir_all(game_dir.join("Data/BasicData")).unwrap();
    fs::create_dir_all(game_dir.join("Data/MapData")).unwrap();
    fs::create_dir_all(game_dir.join("Data/MapChip")).unwrap();

    fs::write(
        game_dir.join("Game.ini"),
        b"WindowModeFlag=1\r\nSEandBGM=3\r\n",
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/Game.dat"),
        synthetic_game_dat(),
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/SysDatabase.dat"),
        synthetic_database(),
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/TileSetData.dat"),
        synthetic_tilesets(),
    )
    .unwrap();
    fs::write(
        game_dir.join("Data/BasicData/CommonEvent.dat"),
        synthetic_common_events(),
    )
    .unwrap();
    fs::write(game_dir.join("Data/MapData/Map001.mps"), synthetic_map()).unwrap();

    // Valid 256x32 (8-column 32px) base tileset PNG.
    let tile_png = encode_png(&RgbaImage {
        width: 256,
        height: 32,
        pixels: [32u8, 96, 160, 255].repeat(256 * 32),
    })
    .unwrap();
    fs::write(game_dir.join("Data/MapChip/base.png"), tile_png).unwrap();

    let dump_path = tmp.path.join("frame.png");
    let opts = BootOptions {
        ticks: 10,
        mode: ExecutionMode::Compat,
        dump_frame: Some(dump_path.clone()),
        dump_ticks: wolf_cli::parse_dump_ticks("3,7").unwrap(),
        input_script: wolf_cli::parse_input_script("2:confirm:2,5:down:2,8:mouse:160:120:left:1")
            .unwrap(),
        ..BootOptions::default()
    };
    let report = boot_game(&game_dir, &opts).unwrap();
    assert!(report.boot_ok, "boot_error: {:?}", report.boot_error);
    assert!(
        report.completed_cleanly(),
        "step_error: {:?}",
        report.step_error
    );
    assert_eq!(report.ticks_completed, 10);
    assert_eq!(report.viewport, Some([640, 480]));
    assert!(dump_path.is_file(), "expected PNG frame dump");
    assert_eq!(report.tick_frames.len(), 2);
    assert_eq!(report.tick_frames[0].tick, 3);
    assert_eq!(report.tick_frames[1].tick, 7);
    assert!(tmp.path.join("frame_t0003.png").is_file());
    assert!(tmp.path.join("frame_t0007.png").is_file());
    let png_bytes = fs::read(&dump_path).unwrap();
    let decoded = decode_image(&png_bytes).unwrap();
    assert_eq!((decoded.width, decoded.height), (640, 480));
    assert!(format_boot_report_human(&report).contains("[OK]"));
    assert!(format_boot_report_human(&report).contains("tick_frame[t=3]"));

    let corpus_dump_dir = tmp.path.join("corpus_frames");
    let corpus = boot_corpus(&tmp.path, 5, ExecutionMode::Strict, Some(&corpus_dump_dir)).unwrap();
    assert_eq!(corpus.boot_ok_count, 1);
    assert_eq!(corpus.full_ticks_ok_count, 1);
    assert!(format_boot_corpus_report_human(&corpus).contains("Ranked Blockers"));
}

#[test]
#[ignore = "requires local read-only WOLF corpus at /data/game/testgame/retrom-runtime/wolf"]
fn parses_entire_local_corpus_with_zero_failures() {
    let root = Path::new(CORPUS_DIR);
    assert!(root.is_dir(), "corpus dir missing: {}", root.display());

    let report = inspect_corpus(root, &ParseOptions::default()).unwrap();
    println!("{}", format_corpus_report_human(&report));

    assert!(
        report.games.len() >= 11,
        "expected at least 11 games, found {}",
        report.games.len()
    );
    assert_eq!(
        report.total_failures, 0,
        "expected 0 failures across corpus, got {}",
        report.total_failures
    );
    for g in &report.games {
        assert!(g.is_ok(), "[{}] failed: {:?}", g.label, g.failures);
        assert!(g.maps_total >= 1, "[{}] expected >=1 map", g.label);
        assert_eq!(g.maps_parsed, g.maps_total);
        assert!(
            g.logical_resolution.is_some(),
            "[{}] missing logical_resolution",
            g.label
        );
        if g.total_wolf_bytes >= 50 * 1024 * 1024 {
            assert!(
                g.streamed_bytes < g.total_wolf_bytes / 4,
                "[{}] streamed {} / {} bytes exceeded streaming budget",
                g.label,
                g.streamed_bytes,
                g.total_wolf_bytes
            );
        }
    }
}

#[test]
#[ignore = "requires local read-only WOLF corpus at /data/game/testgame/retrom-runtime/wolf"]
fn corpus_zero_volume_games_emit_audible_audio_and_pcm() {
    use wolf_cli::boot::{DirSaveStore, VfsAssetHost};
    use wolf_cli::mount_game;
    use wolf_core::engine::{EngineConfig, WolfEngine};
    use wolf_core::host::{AssetHost, AudioCommand, InputState};
    use wolf_media::decode_audio_with_hint;

    let targets = [
        "INSANITY Remake.zip",
        "PARANOIAC Remake.zip",
        "Mermaid Swamp Remake.zip",
        "PEDESTAL Remake.zip",
        "Misao - 2024 HD Remaster.zip",
        "The Hanged Man.zip",
    ];
    for name in targets {
        let path = Path::new(CORPUS_DIR).join(name);
        assert!(path.is_file(), "missing corpus archive: {}", path.display());
        let mounted = mount_game(&path).unwrap();
        let mut assets = VfsAssetHost::new(&mounted.vfs);
        let mut saves = DirSaveStore::new();
        let mut engine =
            WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

        let mut starts = Vec::new();
        for tick in 0..420u32 {
            let mut input = InputState::default();
            // Pulse confirm / down occasionally to trigger title BGM & menu SE
            if matches!(tick, 90..=92 | 160..=162 | 220..=222 | 300..=302) {
                input.logical.buttons = 1;
                input.set_key(90, true); // Z
            } else if matches!(tick, 130..=132 | 190..=192) {
                input.logical.directions[0] = 2;
                input.logical.directions[2] = 1;
                input.set_key(40, true); // Down
            }
            let out = engine.step_tick(&input, &mut assets, &mut saves).unwrap();
            for cmd in out.audio_commands {
                if let AudioCommand::StartVoice {
                    bus, path, gain, ..
                } = cmd
                {
                    starts.push((tick, bus, path, gain));
                }
            }
        }
        assert!(
            !starts.is_empty(),
            "[{name}] expected at least one StartVoice within 420 ticks"
        );
        let max_gain = starts.iter().map(|s| s.3).max().unwrap_or(0);
        println!(
            "[{name}] config39={:?} zero_is_default={} starts={} max_gain={} sample={:?}",
            engine.game_config.configuration.get(39),
            engine.audio.zero_is_default(),
            starts.len(),
            max_gain,
            &starts[..starts.len().min(4)]
        );
        assert!(
            max_gain >= 64,
            "[{name}] expected audible gain >= 64 (not silent 0/2), got starts={starts:?}"
        );

        // Verify the first started audio file decodes to non-zero PCM
        let first_path = &starts[0].2;
        let raw = assets.read_bytes(first_path).unwrap();
        let ext = Path::new(first_path).extension().and_then(|e| e.to_str());
        let clip = decode_audio_with_hint(&raw, ext).unwrap();
        let peak = clip.samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        println!(
            "[{name}] decoded {} sr={} frames={} peak={peak:.4}",
            first_path,
            clip.sample_rate,
            clip.frame_count(),
        );
        assert!(
            peak > 0.01,
            "[{name}] decoded PCM peak for {first_path} was {peak} (expected > 0.01)"
        );
    }
}
