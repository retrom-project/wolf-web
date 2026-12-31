use super::*;

#[test]
fn save_export_import_revision_and_acknowledge_semantics() {
    let mut store = WebSaveStore::new("game:test-scope");
    assert_eq!(
        store.status(),
        SaveStatus {
            progress: false,
            revision: "0".into(),
            changed: false,
        }
    );

    // Global settings alone do not enable progress export.
    store
        .write_named("Save/CommonData.sav", b"settings-v1")
        .unwrap();
    assert!(!store.status().progress);
    assert!(store.status().changed);
    assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

    // Identical rewrite is a no-op and does not advance revision.
    assert!(
        !store
            .write_file("save/commondata.sav", b"settings-v1")
            .unwrap()
    );
    assert_eq!(store.status().revision, "1");

    // Writing a gameplay slot enables progress export.
    store.write_slot(2, b"slot-two-payload").unwrap();
    store.write_slot(1, b"slot-one-payload").unwrap();
    assert_eq!(store.list_slots().unwrap(), vec![1, 2]);
    assert!(store.status().progress);
    assert_eq!(store.status().revision, "3");

    let exported = store.export().unwrap();
    assert_eq!(exported.revision, "3");
    assert!(!exported.screenshot_unchanged);
    assert_eq!(exported.snapshot.format, WOLF_SAVE_FORMAT);
    assert_eq!(exported.snapshot.version, WOLF_SAVE_VERSION);
    let paths: Vec<&str> = exported
        .snapshot
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(
        paths,
        vec![
            "save/commondata.sav",
            "save/savedata01.sav",
            "save/savedata02.sav",
        ]
    );

    // Write a newer change BEFORE acknowledging revision 3 -> ack("3") must NOT clear changed!
    store
        .write_named("Save/CommonData.sav", b"settings-v2")
        .unwrap();
    assert_eq!(store.status().revision, "4");
    store.acknowledge("3");
    assert!(
        store.status().changed,
        "stale ack must not clear newer revision"
    );

    // Exporting revision 4 sees unchanged slot_revision (only settings changed after acked slot rev).
    let exported2 = store.export().unwrap();
    assert_eq!(exported2.revision, "4");
    assert!(exported2.screenshot_unchanged);
    store.acknowledge("4");
    assert!(!store.status().changed);

    // Round-trip restore via JSON.
    let json = serde_json::to_string(&exported2.snapshot).unwrap();
    let restored = WebSaveStore::from_snapshot_json("game:test-scope", &json).unwrap();
    assert!(!restored.status().changed);
    assert!(restored.status().progress);
    assert_eq!(
        restored.read_slot(1).unwrap().as_deref(),
        Some(&b"slot-one-payload"[..])
    );
    assert_eq!(
        restored
            .read_named("Save/CommonData.sav")
            .unwrap()
            .as_deref(),
        Some(&b"settings-v2"[..])
    );
}

#[test]
fn unsafe_paths_and_corrupt_snapshots_are_rejected() {
    for bad in [
        "",
        "/save/a.sav",
        "save/a.sav/",
        "save/../secret.sav",
        "save/./a.sav",
        "save\\a.sav",
        "C:a.sav",
        "save/a\0b.sav",
        "BasicData/Game.dat",
        "BasicData/.dat",
        "Data/BasicData/.dat",
        "Data/BasicData/SysDatabase.dat",
        ".project",
        "Save/.project",
        "Save/DataBase.project",
    ] {
        assert!(
            normalize_save_path(bad).is_err(),
            "expected invalid path error for {bad:?}"
        );
    }

    // #98: unified SaveStore key contract — no forced `save/` prefix, no phantom slots,
    // and reading protected paths returns Ok(None) rather than erroring.
    let mut web_store = WebSaveStore::new("game:contract");
    web_store
        .write_named("Data/3DObj/M_MAP.png", b"png")
        .unwrap();
    assert_eq!(
        web_store.list_named().unwrap(),
        vec!["data/3dobj/m_map.png".to_owned()]
    );
    web_store
        .write_named("foo/SaveData01.sav", b"not-a-slot")
        .unwrap();
    assert!(
        web_store.list_slots().unwrap().is_empty(),
        "nested foo/savedata01.sav must not report phantom slot 1"
    );
    assert_eq!(web_store.read_named("BasicData/Game.dat").unwrap(), None);
    assert!(web_store.write_named("BasicData/.dat", b"x").is_err());
    assert!(web_store.write_named("Save/.project", b"x").is_err());

    // Scope mismatch and non-canonical base64 must be rejected.
    let bad_scope = SaveSnapshot {
        format: WOLF_SAVE_FORMAT.into(),
        version: WOLF_SAVE_VERSION,
        scope: "wrong".into(),
        files: vec![],
    };
    assert!(WebSaveStore::from_snapshot("right", &bad_scope).is_err());
    assert!(base64_decode_canonical("AB==").is_err()); // non-zero padding bits
    assert!(base64_decode_canonical("abc").is_err());
}

