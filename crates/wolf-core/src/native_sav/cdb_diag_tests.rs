//! End-to-end diagnostic propagation tests for Batch A.1 (`NATIVE_SAV_CDB_LOAD_FAILED` and
//! `NATIVE_SAV_CDB_OVERLAY_FALLBACK`) across `decode_native_sav_with_diagnostics`,
//! `import_native_sav_to_snapshot`, `op=220` (`WolfEngine::step_tick` / `load_from_save_slot_with_assets`),
//! `op=221` (uncached & `SaveReadCache`), and `op=222` (existing `SaveStore` & VFS COW).

use super::import_tests::{TestAssets, setup_two_map_engine};
use super::*;
use crate::arithmetic::DatabaseKind;
use crate::engine::{EngineError, WolfEngine};
use crate::host::{AssetHost, DiagnosticSeverity, InMemorySaveStore, InputState, SaveStore};
use crate::save::{
    SaveError, SaveReadCache, SaveSlotRef, execute_read_save_var_221_with_assets,
    execute_write_save_var_222_with_assets,
};
use crate::vm::{ProgramId, VmConfig};
use crate::world::{DatabaseBank, VarContext, WorldError};
use wolf_data::{
    Database, DatabaseRow, DatabaseType, ParseOptions, RawCommand, Span, TextEncoding, parse_game,
    parse_tilesets,
};

fn make_cmd(opcode: u32, args: Vec<i32>) -> RawCommand {
    RawCommand {
        span: Span::new(0, 0),
        opcode,
        indent: 0,
        args,
        strings: Vec::new(),
        extension: None,
        movement: None,
        terminator: 0,
    }
}

/// Builds a valid encrypted PC native `.sav` containing 1 Mutable DB table, then returns both
/// the intact `.sav` and a variant with valid encryption/checksum + valid Sections 1..6 whose
/// Section 7 CDB binary payload has a corrupted CDB marker (`0x6F -> 0x99`).
fn build_valid_and_corrupt_cdb_savs() -> (WolfEngine, TestAssets, Vec<u8>, Vec<u8>) {
    let mut assets = TestAssets::new();
    let (mut engine, _) = setup_two_map_engine(&mut assets);
    let sample_cdb = Database {
        version: 0xC4,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        types: vec![DatabaseType {
            span: Span::new(0, 0),
            tag: 120_000,
            extra: None,
            fields: vec![1000],
            rows: vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![777],
                strings: Vec::new(),
            }],
        }],
        terminator: 0xC4,
    };
    engine
        .world
        .databases
        .load(DatabaseKind::Mutable, &sample_cdb, None)
        .unwrap();

    let opts = NativeSavExportOptions::default();
    let snap = engine.create_snapshot();
    let valid_sav = export_snapshot_to_native_sav(&snap, &opts).unwrap();

    // Locate the Sec 7 CDB header (`[CDB_MARKER, n_types=1u32, CDB_TYPE_SEPARATOR]`) inside the
    // decrypted payload, corrupt the CDB marker byte, and re-encrypt with a valid checksum.
    let (is_utf8, mut payload) = decrypt_native_sav(&valid_sav).unwrap();
    let needle = [CDB_MARKER, 1, 0, 0, 0, 0xFE, 0xFF, 0xFF, 0xFF];
    let cdb_off = payload
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("exported payload must contain Sec 7 CDB header");
    payload[cdb_off] = 0x99;
    let corrupt_cdb_sav =
        encrypt_native_sav(&payload, opts.encryption_mode, is_utf8, opts.header_seed).unwrap();

    (engine, assets, valid_sav, corrupt_cdb_sav)
}

