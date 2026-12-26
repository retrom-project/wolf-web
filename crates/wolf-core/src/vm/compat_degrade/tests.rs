//! Unit tests for Compat-mode fault risk classification (`classify_fault_risk` and
//! `classify_compat_opcode_error`), ensuring every enumerated cosmetic, pure missing-asset,
//! and control-flow/data `LogicHazard` fault code maps to its expected tier.

use super::{
    CompatDegradeRisk, classify_compat_opcode_error, classify_diagnostic_risk, classify_fault_risk,
};
use crate::host::HostError;
use crate::picture::PictureError;
use crate::save::SaveError;
use crate::scene::SceneError;
use crate::vm::VmError;
use crate::world::WorldError;

#[test]
fn classify_fault_risk_covers_all_cosmetic_codes() {
    for code in [
        "OPTIONAL_EXTERNAL_OPCODE",
        "UNSUPPORTED_290_SUBMODE",
        "UNSUPPORTED_MAP_EFFECT_MODE",
        "UNSUPPORTED_TRANSITION_KIND",
    ] {
        assert_eq!(
            classify_fault_risk(code),
            CompatDegradeRisk::Cosmetic,
            "expected Cosmetic for {code}"
        );
    }
}

#[test]
fn classify_fault_risk_covers_all_pure_missing_asset_codes() {
    for code in [
        "MISSING_PICTURE_ASSET",
        "MISSING_AUDIO_ASSET",
        "MISSING_SCENE_IMAGE",
        "MISSING_TRANSITION_MASK",
        "MISSING_FONT",
        "MISSING_INLINE_ICON",
        "MISSING_INLINE_IMAGE",
        "NATIVE_SAV_MISSING_PICTURE_ASSET",
        "WORLD_MISSING_MEDIA_ASSET",
    ] {
        assert_eq!(
            classify_fault_risk(code),
            CompatDegradeRisk::AssetMissing,
            "expected AssetMissing for {code}"
        );
        assert_eq!(
            classify_diagnostic_risk(code),
            CompatDegradeRisk::AssetMissing,
            "expected classify_diagnostic_risk AssetMissing for {code}"
        );
    }
}

#[test]
fn classify_fault_risk_keeps_control_flow_data_and_persistence_missing_codes_as_logic_hazard() {
    for code in [
        "MISSING_PROGRAM",
        "MISSING_COMMON_EVENT",
        "MISSING_MAP_EVENT_PAGE",
        "IMPORT_DATABASE_MISSING_CSV",
        "XY_256_MISSING_CSV",
        "PRO_1000_COPY_MISSING_SOURCE",
        "SAVE_SLOT_MISSING",
        "MISSING_SAVE_STORE",
        "MISSING_TILE_BUFFER",
    ] {
        assert_eq!(
            classify_fault_risk(code),
            CompatDegradeRisk::LogicHazard,
            "expected LogicHazard for control-flow/data missing code {code}"
        );
    }
}

#[test]
fn classify_fault_risk_defaults_unenumerated_faults_to_logic_hazard() {
    for code in [
        "UNSUPPORTED_OPCODE",
        "STRUCTURAL_BLOCK_ERROR",
        "UNSUPPORTED_ROUTE_OPCODE",
        "UNSUPPORTED_PARTY_MODE",
        "UNRESOLVED_LABEL",
        "UNKNOWN_FUTURE_FAULT",
    ] {
        assert_eq!(
            classify_fault_risk(code),
            CompatDegradeRisk::LogicHazard,
            "expected conservative LogicHazard fallback for {code}"
        );
    }
}

