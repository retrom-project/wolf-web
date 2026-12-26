//! End-to-end integration tests for `wolf-cli build-synth-game --output <path.zip>`.
//!
//! Verifies CLI invocation, ZIP determinism, `inspect_game`, `audit_game` Rule 1/2/4 invariants,
//! headless `boot_game` execution (DXA v8 `huffman_kb=12`, multi-face TTC, `.ogv`, `op=123 0x500`,
//! `op=160 kind=-2`, `op=1000 sub=0/1`, `op=256` XY array CSV, mixed-encoding PC `.sav` + mapless
//! `System.sav`), interactive choice branches, and the Map 2 `LogicHazard -> StuckDetector` room.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use wolf_cli::{
    BootOptions, DirSaveStore, SynthGameOptions, VfsAssetHost, audit_game, boot_game,
    build_synth_game_zip, inspect_game, mount_game, parse_input_script,
};
use wolf_core::engine::{EngineConfig, WolfEngine};
use wolf_core::host::{ExecutionMode, InputState, SaveStore};
use wolf_core::stuck::StuckSeverity;
use wolf_data::ParseOptions;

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
            "wolf-synth-e2e-{label}-{}-{nanos}",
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

#[test]
fn cli_build_synth_game_produces_deterministic_valid_zip_and_passes_headless_checks() {
    let tmp = TempDir::new("cli-smoke");
    let zip_a = tmp.path.join("synth_a.zip");
    let zip_b = tmp.path.join("synth_b.zip");
    let cli_bin = env!("CARGO_BIN_EXE_wolf-cli");

    let out_a = Command::new(cli_bin)
        .args([
            "build-synth-game",
            "--output",
            zip_a.to_str().unwrap(),
            "--bgm-seconds",
            "2",
            "--json",
        ])
        .output()
        .expect("spawn wolf-cli build-synth-game");
    assert!(
        out_a.status.success(),
        "build-synth-game failed: stderr={}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    let report: wolf_cli::SynthGameReport =
        serde_json::from_slice(&out_a.stdout).expect("parse SynthGameReport JSON");
    assert_eq!(report.dxa_huffman_kb, 12);
    assert_eq!(report.ttc_faces, 4);
    assert_eq!(report.bgm_seconds, 2);

    let out_b = Command::new(cli_bin)
        .args([
            "build-synth-game",
            "--output",
            zip_b.to_str().unwrap(),
            "--bgm-seconds",
            "2",
        ])
        .output()
        .expect("spawn second wolf-cli build-synth-game");
    assert!(out_b.status.success());

    let bytes_a = fs::read(&zip_a).expect("read zip_a");
    let bytes_b = fs::read(&zip_b).expect("read zip_b");
    assert_eq!(
        bytes_a, bytes_b,
        "repeated build-synth-game invocations must produce byte-identical ZIPs"
    );

    // 1. Static inspection passes with zero failures across all 3 maps + media inventory.
    let inspect = inspect_game(&zip_a, &ParseOptions::default()).expect("inspect synth ZIP");
    assert!(inspect.is_ok(), "inspect failures: {:?}", inspect.failures);
    assert_eq!(inspect.maps_parsed, 3);
    assert_eq!(inspect.logical_resolution, Some((640, 480)));
    assert_eq!(inspect.media.fonts.get("ttc"), Some(&1));
    assert_eq!(inspect.media.audio.get("wav"), Some(&1));
    assert_eq!(inspect.media.video.get("ogv"), Some(&1));

    // 2. Deep static audit passes Rule 1/2/4 invariants (including 4-face TTC vertical metrics!).
    let audit = audit_game(&zip_a, &ParseOptions::default()).expect("audit synth ZIP");
    assert!(
        audit.passed_invariants(),
        "audit invariants failed: failures={:?} font={:?} asset={:?} param={:?}",
        audit.failures,
        audit.font_audit,
        audit.asset_audit,
        audit.param_domain_audit,
    );
    assert_eq!(audit.font_audit.healthy_faces, 4);
    assert!(
        audit
            .wolf3x_compat_audit
            .signals
            .get("op1000:pro_screenshot")
            .is_some_and(|s| s.hits >= 1),
        "audit must recognize op=1000 sub=0 JPEG screenshot"
    );
    assert!(
        audit
            .wolf3x_compat_audit
            .signals
            .get("op1000:pro_mkdir")
            .is_some_and(|s| s.hits >= 1),
        "audit must recognize op=1000 sub=1 mkdir"
    );
    assert!(
        audit
            .wolf3x_compat_audit
            .signals
            .get("op1000:pro_screenshot_png")
            .is_some_and(|s| s.hits >= 1),
        "audit must recognize op=1000 sub=4 PNG screenshot"
    );
    assert!(
        audit
            .wolf3x_compat_audit
            .signals
            .get("op1000:pro_gamepad_vibration")
            .is_some_and(|s| s.hits >= 1),
        "audit must recognize op=1000 sub=9 gamepad vibration"
    );

    // 3. Headless passive boot passes cleanly with invariants + non-black rendered frame.
    let frame_png = tmp.path.join("boot_frame.png");
    let boot = boot_game(
        &zip_a,
        &BootOptions {
            ticks: 40,
            mode: ExecutionMode::Compat,
            dump_frame: Some(frame_png.clone()),
            check_invariants: true,
            ..BootOptions::default()
        },
    )
    .expect("boot synth ZIP");
    assert!(
        boot.passed_gate(true),
        "boot gate failed: boot_err={:?} step_err={:?} inv={:?}",
        boot.boot_error,
        boot.step_error,
        boot.invariants,
    );
    assert_eq!(boot.active_map_id, Some(0));
    assert!(
        boot.diagnostic_counts.is_empty(),
        "passive boot of synth ZIP must emit zero diagnostics, got {:?}",
        boot.diagnostic_counts
    );
    assert!(boot.fonts_loaded >= 4, "expected 4 TTC faces loaded");
    assert!(boot.total_audio_commands >= 1, "expected BGM start command");
    assert!(
        boot.frame_non_black_pixels.unwrap_or(0) > 10_000,
        "expected visible non-black rendered pixels, got {:?}",
        boot.frame_non_black_pixels
    );
    assert!(frame_png.is_file());
    assert!(
        boot.saved_files
            .iter()
            .any(|p| p.eq_ignore_ascii_case("save/xy_grid.csv")),
        "expected op=256 CSV export in saved_files: {:?}",
        boot.saved_files
    );
}

#[test]
fn synth_game_exercises_pov_xy256_and_native_sav_restore() {
    let tmp = TempDir::new("gameplay-pov-sav");
    let zip_path = tmp.path.join("synth.zip");
    build_synth_game_zip(&zip_path, &SynthGameOptions { bgm_seconds: 1 }).expect("build synth ZIP");

    let mounted = mount_game(&zip_path).expect("mount synth ZIP");
    let mut assets = VfsAssetHost::new(&mounted.vfs);
    let mut saves = DirSaveStore::new();
    let mut engine = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            execution_mode: ExecutionMode::Compat,
            ..EngineConfig::default()
        },
    )
    .expect("boot WolfEngine");

    // Hold POV D-Pad Right (bit 23 in pad_buttons -> WOLF dir 6) on tick 1 so op=123 0x501 captures 6!
    let pov_input = InputState {
        pad_connected: true,
        pad_buttons: 1 << 23,
        ..InputState::default()
    };
    let _ = engine
        .step_tick(&pov_input, &mut assets, &mut saves)
        .expect("tick 1");

    // Advance past transition duration (6 ticks) so boot script reaches Choice menu cleanly.
    let idle = InputState::default();
    for _ in 0..16 {
        let _ = engine
            .step_tick(&idle, &mut assets, &mut saves)
            .expect("boot settle tick");
    }

    assert_eq!(
        engine.world.globals.number(20),
        4242,
        "op=221 must read V[27]=4242 from PC native SaveData01.sav"
    );
    assert_eq!(
        engine.world.globals.number(25),
        44,
        "op=256 export -> import CSV roundtrip must restore XY[2][1,1] == 44"
    );
    let v26 = engine.world.globals.number(26);
    let v28 = engine.world.globals.number(28);
    assert!(
        v26 == 202 || v28 == 202,
        "op=256 VFS fallback import must load Data/xy_seed.csv value 202 (got V[26]={v26}, V[28]={v28})"
    );
    assert_eq!(
        engine.world.globals.number(30),
        6,
        "op=123 0x501 must capture POV D-Pad Right (6)"
    );
    assert_eq!(
        engine.world.globals.string(3),
        "1",
        "<<GET_DIRECTORY_EXIST>>Data/ must return \"1\""
    );
    assert_eq!(
        engine.world.globals.string(2),
        "1",
        "<<GET_DIRECTORY_EXIST>>Save/shots must return \"1\" after op=1000 sub=1 mkdir"
    );
    assert!(
        saves
            .read_named("Save/xy_grid.csv")
            .expect("read xy_grid")
            .is_some(),
        "op=256 export must write Save/xy_grid.csv"
    );
    assert!(
        saves
            .read_named("Save/System.sav")
            .expect("read COW System.sav")
            .is_some(),
        "op=222 COW patch must write Save/System.sav"
    );

    // Select Choice 1 (Confirm) -> loads PC native SaveData01.sav and restores Map 1!
    let mut confirm = InputState::default();
    confirm.logical.buttons = 0x01;
    let _ = engine
        .step_tick(&confirm, &mut assets, &mut saves)
        .expect("confirm choice 1");
    for _ in 0..10 {
        let _ = engine
            .step_tick(&idle, &mut assets, &mut saves)
            .expect("post-load tick");
    }
    assert_eq!(
        engine.scene.as_ref().map(|s| s.map_id),
        Some(1),
        "Choice 1 must restore PC native SaveData01.sav onto Map 1"
    );
    assert_eq!(engine.world.globals.number(27), 4242);
    assert_eq!(engine.world.globals.string(0), "混合编码S0验证");
    assert_eq!(
        engine
            .scene
            .as_ref()
            .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]),
        Some([4, 3]),
        "hero position must restore to (4, 3) from PC native SaveData01.sav"
    );
    assert_eq!(
        engine.pictures.picture_filename_for_query(21),
        Some("\\c[3]\\f[18]\\E\\font[1]原生存档图片文字 (富文本已反编译) OK!"),
        "PC native SaveData01.sav compiled 0x01 rich-text tags must decompile cleanly"
    );
}