#[test]
fn decode_with_diagnostics_preserves_cdb_binary_corruption_and_double_fallback_errors() {
    let (_engine, _assets, valid_sav, corrupt_cdb_sav) = build_valid_and_corrupt_cdb_savs();

    // 1. Corrupt Sec 7 CDB binary payload -> Err(CorruptCdb) + NATIVE_SAV_CDB_LOAD_FAILED Error.
    let mut diags = Vec::new();
    let err = decode_native_sav_with_diagnostics(
        &corrupt_cdb_sav,
        &DatabaseBank::default(),
        TextEncoding::Utf8,
        &mut diags,
    )
    .expect_err("corrupt Sec 7 CDB must fail decode");
    assert!(matches!(err, NativeSavDecodeError::CorruptCdb(_)));
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code, "NATIVE_SAV_CDB_LOAD_FAILED");
    assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
    assert!(diags[0].message.contains("0x99"));

    // 2. Secondary CDB double-failure (overlay Err + raw fallback Err) preserves BOTH diagnostics
    //    in caller out-param rather than dropping local `world.pending_compat_diagnostics`.
    let mut double_diags = Vec::new();
    let double_err = decode_native_sav_with_cdb_loaders(
        &valid_sav,
        &DatabaseBank::default(),
        TextEncoding::Utf8,
        &mut double_diags,
        |_, _, _| Err(WorldError::DatabaseLimit("overlay boom".into())),
        |_, _| Err(WorldError::DatabaseLimit("raw fallback boom".into())),
    )
    .expect_err("double CDB load failure must fail cleanly");
    assert!(matches!(double_err, NativeSavDecodeError::CorruptCdb(_)));
    let codes: Vec<&str> = double_diags.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        codes,
        vec![
            "NATIVE_SAV_CDB_OVERLAY_FALLBACK",
            "NATIVE_SAV_CDB_LOAD_FAILED"
        ]
    );
    assert!(double_diags[1].message.contains("raw fallback boom"));

    // 3. Unrelated non-native garbage emits zero spurious CDB diagnostics.
    let mut garbage_diags = Vec::new();
    let garbage_err = decode_native_sav_with_diagnostics(
        b"not a native sav file at all",
        &DatabaseBank::default(),
        TextEncoding::Auto,
        &mut garbage_diags,
    )
    .expect_err("garbage must be rejected");
    assert_eq!(garbage_err, NativeSavDecodeError::NotNativeOrInvalid);
    assert!(garbage_diags.is_empty());
}