#[test]
fn slot_zero_savedata_and_custom_named_sav_enable_progress_export() {
    // Slot 0 (`Save/SaveData`) enables progress export.
    let mut slot0_store = WebSaveStore::new("scope:slot0");
    slot0_store
        .write_named("Save/SaveData", b"WLFWEB01-slot0")
        .unwrap();
    assert!(slot0_store.status().progress);
    assert!(slot0_store.status().changed);
    let exp0 = slot0_store.export().unwrap();
    assert_eq!(exp0.snapshot.files[0].path, "save/savedata");

    // Custom string-named `*.sav` (WOLF `220 [0, S[x]]`) enables progress export.
    let mut custom_store = WebSaveStore::new("scope:custom");
    custom_store
        .write_named("Save/slot_a.sav", b"WLFWEB01-custom")
        .unwrap();
    assert!(custom_store.status().progress);
    let exp_custom = custom_store.export().unwrap();
    assert_eq!(exp_custom.snapshot.files[0].path, "save/slot_a.sav");

    // Settings `.sav` files still remain non-progress.
    assert!(!is_progress_save("save/commondata.sav", b"settings"));
    assert!(!is_progress_save("save/system.sav", b"settings"));
    assert!(!is_progress_save("save/config.sav", b"settings"));
    assert!(!is_progress_save("save/savedata", b""));
}

#[test]
fn wolf_system_snapshot_promotes_after_mutation_and_restores_as_progress() {
    let mut boot_payload = b"WLFWEB01".to_vec();
    boot_payload.extend_from_slice(&[b'0'; 80]);
    let mut updated_payload = b"WLFWEB01".to_vec();
    updated_payload.extend_from_slice(&[b'1'; 80]);

    let mut store = WebSaveStore::new("scope:sys-snap");
    // (a) Initial boot write to `Save/System.sav` acts as baseline -> progress remains false.
    store.write_named("Save/System.sav", &boot_payload).unwrap();
    assert!(!store.status().progress);
    assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

    // Identical rewrite does not promote progress.
    assert!(!store.write_file("save/system.sav", &boot_payload).unwrap());
    assert!(!store.status().progress);

    // (b) Subsequent content-changing `WLFWEB01` write flips progress = true and exports.
    store
        .write_named("Save/System.sav", &updated_payload)
        .unwrap();
    assert!(store.status().progress);
    let exported = store.export().unwrap();
    assert!(!exported.screenshot_unchanged);
    assert_eq!(exported.snapshot.files[0].path, "save/system.sav");

    // Restoring a snapshot containing a `WLFWEB01` system snapshot keeps progress = true.
    let json = serde_json::to_string(&exported.snapshot).unwrap();
    let restored = WebSaveStore::from_snapshot_json("scope:sys-snap", &json).unwrap();
    assert!(restored.status().progress);
    assert!(!restored.status().changed);

    // (c) Non-`WLFWEB01` or config/settings `.sav` files never promote even after mutation.
    let mut cfg_store = WebSaveStore::new("scope:cfg-only");
    cfg_store
        .write_named("Save/config.sav", &boot_payload)
        .unwrap();
    cfg_store
        .write_named("Save/config.sav", &updated_payload)
        .unwrap();
    assert!(!cfg_store.status().progress);

    cfg_store
        .write_named("Save/settings.sav", &boot_payload)
        .unwrap();
    cfg_store
        .write_named("Save/settings.sav", &updated_payload)
        .unwrap();
    assert!(!cfg_store.status().progress);

    cfg_store
        .write_named("Save/System.sav", b"tiny-cfg-1")
        .unwrap();
    cfg_store
        .write_named("Save/System.sav", b"tiny-cfg-2")
        .unwrap();
    assert!(!cfg_store.status().progress);

    // (d) Passive boot baseline phase keeps repeated boot-time patches non-progress
    // until user interaction occurs, then promotes on the next gameplay mutation.
    let mut boot_patch = b"WLFWEB01".to_vec();
    boot_patch.extend_from_slice(&[b'2'; 80]);
    let mut passive = WebSaveStore::new("scope:passive-boot");
    passive.set_boot_baseline_phase(true);
    passive
        .write_named("Save/System.sav", &boot_payload)
        .unwrap();
    passive.write_named("Save/System.sav", &boot_patch).unwrap();
    assert!(!passive.status().progress);

    passive.note_user_interaction();
    passive
        .write_named("Save/System.sav", &updated_payload)
        .unwrap();
    assert!(passive.status().progress);
}