#[test]
fn synth_game_exercises_slot2_save_mapless_refusal_and_logic_hazard_stuck_room() {
    let tmp = TempDir::new("gameplay-branches");
    let zip_path = tmp.path.join("synth.zip");
    build_synth_game_zip(&zip_path, &SynthGameOptions { bgm_seconds: 1 }).expect("build synth ZIP");

    // A. Select Choice 2 (Down x1 + Confirm): saves Slot 2 cleanly.
    let save_boot = boot_game(
        &zip_path,
        &BootOptions {
            ticks: 70,
            mode: ExecutionMode::Compat,
            input_script: parse_input_script("20:down:2,26:confirm:2").unwrap(),
            ..BootOptions::default()
        },
    )
    .expect("boot Choice 2");
    assert!(save_boot.completed_cleanly());
    assert!(
        save_boot.save_slots.contains(&2),
        "Choice 2 must write save slot 2: {:?}",
        save_boot.save_slots
    );

    // B. Select Choice 3 (Down x2 + Confirm): mapless Save/System.sav is cleanly refused (stays on Map 0).
    let refuse_boot = boot_game(
        &zip_path,
        &BootOptions {
            ticks: 70,
            mode: ExecutionMode::Compat,
            input_script: parse_input_script("20:down:2,26:down:2,32:confirm:2").unwrap(),
            ..BootOptions::default()
        },
    )
    .expect("boot Choice 3");
    assert!(refuse_boot.completed_cleanly());
    assert_eq!(
        refuse_boot.active_map_id,
        Some(0),
        "refusing mapless System.sav must keep Map 0 active"
    );

    // C. Select Choice 4 (Down x3 + Confirm): enters Map 2 (`HazardStuckRoom`) and triggers
    //    `MISSING_COMMON_EVENT` (`LogicHazard`) -> `StuckDetector` (`StuckSeverity::Stuck`).
    let hazard_boot = boot_game(
        &zip_path,
        &BootOptions {
            ticks: 220,
            mode: ExecutionMode::Compat,
            input_script: parse_input_script("20:down:2,26:down:2,32:down:2,38:confirm:2").unwrap(),
            stuck_ticks: 80,
            ..BootOptions::default()
        },
    )
    .expect("boot Choice 4 hazard room");
    assert!(hazard_boot.completed_cleanly());
    assert_eq!(
        hazard_boot.active_map_id,
        Some(2),
        "Choice 4 must transfer to Map 2 HazardStuckRoom"
    );
    assert!(
        hazard_boot
            .diagnostic_counts
            .keys()
            .any(|k| k.contains("MISSING_COMMON_EVENT")),
        "Map 2 must emit MISSING_COMMON_EVENT diagnostic, got {:?}",
        hazard_boot.diagnostic_counts
    );
    let stuck = hazard_boot
        .stuck_reports
        .iter()
        .find(|r| r.severity == StuckSeverity::Stuck)
        .expect("Map 2 must trigger StuckDetector with StuckSeverity::Stuck");
    let hazard = stuck
        .recent_events
        .iter()
        .find(|e| e.kind == "compat_logic_hazard")
        .expect("StuckReport.recent_events must include compat_logic_hazard");
    assert_eq!(hazard.repeat_count, 2);
    assert!(
        hazard.detail.contains("MISSING_COMMON_EVENT"),
        "compat_logic_hazard detail must name MISSING_COMMON_EVENT: {hazard:?}"
    );
}