#[test]
fn classify_compat_opcode_error_delegates_strict_fault_and_preserves_hard_caps() {
    let scene_img = VmError::StrictFault {
        code: "MISSING_SCENE_IMAGE".to_owned(),
        message: "missing tile".to_owned(),
        source_context: None,
    };
    let deg = classify_compat_opcode_error(150, &scene_img).expect("recoverable");
    assert_eq!(deg.risk, CompatDegradeRisk::AssetMissing);
    assert_eq!(deg.code, "MISSING_SCENE_IMAGE");

    let csv = VmError::StrictFault {
        code: "IMPORT_DATABASE_MISSING_CSV".to_owned(),
        message: "missing csv".to_owned(),
        source_context: None,
    };
    let deg_csv = classify_compat_opcode_error(251, &csv).expect("recoverable");
    assert_eq!(deg_csv.risk, CompatDegradeRisk::LogicHazard);

    let pic_missing = VmError::Picture(PictureError::AssetLookup("Picture/foo.png".into()));
    let deg_pic = classify_compat_opcode_error(150, &pic_missing).expect("recoverable");
    assert_eq!(deg_pic.risk, CompatDegradeRisk::AssetMissing);

    let world_missing_media = VmError::World(WorldError::Host(HostError::NotFound(
        "Picture/mask.png".into(),
    )));
    let deg_media = classify_compat_opcode_error(150, &world_missing_media).expect("recoverable");
    assert_eq!(deg_media.code, "WORLD_MISSING_MEDIA_ASSET");
    assert_eq!(deg_media.risk, CompatDegradeRisk::AssetMissing);
    assert_eq!(
        classify_diagnostic_risk(&deg_media.code),
        CompatDegradeRisk::AssetMissing
    );

    let world_missing_csv = VmError::World(WorldError::Host(HostError::NotFound("x.csv".into())));
    let deg_world = classify_compat_opcode_error(256, &world_missing_csv).expect("recoverable");
    assert_eq!(deg_world.code, "WORLD_COMPAT_DEGRADED");
    assert_eq!(deg_world.risk, CompatDegradeRisk::LogicHazard);
    assert_eq!(
        classify_diagnostic_risk(&deg_world.code),
        CompatDegradeRisk::LogicHazard
    );

    let save_missing = VmError::Save(SaveError::MissingOrForeignSlot("slot1".into()));
    let deg_save = classify_compat_opcode_error(220, &save_missing).expect("recoverable");
    assert_eq!(deg_save.risk, CompatDegradeRisk::LogicHazard);

    let tile_missing = VmError::Scene(SceneError::MissingTileBuffer);
    let deg_tile = classify_compat_opcode_error(242, &tile_missing).expect("recoverable");
    assert_eq!(deg_tile.risk, CompatDegradeRisk::LogicHazard);

    assert!(classify_compat_opcode_error(210, &VmError::CallDepthExceeded(128)).is_none());
    assert!(classify_compat_opcode_error(170, &VmError::LoopDepthExceeded(64)).is_none());
    assert!(classify_compat_opcode_error(210, &VmError::FiberLimitExceeded(256)).is_none());
}

#[test]
fn classify_world_host_not_found_distinguishes_media_opcodes_from_data_opcodes() {
    let not_found = VmError::World(WorldError::Host(HostError::NotFound("missing.dat".into())));

    // Pure visual/audio/font/mask presentation opcodes -> WORLD_MISSING_MEDIA_ASSET (AssetMissing).
    for opcode in [101, 102, 140, 150, 151, 160, 161, 162, 280, 290] {
        let deg = classify_compat_opcode_error(opcode, &not_found).expect("recoverable");
        assert_eq!(
            deg.code, "WORLD_MISSING_MEDIA_ASSET",
            "media opcode {opcode} HostError::NotFound should emit WORLD_MISSING_MEDIA_ASSET"
        );
        assert_eq!(
            deg.risk,
            CompatDegradeRisk::AssetMissing,
            "media opcode {opcode} HostError::NotFound should classify as AssetMissing"
        );
        assert_eq!(
            classify_diagnostic_risk(&deg.code),
            CompatDegradeRisk::AssetMissing,
            "downstream classify_diagnostic_risk must preserve AssetMissing for {opcode}"
        );
    }

    // Data/file/CSV/script/save/map opcodes -> WORLD_COMPAT_DEGRADED (LogicHazard).
    for opcode in [
        122, 130, 210, 220, 221, 222, 241, 250, 251, 252, 255, 256, 257, 300, 1000,
    ] {
        let deg = classify_compat_opcode_error(opcode, &not_found).expect("recoverable");
        assert_eq!(
            deg.code, "WORLD_COMPAT_DEGRADED",
            "data/script opcode {opcode} HostError::NotFound must stay WORLD_COMPAT_DEGRADED"
        );
        assert_eq!(
            deg.risk,
            CompatDegradeRisk::LogicHazard,
            "data/script opcode {opcode} HostError::NotFound must classify as LogicHazard"
        );
        assert_eq!(
            classify_diagnostic_risk(&deg.code),
            CompatDegradeRisk::LogicHazard,
            "downstream classify_diagnostic_risk must preserve LogicHazard for {opcode}"
        );
    }

    // Non-NotFound WorldError on a media opcode still classifies as WORLD_COMPAT_DEGRADED (LogicHazard).
    let db_err = VmError::World(WorldError::DatabaseLimit("overflow".into()));
    let deg_db = classify_compat_opcode_error(150, &db_err).expect("recoverable");
    assert_eq!(deg_db.code, "WORLD_COMPAT_DEGRADED");
    assert_eq!(deg_db.risk, CompatDegradeRisk::LogicHazard);
}