#[test]
fn passive_boot_writes_and_settings_slots_do_not_create_spurious_progress() {
    // 1. Settings / global slots (`opption.sav`, `option*.sav`, `savedata99.sav`) never
    //    flip `progress = true`, even after user interaction.
    for path in [
        "save/opption.sav",
        "save/opption.dat",
        "save/option.sav",
        "save/option.dat",
        "save/optiondata.sav",
        "save/options.sav",
        "save/savedata99.sav",
    ] {
        assert!(
            !is_progress_save(path, b"WLFWEB01-settings-payload"),
            "expected {path} to be non-progress"
        );
    }
    // Real gameplay slots (`savedata`, `savedata00..98.sav`, `quicksave.sav`) remain progress.
    for path in [
        "save/savedata",
        "save/savedata00.sav",
        "save/savedata01.sav",
        "save/savedata98.sav",
        "save/quicksave.sav",
    ] {
        assert!(
            is_progress_save(path, b"WLFWEB01-slot-payload"),
            "expected {path} to be progress"
        );
    }

    // 2. Passive boot writing `opption.sav`, `savedata99.sav`, AND an arbitrary custom
    //    `boot_init.sav` while `boot_baseline_phase == true` must keep `progress == false`.
    let mut store = WebSaveStore::new("scope:passive-boot-generic");
    store.set_boot_baseline_phase(true);
    store
        .write_named("Save/opption.sav", b"misao-opt-v1")
        .unwrap();
    store.write_slot(99, b"global-clear-v1").unwrap();
    store
        .write_named("Save/boot_init.sav", b"passive-init-v1")
        .unwrap();
    assert!(!store.status().progress);
    assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

    // 3. Merely interacting (or updating settings files after interaction) must STILL keep
    //    `progress == false`!
    store.note_user_interaction();
    assert!(!store.status().progress);
    store
        .write_named("Save/opption.sav", b"misao-opt-v2")
        .unwrap();
    store.write_slot(99, b"global-clear-v2").unwrap();
    assert!(!store.status().progress);
    assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

    // 4. Genuine gameplay slot save flips `progress = true`, and exported snapshots retain
    //    both gameplay and settings/global files for round-trip restore.
    store.write_slot(1, b"player-slot-1").unwrap();
    assert!(store.status().progress);
    let exported = store.export().unwrap();
    assert!(!exported.screenshot_unchanged);
    let paths: Vec<&str> = exported
        .snapshot
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(
        paths,
        vec![
            "save/boot_init.sav",
            "save/opption.sav",
            "save/savedata01.sav",
            "save/savedata99.sav",
        ]
    );

    let restored =
        WebSaveStore::from_snapshot("scope:passive-boot-generic", &exported.snapshot).unwrap();
    assert!(restored.status().progress);
    assert_eq!(
        restored.read_named("Save/opption.sav").unwrap().as_deref(),
        Some(&b"misao-opt-v2"[..])
    );
    assert_eq!(
        restored.read_slot(99).unwrap().as_deref(),
        Some(&b"global-clear-v2"[..])
    );
    assert_eq!(
        restored.read_slot(1).unwrap().as_deref(),
        Some(&b"player-slot-1"[..])
    );

    // 5. A non-settings file written during passive boot only promotes once genuinely mutated
    //    AFTER user interaction.
    let mut custom_boot = WebSaveStore::new("scope:custom-boot");
    custom_boot.set_boot_baseline_phase(true);
    custom_boot
        .write_named("Save/autosave.sav", b"boot-empty")
        .unwrap();
    assert!(!custom_boot.status().progress);
    custom_boot.note_user_interaction();
    assert!(!custom_boot.status().progress);
    // Identical rewrite after interaction is a no-op -> still non-progress.
    assert!(
        !custom_boot
            .write_file("save/autosave.sav", b"boot-empty")
            .unwrap()
    );
    assert!(!custom_boot.status().progress);
    // Real content change after interaction promotes it to gameplay progress.
    custom_boot
        .write_named("Save/autosave.sav", b"chapter-1-progress")
        .unwrap();
    assert!(custom_boot.status().progress);
}