fn write_unpacked_synth_game(dir: &std::path::Path, bgm_seconds: u32) -> Result<(), String> {
    let entries = wolf_cli::build_synth_game_entries(&SynthGameOptions { bgm_seconds })?;
    for (rel, bytes) in entries {
        let dest = dir.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create parent {}: {e}", parent.display()))?;
        }
        fs::write(&dest, &bytes).map_err(|e| format!("write {}: {e}", dest.display()))?;
    }
    Ok(())
}

fn run_cli_json<T: serde::de::DeserializeOwned>(args: &[&str]) -> Result<T, String> {
    let cli_bin = env!("CARGO_BIN_EXE_wolf-cli");
    let out = Command::new(cli_bin)
        .args(args)
        .output()
        .map_err(|e| format!("spawn wolf-cli {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "wolf-cli {args:?} failed ({}): stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("parse JSON from wolf-cli {args:?}: {e}"))
}

fn assert_perf_metrics_valid(metrics: &wolf_cli::PerfMetrics, expected_ticks: u64) {
    assert!(metrics.vfs_mount_ms >= 0.0);
    assert!(metrics.font_load_ms >= 0.0);
    assert!(metrics.db_parse_ms >= 0.0);
    let ticks = &metrics.vm_tick_us;
    assert_eq!(ticks.count, expected_ticks);
    assert!(
        ticks.p50_us <= ticks.p95_us
            && ticks.p95_us <= ticks.p99_us
            && ticks.p99_us <= ticks.max_us,
        "non-monotonic percentiles: {ticks:?}"
    );
    let peaks = &metrics.resource_peaks;
    assert!(
        peaks.vfs_decoded_bytes > 0,
        "expected positive vfs_decoded_bytes"
    );
    assert!(peaks.max_active_fibers >= 1, "expected >= 1 active fiber");
    assert!(
        peaks.max_picture_entries >= 1,
        "expected >= 1 picture entry"
    );
    assert!(peaks.max_quad_count >= 1, "expected >= 1 quad");
    #[cfg(target_os = "linux")]
    assert!(
        peaks.peak_rss_bytes.is_some_and(|bytes| bytes > 0),
        "Linux must report positive peak_rss_bytes"
    );
}

#[test]
fn cli_corpus_discovery_fingerprint_and_perf_metrics_e2e() {
    let tmp = TempDir::new("corpus-perf-e2e");
    let corpus_root = tmp.path.join("corpus");
    fs::create_dir_all(&corpus_root).unwrap();

    // 1. Build a synthetic game ZIP and two unpacked loose copies (direct + nested) plus a non-game dir.
    let synth_zip = corpus_root.join("synth_a.zip");
    build_synth_game_zip(&synth_zip, &SynthGameOptions { bgm_seconds: 1 })
        .expect("build synth ZIP");
    let unpacked_direct = corpus_root.join("synth_unpacked_direct");
    write_unpacked_synth_game(&unpacked_direct, 1).expect("write direct unpacked synth game");
    let unpacked_nested = corpus_root.join("category/synth_unpacked_nested");
    write_unpacked_synth_game(&unpacked_nested, 1).expect("write nested unpacked synth game");
    fs::create_dir_all(corpus_root.join("notes_only")).unwrap();
    fs::write(corpus_root.join("notes_only/README.txt"), b"ignore me").unwrap();

    let corpus_str = corpus_root.to_str().unwrap();
    let zip_str = synth_zip.to_str().unwrap();
    let dir_str = unpacked_direct.to_str().unwrap();

    // 2. `inspect-corpus` (flat vs `--recursive`) discovers ZIP + unpacked dirs and computes fingerprints.
    let flat_report: wolf_cli::CorpusReport =
        run_cli_json(&["inspect-corpus", corpus_str, "--json"]).expect("inspect-corpus flat");
    assert!(flat_report.is_ok());
    assert_eq!(flat_report.games.len(), 2);

    let rec_report: wolf_cli::CorpusReport =
        run_cli_json(&["inspect-corpus", corpus_str, "--recursive", "--json"])
            .expect("inspect-corpus recursive");
    assert!(rec_report.is_ok());
    assert_eq!(rec_report.games.len(), 3);
    for game in &rec_report.games {
        assert_eq!(
            game.fingerprint.generation_bucket,
            wolf_cli::GenerationBucket::G2MultiCjk2x
        );
        assert!(!game.fingerprint.has_heavy_media);
        assert_eq!(game.fingerprint.media_summary.ogv_count, 1);
        assert!(game.fingerprint.media_summary.max_ogv_bytes > 0);
        assert!(game.fingerprint.media_summary.prebundled_native_sav_count >= 1);
    }

    // 3. `audit-corpus --recursive` audits both the ZIP and unpacked loose directories cleanly.
    let audit_report: wolf_cli::AuditReport =
        run_cli_json(&["audit-corpus", corpus_str, "--recursive", "--json"])
            .expect("audit-corpus recursive");
    assert_eq!(audit_report.games_scanned.len(), 3);
    assert!(audit_report.failures.is_empty());

    // 4. `boot-game --json` without vs with `--dump-frame`: verify perf_metrics & isolation.
    let boot_plain: wolf_cli::BootReport = run_cli_json(&[
        "boot-game",
        zip_str,
        "--ticks",
        "40",
        "--encoding",
        "auto",
        "--json",
    ])
    .expect("boot-game plain");
    assert!(boot_plain.completed_cleanly());
    assert_perf_metrics_valid(&boot_plain.perf_metrics, 40);
    assert_eq!(boot_plain.perf_metrics.frame_dump_render_ms, 0.0);

    let dump_png = tmp.path.join("isolated_frame.png");
    let boot_dump: wolf_cli::BootReport = run_cli_json(&[
        "boot-game",
        zip_str,
        "--ticks",
        "40",
        "--dump-frame",
        dump_png.to_str().unwrap(),
        "--json",
    ])
    .expect("boot-game --dump-frame");
    assert!(boot_dump.completed_cleanly());
    assert_perf_metrics_valid(&boot_dump.perf_metrics, 40);
    assert!(dump_png.is_file());
    assert!(
        boot_dump.perf_metrics.frame_dump_render_ms > 0.0,
        "expected positive frame_dump_render_ms when --dump-frame is passed"
    );
    assert_eq!(
        boot_dump.perf_metrics.resource_peaks.vfs_decoded_bytes,
        boot_plain.perf_metrics.resource_peaks.vfs_decoded_bytes,
        "--dump-frame must not perturb vfs_decoded_bytes"
    );

    // 5. `boot-game` & `stress-game` on both unpacked loose dir and `.zip`.
    let boot_dir: wolf_cli::BootReport =
        run_cli_json(&["boot-game", dir_str, "--ticks", "40", "--json"])
            .expect("boot-game unpacked dir");
    assert!(boot_dir.completed_cleanly());
    assert_perf_metrics_valid(&boot_dir.perf_metrics, 40);
    assert_eq!(
        boot_dir.perf_metrics.resource_peaks.vfs_decoded_bytes,
        boot_plain.perf_metrics.resource_peaks.vfs_decoded_bytes
    );

    for target in [zip_str, dir_str] {
        let stress_report: wolf_cli::StressGameReport = run_cli_json(&[
            "stress-game",
            target,
            "--ticks",
            "40",
            "--encoding",
            "auto",
            "--json",
        ])
        .expect("stress-game");
        assert!(stress_report.passed());
        assert_perf_metrics_valid(&stress_report.perf_metrics, 40);
    }
}
