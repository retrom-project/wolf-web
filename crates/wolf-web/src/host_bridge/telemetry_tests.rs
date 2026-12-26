use super::*;
use wolf_core::host::{Diagnostic, DiagnosticSeverity};
use wolf_core::render_scene::RenderScene;
use wolf_core::stuck::{StuckDetector, StuckSeverity};
use wolf_core::vm::Fiber;

#[test]
fn telemetry_snapshot_sanitizes_diagnostic_secrets_and_caps_recent_to_20() {
    let mut bridge = WebHostBridge::new("test-telemetry", 48_000).expect("bridge init");
    // Inject diagnostics containing forbidden secret text, paths, URLs, and auth tokens.
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "MISSING_PICTURE_ASSET",
        "op=150: missing /home/alice/private/game.zip?token=SECRET_TOKEN",
        Some("C:\\Users\\Bob\\secret.sav Bearer eyJSECRET".to_owned()),
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "MISSING_PICTURE_ASSET",
        "op=150: missing /Users/alice/SECRET_SAVE_VAR_TEXT",
        Some("SECRET_OP122_INPUT".to_owned()),
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "bad/path/code?token=SECRET",
        "SECRET_SAVE_VAR_TEXT",
        None,
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "secret.sav",
        "filename disguised as code",
        None,
    ));
    for i in 0..25u32 {
        bridge.push_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            format!("OPTIONAL_EXTERNAL_OPCODE_{i}"),
            format!("op=1000: SECRET_OP122_INPUT_{i}"),
            None,
        ));
    }

    let snap = bridge.telemetry_snapshot();
    assert_eq!(snap.backend, "Software2D");
    assert_eq!(snap.abi, WOLF_HOST_ABI);
    assert_eq!(snap.soundfont_status, "none");
    assert_eq!(snap.device_recovery_count, 0);
    assert!(snap.compat.asset_missing >= 2);
    assert_eq!(snap.compat.recent.len(), MAX_RECENT_TELEMETRY_DIAGNOSTICS);

    let json = serde_json::to_string(&snap).expect("serialize telemetry");
    for forbidden in [
        "SECRET_OP122_INPUT",
        "SECRET_SAVE_VAR_TEXT",
        "/home/alice",
        "/Users/alice",
        "C:\\Users\\Bob",
        "Bearer eyJSECRET",
        "SECRET_TOKEN",
        "bad/path/code",
        "secret.sav",
    ] {
        assert!(
            !json.contains(forbidden),
            "telemetry snapshot leaked forbidden string {forbidden:?}: {json}"
        );
    }
}

#[test]
fn telemetry_snapshot_deduplicates_diagnostics_and_extracts_numeric_opcode_only() {
    let mut bridge = WebHostBridge::new("test-dedup", 48_000).expect("bridge init");
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "MISSING_PICTURE_ASSET",
        "op=150: first missing file /secret/a.png",
        None,
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "MISSING_PICTURE_ASSET",
        "op=150: second missing file /secret/b.png",
        None,
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Error,
        "NATIVE_SAV_CDB_LOAD_FAILED",
        "malformed CDB bytes (no opcode prefix)",
        None,
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "secret.sav",
        "op=999: secret",
        None,
    ));
    bridge.push_diagnostic(Diagnostic::new(
        DiagnosticSeverity::Warning,
        "bad-lower-case",
        "op=999: secret",
        None,
    ));

    let snap = bridge.telemetry_snapshot();
    assert_eq!(snap.compat.asset_missing, 2);
    assert!(snap.compat.logic_hazard >= 3);
    assert_eq!(snap.compat.recent.len(), 3);

    let pic = snap
        .compat
        .recent
        .iter()
        .find(|e| e.code == "MISSING_PICTURE_ASSET")
        .expect("MISSING_PICTURE_ASSET present");
    assert_eq!(pic.opcode, Some(150));
    assert_eq!(pic.count, 2);
    assert_eq!(pic.risk, "assetMissing");

    let cdb = snap
        .compat
        .recent
        .iter()
        .find(|e| e.code == "NATIVE_SAV_CDB_LOAD_FAILED")
        .expect("CDB entry present");
    assert_eq!(cdb.opcode, None);
    assert_eq!(cdb.severity, "error");
    assert_eq!(cdb.risk, "logicHazard");

    let sanitized_bad = snap
        .compat
        .recent
        .iter()
        .find(|e| e.code == "UNKNOWN_CODE")
        .expect("disallowed diagnostic code downgraded to UNKNOWN_CODE");
    assert_eq!(sanitized_bad.opcode, Some(999));
    assert_eq!(sanitized_bad.count, 2);
    let json = serde_json::to_string(&snap).expect("serialize dedup snap");
    assert!(!json.contains("secret.sav"));
    assert!(!json.contains("bad-lower-case"));
}