#[test]
fn wave12_op222_variable_patch_only_system_sav_never_promotes_progress() {
    let make_wlfweb_json = |tick_count: u64,
                            variable_patch_only: Option<bool>,
                            has_scene: bool,
                            tag: &str| {
        let vpo = match variable_patch_only {
            Some(true) => ",\"variable_patch_only\":true",
            Some(false) => ",\"variable_patch_only\":false",
            None => "",
        };
        let scene = if has_scene { "{\"map_id\":1}" } else { "null" };
        format!(
            "WLFWEB01{{\"header\":{{\"format_version\":1,\"game_identity\":\"Zettai\",\"map_id\":0,\"tick_count\":{tick_count},\"player_tile\":[0,0]{vpo}}},\"world\":{{\"tag\":\"{tag}\"}},\"scene\":{scene}}}"
        )
        .into_bytes()
    };

    // 1. Exact `絶体絶命少女` (`0889e300`) flow:
    //    - Boot (`boot_baseline_phase = true`): `CE#317` `op=222` creates fresh `Save/System.sav`
    //      shell (`variable_patch_only: true`, `tick_count: 0`, `scene: null`).
    //    - Player interacts (`note_user_interaction()`) and opens menu without saving.
    //    - Gameplay: `CE#253` `op=222` mutates `Save/System.sav` (still `variable_patch_only: true`).
    //    Must stay `progress == false`, `slot_revision == 0`, and refuse export (`NoProgressSave`).
    let mut store = WebSaveStore::new("scope:zettai");
    store.set_boot_baseline_phase(true);
    let boot_222 = make_wlfweb_json(0, Some(true), false, "boot");
    store.write_named("Save/System.sav", &boot_222).unwrap();
    assert!(!is_wolf_system_snapshot("save/system.sav", &boot_222));
    assert!(!store.status().progress);

    store.note_user_interaction();
    let gameplay_222 = make_wlfweb_json(0, Some(true), false, "ce253-patch");
    store.write_named("Save/System.sav", &gameplay_222).unwrap();
    assert!(!is_wolf_system_snapshot("save/system.sav", &gameplay_222));
    assert!(!store.status().progress);
    assert_eq!(store.slot_revision, 0);
    assert!(matches!(store.export(), Err(WebHostError::NoProgressSave)));

    // 2. Legacy pre-Wave-12 `op=222` fresh shell (without `variable_patch_only` key,
    //    `tick_count: 0`, `scene: null`) ALSO stays non-progress!
    let legacy_222_a = make_wlfweb_json(0, None, false, "legacy-boot");
    let legacy_222_b = make_wlfweb_json(0, None, false, "legacy-patch");
    assert!(!is_wolf_system_snapshot("save/system.sav", &legacy_222_a));
    let mut legacy_store = WebSaveStore::new("scope:legacy-222");
    legacy_store.set_boot_baseline_phase(true);
    legacy_store
        .write_named("Save/System.sav", &legacy_222_a)
        .unwrap();
    legacy_store.note_user_interaction();
    legacy_store
        .write_named("Save/System.sav", &legacy_222_b)
        .unwrap();
    assert!(!legacy_store.status().progress);
    assert_eq!(legacy_store.slot_revision, 0);

    // 3. Genuine `op=220` full snapshot on `Save/System.sav` (`variable_patch_only: false`,
    //    `tick_count > 0`) DOES promote to gameplay progress and round-trips through restore.
    let full_sys_a = make_wlfweb_json(120, None, true, "full-1");
    let full_sys_b = make_wlfweb_json(240, Some(false), true, "full-2");
    assert!(is_wolf_system_snapshot("save/system.sav", &full_sys_a));
    assert!(is_wolf_system_snapshot("save/system.sav", &full_sys_b));
    store.write_named("Save/System.sav", &full_sys_b).unwrap();
    assert!(store.status().progress);
    let exported_sys = store.export().unwrap();
    let restored_sys = WebSaveStore::from_snapshot("scope:zettai", &exported_sys.snapshot).unwrap();
    assert!(restored_sys.status().progress);

    // 4. Real `SaveData01.sav` save alongside a `222`-patched `Save/System.sav` exports BOTH
    //    files (`progress == true`), and subsequent `222` patches to `System.sav` keep
    //    `screenshot_unchanged == true` (no spurious screenshot capture).
    let mut mixed = WebSaveStore::new("scope:mixed");
    mixed.set_boot_baseline_phase(true);
    mixed.write_named("Save/System.sav", &boot_222).unwrap();
    mixed.note_user_interaction();
    mixed.write_named("Save/System.sav", &gameplay_222).unwrap();
    assert!(!mixed.status().progress);

    let slot1 = make_wlfweb_json(300, None, true, "slot1-save");
    mixed.write_slot(1, &slot1).unwrap();
    assert!(mixed.status().progress);
    let exp1 = mixed.export().unwrap();
    assert!(!exp1.screenshot_unchanged);
    assert_eq!(exp1.snapshot.files.len(), 2);
    mixed.acknowledge(&exp1.revision);

    let gameplay_222_v2 = make_wlfweb_json(0, Some(true), false, "ce253-patch-v2");
    mixed
        .write_named("Save/System.sav", &gameplay_222_v2)
        .unwrap();
    let exp2 = mixed.export().unwrap();
    assert!(
        exp2.screenshot_unchanged,
        "222 variable-patch on System.sav must not mark screenshot changed"
    );

    // 5. Wave 13: `op=222` variable-patch-only shells NEVER flip `progress = true` even on
    //    numbered slots (e.g. `Drago Noka` slot 100 `SaveData100.sav`) or custom `.sav` files!
    let mut slot100_store = WebSaveStore::new("scope:drago-slot100");
    slot100_store.note_user_interaction();
    assert!(!is_progress_save("save/savedata100.sav", &gameplay_222));
    assert!(!is_progress_save("save/custom_flags.sav", &gameplay_222));
    assert!(!is_progress_save("save/savedata100.sav", &legacy_222_a));
    slot100_store.write_slot(100, &gameplay_222).unwrap();
    slot100_store
        .write_named("Save/custom_flags.sav", &gameplay_222_v2)
        .unwrap();
    assert!(!slot100_store.status().progress);
    assert_eq!(slot100_store.slot_revision, 0);
    assert!(matches!(
        slot100_store.export(),
        Err(WebHostError::NoProgressSave)
    ));

    // Genuine `op=220` full save on slot 1 flips `progress = true` and exports all files!
    assert!(is_progress_save("save/savedata01.sav", &slot1));
    slot100_store.write_slot(1, &slot1).unwrap();
    assert!(slot100_store.status().progress);
    let exp_all = slot100_store.export().unwrap();
    assert_eq!(exp_all.snapshot.files.len(), 3);
}