#[test]
fn op220_import_and_direct_slot_load_propagate_corrupt_cdb_diagnostics() {
    let (mut engine, mut assets, _valid_sav, corrupt_cdb_sav) = build_valid_and_corrupt_cdb_savs();
    let parse_opts = ParseOptions::default();
    let game_config = parse_game(
        &assets.read_bytes("BasicData/Game.dat").unwrap(),
        &parse_opts,
    )
    .unwrap();
    let tilesets = parse_tilesets(
        &assets.read_bytes("BasicData/TileSetData.dat").unwrap(),
        &parse_opts,
    )
    .unwrap();

    // 1. `import_native_sav_to_snapshot` returns `CorruptCdb(diags)` carrying `NATIVE_SAV_CDB_LOAD_FAILED`.
    let ctx = NativeSavImportCtx {
        game_identity: &engine.game_identity,
        parse_opts: &parse_opts,
        game_config: &game_config,
        tilesets: &tilesets,
        viewport: engine.viewport,
        base_screen_scale: 1,
        boot_static_databases: &engine.world.databases,
        vm_config: VmConfig::default(),
        text_encoding: TextEncoding::Utf8,
        text_hook: None,
    };
    match import_native_sav_to_snapshot(&corrupt_cdb_sav, &ctx, &mut assets).unwrap() {
        NativeSavImportOutcome::CorruptCdb(diags) => {
            assert!(
                diags.iter().any(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED"),
                "expected NATIVE_SAV_CDB_LOAD_FAILED in {diags:?}"
            );
        }
        _ => panic!("expected NativeSavImportOutcome::CorruptCdb"),
    }

    // 2. `op=220` Load via `WolfEngine::step_tick` surfaces `NATIVE_SAV_CDB_LOAD_FAILED` in `TickOutput.diagnostics`.
    let mut saves = InMemorySaveStore::new();
    saves.write_slot(1, &corrupt_cdb_sav).unwrap();
    engine.library.register_program(
        ProgramId::Common(70),
        "LoadCorruptCdb",
        vec![make_cmd(220, vec![1, 1])],
    );
    engine
        .vm
        .spawn_main_if_idle(
            ProgramId::Common(70),
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    let out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED"),
        "op=220 load must surface NATIVE_SAV_CDB_LOAD_FAILED in TickOutput.diagnostics: {:?}",
        out.diagnostics
    );

    // 3. Direct `load_from_save_slot_with_assets` returns `CorruptSnapshot` naming `NATIVE_SAV_CDB_LOAD_FAILED`.
    let load_err = engine
        .load_from_save_slot_with_assets(&saves, &SaveSlotRef::Numbered(1), &mut assets)
        .expect_err("direct slot load must reject corrupt Sec 7 CDB");
    assert!(
        matches!(load_err, EngineError::Save(SaveError::CorruptSnapshot(ref msg)) if msg.contains("NATIVE_SAV_CDB_LOAD_FAILED")),
        "expected CorruptSnapshot naming NATIVE_SAV_CDB_LOAD_FAILED, got {load_err:?}"
    );
    assert!(
        engine
            .world
            .pending_compat_diagnostics
            .iter()
            .any(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED")
    );
}

#[test]
fn op221_and_op222_propagate_corrupt_cdb_diagnostics_across_uncached_cached_and_vfs_paths() {
    let (mut engine, mut assets, _valid_sav, corrupt_cdb_sav) = build_valid_and_corrupt_cdb_savs();
    let mut saves = InMemorySaveStore::new();
    saves.write_slot(1, &corrupt_cdb_sav).unwrap();

    // 1. `op=221` uncached records `NATIVE_SAV_CDB_LOAD_FAILED` on `world.pending_compat_diagnostics`.
    let cmd_221 = make_cmd(221, vec![2_000_000, 1, 2_000_001, 0]);
    execute_read_save_var_221_with_assets(
        &cmd_221,
        &mut engine.world,
        VarContext::default(),
        Some(&saves),
        Some(&mut assets),
        &engine.game_identity,
        None,
    )
    .unwrap();
    assert!(
        engine
            .world
            .pending_compat_diagnostics
            .iter()
            .any(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED"),
        "uncached op=221 must propagate NATIVE_SAV_CDB_LOAD_FAILED"
    );

    // 2. `op=221` cached via `SaveReadCache` records `NATIVE_SAV_CDB_LOAD_FAILED` on both miss & hit.
    engine.world.pending_compat_diagnostics.clear();
    let mut cache = SaveReadCache::new();
    cache.begin_tick();
    execute_read_save_var_221_with_assets(
        &cmd_221,
        &mut engine.world,
        VarContext::default(),
        Some(&saves),
        Some(&mut assets),
        &engine.game_identity,
        Some(&mut cache),
    )
    .unwrap();
    assert!(
        engine
            .world
            .pending_compat_diagnostics
            .iter()
            .any(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED"),
        "cached op=221 miss must propagate NATIVE_SAV_CDB_LOAD_FAILED"
    );
    engine.world.pending_compat_diagnostics.clear();
    execute_read_save_var_221_with_assets(
        &cmd_221,
        &mut engine.world,
        VarContext::default(),
        Some(&saves),
        Some(&mut assets),
        &engine.game_identity,
        Some(&mut cache),
    )
    .unwrap();
    assert!(
        engine
            .world
            .pending_compat_diagnostics
            .iter()
            .any(|d| d.code == "NATIVE_SAV_CDB_LOAD_FAILED"),
        "cached op=221 hit must continue propagating NATIVE_SAV_CDB_LOAD_FAILED"
    );
    cache.end_tick();

    // 3. `op=222` on existing `SaveStore` native `.sav` with corrupt CDB returns `CorruptSnapshot`.
    let cmd_222_slot1 = make_cmd(222, vec![42, 1, 2_000_001, 0]);
    let err_store = execute_write_save_var_222_with_assets(
        &cmd_222_slot1,
        &engine.world,
        VarContext::default(),
        Some(&mut saves),
        Some(&mut assets),
        &engine.game_identity,
        None,
    )
    .expect_err("op=222 must report corrupt CDB in SaveStore slot");
    assert!(
        matches!(err_store, SaveError::CorruptSnapshot(ref msg) if msg.contains("NATIVE_SAV_CDB_LOAD_FAILED")),
        "expected CorruptSnapshot naming NATIVE_SAV_CDB_LOAD_FAILED, got {err_store:?}"
    );

    // 4. `op=222` copy-on-write against a pre-bundled VFS native `.sav` with corrupt CDB also
    //    returns `CorruptSnapshot` instead of silently overwriting with a blank shell.
    assets.insert_file("Save/SaveData02.sav", corrupt_cdb_sav);
    let cmd_222_slot2 = make_cmd(222, vec![42, 2, 2_000_001, 0]);
    let err_vfs = execute_write_save_var_222_with_assets(
        &cmd_222_slot2,
        &engine.world,
        VarContext::default(),
        Some(&mut saves),
        Some(&mut assets),
        &engine.game_identity,
        None,
    )
    .expect_err("op=222 must report corrupt CDB in VFS COW source");
    assert!(
        matches!(err_vfs, SaveError::CorruptSnapshot(ref msg) if msg.contains("NATIVE_SAV_CDB_LOAD_FAILED")),
        "expected CorruptSnapshot naming NATIVE_SAV_CDB_LOAD_FAILED for VFS COW, got {err_vfs:?}"
    );
}