#[test]
fn telemetry_counts_completed_gpu_device_recoveries_and_reflects_backend_display_name() {
    use crate::renderer::test_fixtures::{SimulatedGpuTarget, SimulatedRecoveryPolicy};
    use crate::renderer::{RenderBackendKind, WebRenderer};

    let mut bridge = WebHostBridge::new("test-recovery", 48_000).expect("bridge init");
    let sim = SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::RebuildSameBackend {
            succeed_on_attempt: 1,
        },
    );
    bridge.set_renderer(WebRenderer::SimulatedGpu(Box::new(sim)));
    assert_eq!(bridge.telemetry_snapshot().backend, "WebGPU");
    assert_eq!(bridge.telemetry_snapshot().device_recovery_count, 0);

    let scene = RenderScene::new(320, 240);
    bridge.render_scene(scene.clone()).expect("initial render");
    bridge.renderer.simulate_device_lost("simulated OOM");
    // Tick 1 enters recovering phase; tick 2 finishes rebuild and rehydrates.
    bridge.render_scene(scene.clone()).expect("recovering tick");
    bridge.render_scene(scene).expect("recovered tick");

    let snap = bridge.telemetry_snapshot();
    assert_eq!(snap.backend, "WebGPU");
    assert_eq!(snap.device_recovery_count, 1);
}

#[test]
fn stuck_detector_summary_never_leaks_text_input_or_fault_strings() {
    let detector = StuckDetector::new(600);
    let fibers: Vec<Fiber> = serde_json::from_value(serde_json::json!([
        {
            "id": 1,
            "kind": "Main",
            "stack": [{
                "program": { "Named": "SECRET_NAMED_SCRIPT" },
                "pc": 42,
                "loops": [],
                "ctx": { "common_id": null, "map_id": null, "event_id": null, "extra_var_base": null },
                "output_dst": null,
                "return_var": null
            }],
            "wait": {
                "TextInput": {
                    "dst_raw": 3000000,
                    "original_text": "SECRET_INITIAL",
                    "buffer": "SECRET_OP122_INPUT",
                    "max_chars": 32,
                    "can_cancel": true
                }
            }
        },
        {
            "id": 2,
            "kind": { "ParallelCommon": { "common_id": 7 } },
            "stack": [{
                "program": { "Common": 7 },
                "pc": 11,
                "loops": [],
                "ctx": { "common_id": 7, "map_id": null, "event_id": null, "extra_var_base": null },
                "output_dst": null,
                "return_var": null
            }],
            "wait": { "Fault": "SECRET_FAULT_MESSAGE /home/alice/game.zip" }
        }
    ]))
    .expect("deserialize test fibers");

    let summary = detector.summary(&fibers);
    assert_eq!(summary.threshold_ticks, 600);
    assert_eq!(summary.active_fiber_count, 2);
    assert_eq!(summary.last_severity, None::<StuckSeverity>);
    assert_eq!(summary.wait_stack.len(), 2);
    assert_eq!(summary.wait_stack[0].wait_type, "TextInput");
    assert_eq!(summary.wait_stack[0].program_id.as_deref(), Some("Named"));
    assert_eq!(summary.wait_stack[1].program_id.as_deref(), Some("CE:7"));
    assert_eq!(summary.wait_stack[1].wait_type, "Fault");

    let json = serde_json::to_string(&summary).expect("serialize summary");
    for forbidden in [
        "SECRET_NAMED_SCRIPT",
        "SECRET_INITIAL",
        "SECRET_OP122_INPUT",
        "SECRET_FAULT_MESSAGE",
        "/home/alice",
    ] {
        assert!(
            !json.contains(forbidden),
            "stuck summary leaked {forbidden}"
        );
    }
}

#[test]
fn game_metadata_maps_archive_profiles_without_leaking_key_labels() {
    let version = WolfVersionInfo {
        primary_hint: WolfVersionHint::V3_50,
        profiles: vec![
            ArchiveProfile::DxaV8Key7 {
                crypt_version: 0x013A,
                key_label: "SECRET_CUSTOM_KEY_LABEL".to_owned(),
            },
            ArchiveProfile::DxaV8WolfCrypt {
                crypt_version: 0x015E,
                pro_protected: false,
            },
            ArchiveProfile::DxaV8WolfCrypt {
                crypt_version: 1000,
                pro_protected: true,
            },
        ],
        archive_count: 3,
        is_split_archive: true,
        has_game_ini: true,
        has_wolfx_files: true,
        total_entries: 42,
    };
    let meta = build_game_metadata(Some(&version), None).expect("metadata present");
    assert_eq!(meta.wolf_generation, "v3.50");
    assert_eq!(meta.archive_format, "split_dxa");
    assert_eq!(meta.archive_count, 3);
    assert!(meta.has_wolfx_files);
    assert_eq!(
        meta.encryption_profiles,
        vec!["dxa_v8_key7", "dxa_v8_wolfcrypt", "dxa_v8_pro"]
    );
    let json = serde_json::to_string(&meta).expect("serialize metadata");
    assert!(
        !json.contains("SECRET_CUSTOM_KEY_LABEL"),
        "game metadata must never expose raw key_label strings: {json}"
    );
}