#[test]
fn wave13b_dot_save_extension_progress_vs_ver_save_non_progress() {
    let mut store = WebSaveStore::new("scope:wave13b-dot-save");
    store.note_user_interaction();

    // Full `WLFWEB01` gameplay payload.
    let mut full_save = Vec::from(WOLF_ENGINE_SNAPSHOT_MAGIC.as_slice());
    full_save.extend_from_slice(
        br#"{"header":{"tick_count":180,"variable_patch_only":false},"scene":{"map_id":1}}"#,
    );
    // Synthetic `op=222` variable-patch shell.
    let mut patch_222 = Vec::from(WOLF_ENGINE_SNAPSHOT_MAGIC.as_slice());
    patch_222.extend_from_slice(
        br#"{"header":{"tick_count":0,"variable_patch_only":true},"scene":null}"#,
    );

    // Version marker files (`save/ver.save` in GIA) and `222` shells stay non-progress.
    assert!(!is_progress_save("save/ver.save", &full_save));
    assert!(!is_progress_save("save/version.save", &full_save));
    assert!(!is_progress_save("save/quick.save", &patch_222));
    store.write_named("save/ver.save", &full_save).unwrap();
    store.write_named("save/quick.save", &patch_222).unwrap();
    assert!(!store.status().progress);

    // Real gameplay `.save` files (`save/quick.save`, `Save/QuickSave.save`) flip `progress = true`!
    assert!(is_progress_save("save/quick.save", &full_save));
    assert!(is_progress_save("save/quicksave.save", &full_save));
    store
        .write_named("Save/QuickSave.save", &full_save)
        .unwrap();
    assert!(store.status().progress);
    let exported = store.export().unwrap();
    assert_eq!(exported.snapshot.files.len(), 3);

    // Issue #16: custom non-.dat/.project files under Data/BasicData/ virtualize cleanly.
    store
        .write_named("Data/BasicData/DestinyDrive.program", b"custom-data")
        .unwrap();
    assert_eq!(
        store
            .read_named("Data/BasicData/DestinyDrive.program")
            .unwrap()
            .as_deref(),
        Some(&b"custom-data"[..])
    );

    // OWH-style `Save/Savedata01.dat` is recognized as progress (aligned with audit.rs).
    assert!(is_progress_save("save/savedata01.dat", &full_save));
    assert!(!is_progress_save("save/savedata01.dat", &patch_222));
}

#[test]
fn compressed_wlfweb01_system_sav_respects_variable_patch_only_guard() {
    use wolf_core::audio::AudioController;
    use wolf_core::picture::PictureManager;
    use wolf_core::save::{EngineSnapshot, SAVE_FORMAT_VERSION, SaveHeader, SaveOrigin};
    use wolf_core::vm::{Vm, VmConfig};
    use wolf_core::world::WorldState;

    let make_compressed = |tick_count: u64, variable_patch_only: bool| -> Vec<u8> {
        let snap = EngineSnapshot {
            header: SaveHeader {
                format_version: SAVE_FORMAT_VERSION,
                game_identity: "compressed-guard-test".into(),
                origin: SaveOrigin::WolfWeb,
                sav_title: None,
                map_id: 1,
                tick_count,
                player_tile: [1, 2],
                variable_patch_only,
            },
            world: WorldState::new(),
            vm: Vm::new(VmConfig::default()),
            scene: None,
            pictures: PictureManager::new(320, 240).unwrap(),
            audio: AudioController::new(),
        };
        let encoded = snap.encode().unwrap();
        assert_eq!(
            encoded.get(8),
            Some(&0x01),
            "expected WLFWEB01\\x01 compressed framing"
        );
        encoded
    };

    let patch_222 = make_compressed(0, true);
    let full_220 = make_compressed(120, false);

    // 1. Compressed `op=222` variable-patch-only shell never promotes System.sav or numbered slots.
    assert!(!is_wolf_system_snapshot("save/system.sav", &patch_222));
    assert!(!is_progress_save("save/system.sav", &patch_222));
    assert!(!is_progress_save("save/savedata100.sav", &patch_222));

    let mut store = WebSaveStore::new("scope:compressed-222");
    store.set_boot_baseline_phase(true);
    store.write_named("Save/System.sav", &patch_222).unwrap();
    store.note_user_interaction();
    store.write_named("Save/System.sav", &patch_222).unwrap();
    assert!(!store.status().progress);

    // 2. Corrupt compressed `WLFWEB01\x01` payload never promotes System.sav.
    let mut corrupt_z = b"WLFWEB01\x01".to_vec();
    corrupt_z.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef].repeat(20));
    assert!(!is_wolf_system_snapshot("save/system.sav", &corrupt_z));

    // 3. Genuine compressed `op=220` full snapshot on System.sav promotes after interaction.
    assert!(is_wolf_system_snapshot("save/system.sav", &full_220));
    store.write_named("Save/System.sav", &full_220).unwrap();
    assert!(store.status().progress);
    assert!(is_progress_save("save/savedata01.sav", &full_220));

    // 4. `Save/common.sav` & `Save/common.save` (e.g. YAMIKKO TROUBLEMAKER passive boot
    // `op=222` variable-patch shell) mirror `commondata.sav`: non-progress on passive boot /
    // `op=222` shell, while a genuine `op=220` full snapshot on `common.sav` promotes after input.
    assert!(!is_wolf_system_snapshot("save/common.sav", &patch_222));
    assert!(!is_progress_save("save/common.sav", &patch_222));
    assert!(!is_progress_save("save/common.save", &full_220));
    let mut common_store = WebSaveStore::new("scope:common-sav");
    common_store.set_boot_baseline_phase(true);
    common_store
        .write_named("Save/common.sav", &patch_222)
        .unwrap();
    assert!(!common_store.status().progress);
    common_store.note_user_interaction();
    common_store
        .write_named("Save/common.sav", &patch_222)
        .unwrap();
    assert!(!common_store.status().progress);
    assert!(is_wolf_system_snapshot("save/common.sav", &full_220));
    common_store
        .write_named("Save/common.sav", &full_220)
        .unwrap();
    assert!(common_store.status().progress);
}

#[test]
fn out_of_order_and_duplicate_acknowledge_never_regresses_slot_revision() {
    let mut store = WebSaveStore::new("scope:ack-order");

    // Write gameplay slot twice (rev=1/slot_rev=1, then rev=2/slot_rev=2) and export both.
    store.write_slot(1, b"slot-payload-v1").unwrap();
    let exp1 = store.export().unwrap();
    assert_eq!(exp1.revision, "1");
    assert!(!exp1.screenshot_unchanged);

    store.write_slot(1, b"slot-payload-v2").unwrap();
    let exp2 = store.export().unwrap();
    assert_eq!(exp2.revision, "2");
    assert!(!exp2.screenshot_unchanged);

    // Duplicate export of rev=2 must not bloat the queue or break acknowledgement tracking.
    let exp2_dup = store.export().unwrap();
    assert_eq!(exp2_dup.revision, "2");
    assert!(!exp2_dup.screenshot_unchanged);

    // Newer ACK(2) arrives FIRST.
    store.acknowledge(&exp2.revision);
    assert!(!store.status().changed);
    let exp_after_ack2 = store.export().unwrap();
    assert!(
        exp_after_ack2.screenshot_unchanged,
        "after ACK(2), slot_revision=2 is acknowledged"
    );

    // Stale ACK(1) arrives LATE out of order -> MUST NOT regress acknowledged_slot_revision from 2 to 1!
    store.acknowledge(&exp1.revision);
    assert!(!store.status().changed);
    let exp_after_stale_ack1 = store.export().unwrap();
    assert!(
        exp_after_stale_ack1.screenshot_unchanged,
        "late stale ACK(1) must never regress acknowledged_slot_revision back to 1"
    );

    // A non-progress settings update after out-of-order ACK(2)->ACK(1) must still keep screenshot_unchanged=true.
    store
        .write_named("Save/CommonData.sav", b"settings-after-stale-ack")
        .unwrap();
    let exp_settings = store.export().unwrap();
    assert!(
        exp_settings.screenshot_unchanged,
        "settings-only write after out-of-order ACK must still report screenshot_unchanged=true"
    );

    // A genuine new gameplay slot save advances slot_revision to 3 and requires a fresh thumbnail.
    store.write_slot(1, b"slot-payload-v3").unwrap();
    let exp3 = store.export().unwrap();
    assert!(!exp3.screenshot_unchanged);
}
