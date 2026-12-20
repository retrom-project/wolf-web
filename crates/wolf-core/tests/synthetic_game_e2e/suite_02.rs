use super::*;

fn build_cross_map_save_assets() -> (MemoryAssets, Vec<wolf_data::RawCommand>) {
    let mut assets = MemoryAssets::synthetic_game();

    // Build User DB (`BasicData/DataBase.dat`) with 2 tables:
    // - Table 0: unmodified boot table (row 0 = 100, "UNMODIFIED_USER_TABLE0_SENTINEL")
    // - Table 1: mutated before Save Slot 1 (row 0 = 200 -> 111)
    let udb = build_database(|body| {
        push_u32(body, 2);
        push_db_type(
            body,
            &[1000, 2000],
            &[(&[100], &["UNMODIFIED_USER_TABLE0_SENTINEL"])],
        );
        push_db_type(body, &[1000, 2000], &[(&[200], &["UserTable1"])]);
    });
    assets.files.insert("BasicData/DataBase.dat".into(), udb);

    // Map 1 Ev 0: calls Common 50 (`210 [500_050, 0]`), then on return writes V[77] = 42!
    let mut m1_ev0_cmds = Vec::new();
    push_cmd(&mut m1_ev0_cmds, 210, &[500_050, 0], 0, &[]);
    push_cmd(
        &mut m1_ev0_cmds,
        121,
        &[2_000_077, 42, 0, 0x04 | 0x08],
        0,
        &[],
    );
    let m1_ev0 = EventBuilder {
        id: 0,
        name: "CrossMapCaller".into(),
        x: 3,
        y: 2,
        pages: vec![PageBuilder {
            graphic: "CharaChip/shrine.png".into(),
            direction: 2,
            trigger: 0,
            cond_op: 0,
            cond_var: 0,
            cond_val: 0,
            commands_count: 2,
            commands_bytes: m1_ev0_cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map001.mps".into(),
        build_map_mps("Dungeon", 6, 5, &[m1_ev0]),
    );

    let mk = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let common50_cmds = vec![
        mk(130, vec![-1, 1, 2, 0, 0]),
        mk(220, vec![0, 1]),
        mk(180, vec![1]),
    ];
    (assets, common50_cmds)
}

#[test]
fn restore_snapshot_loads_cross_map_caller_frames_and_reverts_later_user_db_edits() {
    use wolf_core::arithmetic::{DatabaseAddress, DatabaseKind};
    use wolf_core::save::read_slot_bytes;
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::{DatabaseValue, VarContext};

    let (mut assets, common50_cmds) = build_cross_map_save_assets();
    let mut saves = InMemorySaveStore::new();
    let cfg = EngineConfig {
        execution_mode: ExecutionMode::Compat,
        ..EngineConfig::default()
    };
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, cfg.clone()).unwrap();
    engine.library.register_program(
        ProgramId::Common(50),
        "CrossMapAutoSave",
        common50_cmds.clone(),
    );

    // Load Map 1, mutate User table 1 (`200 -> 111`), and spawn Map 1 Ev 0 on Main!
    engine.load_map(1, [4, 4], None, &mut assets).unwrap();
    engine
        .world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(111),
        )
        .unwrap();
    engine
        .vm
        .spawn(
            FiberKind::Main,
            ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 0,
            },
            VarContext {
                map_id: Some(1),
                event_id: Some(0),
                common_event: None,
            },
            &engine.library,
        )
        .unwrap();

    // Step until Slot 1 is saved (after `130` transferred scene back to Map 0 while Map 1 Ev 0 is still on stack!)
    let empty = InputState::default();
    for _ in 0..3 {
        engine.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    let slot1_bytes = read_slot_bytes(&saves, &SaveSlotRef::Numbered(1))
        .unwrap()
        .expect("Slot 1 must be saved");
    assert!(
        !String::from_utf8_lossy(&slot1_bytes).contains("UNMODIFIED_USER_TABLE0_SENTINEL"),
        "unmodified User table 0 must not be serialized into Slot 1"
    );
    assert_eq!(engine.scene.as_ref().unwrap().map_id, 0);

    verify_cross_map_restore_and_resave(&mut assets, &mut saves, cfg, common50_cmds);
}

fn verify_cross_map_restore_and_resave(
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
    cfg: EngineConfig,
    common50_cmds: Vec<wolf_data::RawCommand>,
) {
    use wolf_core::arithmetic::{DatabaseAddress, DatabaseKind};
    use wolf_core::vm::ProgramId;
    use wolf_core::world::DatabaseValue;

    let empty = InputState::default();
    // Boot a FRESH engine (starts on Map 0 — Map 1 is NEVER loaded into `fresh.library`!)
    // Also mutate User table 0 (`100 -> 888`) and table 1 (`200 -> 222`) BEFORE restoring Slot 1.
    let mut fresh = WolfEngine::boot(assets, saves, cfg).unwrap();
    fresh
        .library
        .register_program(ProgramId::Common(50), "CrossMapAutoSave", common50_cmds);
    assert!(
        fresh
            .library
            .get(&ProgramId::MapPage {
                map_id: 1,
                event_id: 0,
                page_index: 0,
            })
            .is_none(),
        "fresh engine must not have Map 1 registered before restore"
    );
    fresh
        .world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(888),
        )
        .unwrap();
    fresh
        .world
        .databases
        .write_mutable(
            DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            },
            DatabaseValue::Number(222),
        )
        .unwrap();

    // Restore Slot 1 with assets -> official WOLF `220` Load clears Save-Menu/cross-map VM
    // fibers (`Sys[12]=0, Sys[13]=0, Sys[20]=-1`) while reverting User table 0 (`888 -> 100`)
    // and restoring User table 1 (`222 -> 111`) cleanly!
    fresh
        .load_from_save_slot_with_assets(saves, &SaveSlotRef::Numbered(1), assets)
        .unwrap();
    assert!(
        !fresh.vm.is_main_active(),
        "restore_snapshot_with_assets must clear active Save-Menu/event fibers per official WOLF spec"
    );
    assert_eq!(fresh.world.systems.number(12), 0);
    assert_eq!(fresh.world.systems.number(13), 0);
    assert_eq!(fresh.world.systems.number(20), -1);
    assert_eq!(
        fresh
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        100,
        "later User table 0 edit (888) must be cleanly reverted to boot baseline (100)"
    );
    assert_eq!(
        fresh
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            })
            .unwrap(),
        111
    );

    // Step fresh engine: cleared Save-Menu fiber does NOT execute Map 1 Ev 0's post-save tail (`V[77]` stays `0`).
    for _ in 0..3 {
        fresh.step_tick(&empty, assets, saves).unwrap();
    }
    assert_eq!(fresh.world.globals.number(77), 0);

    // Re-saving to Slot 2 preserves restored User table 1 (`111`) while still omitting User table 0!
    let slot2 = fresh.create_snapshot();
    let slot2_bytes = slot2.encode().unwrap();
    assert!(!String::from_utf8_lossy(&slot2_bytes).contains("UNMODIFIED_USER_TABLE0_SENTINEL"));
    wolf_core::save::save_snapshot(saves, &SaveSlotRef::Numbered(2), &slot2).unwrap();
    let mut fresh2 = WolfEngine::boot(assets, saves, EngineConfig::default()).unwrap();
    fresh2
        .load_from_save_slot(saves, &SaveSlotRef::Numbered(2))
        .unwrap();
    assert_eq!(
        fresh2
            .world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::User,
                type_id: 1,
                row: 0,
                field: 0,
            })
            .unwrap(),
        111
    );
}

#[test]
fn milestone6_e2e_sys8_font_custom_msg_window_offscreen_102_cull_and_125_decide() {
    // Customize synthetic 320x240 game: Map 0 autorun Ev 0 sets Sys[8]=10, Sys[1]=20, Sys[2]=178,
    // Sys[3]=-1000, Sys[4]=-1000, shows `@2\nHello Tiny` (custom pos, no fallback navy box,
    // font 10, Sys[0]=2), then shows off-screen `102` Choice (0 quads/overlays emitted, Sys[20] tracks 0 -> 1!).
    let mut assets = MemoryAssets::synthetic_game();
    assets.files.insert(
        "BasicData/Game.dat".into(),
        build_game_dat("M6UI", 320, 240),
    );

    let mut cmds = Vec::new();
    push_cmd(&mut cmds, 121, &[9_000_008, 10, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_001, 20, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_002, 178, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_003, -1000, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 121, &[9_000_004, -1000, 0, 0], 0, &[]);
    push_cmd(&mut cmds, 101, &[], 0, &["@2\nHello Tiny"]);
    push_cmd(&mut cmds, 102, &[0x02], 0, &["New", "Load"]);
    push_cmd(&mut cmds, 401, &[1], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_001, 1, 0, 0], 1, &[]);
    push_cmd(&mut cmds, 401, &[2], 0, &[]);
    push_cmd(&mut cmds, 121, &[2_000_001, 2, 0, 0], 1, &[]);
    push_cmd(&mut cmds, 499, &[], 0, &[]);

    let ev0 = EventBuilder {
        id: 0,
        name: "AutoUI".into(),
        x: 0,
        y: 0,
        pages: vec![PageBuilder {
            graphic: String::new(),
            direction: 2,
            trigger: 1, // Auto (fires while V[1] == 0 so selecting an option completes the event)
            cond_op: (2 << 4) | 1,
            cond_var: 2_000_001,
            cond_val: 0,
            commands_count: 12,
            commands_bytes: cmds,
        }],
    };
    assets.files.insert(
        "MapData/Map000.mps".into(),
        build_map_mps("UI", 10, 8, &[ev0]),
    );

    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    // Sys[20] must boot to -1 (no active choice)
    assert_eq!(eng.world.systems.number(20), -1);

    let empty = InputState::default();
    let t1 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    // Custom Sys[1,2]=(20,178), Sys[8]=10, @2 stripped into Sys[0]=2, Sys[12]=1, ZERO fallback navy box!
    // On open tick (frame 0), 0 chars are revealed yet so custom-positioned text emits no premature overlay.
    assert_eq!(eng.world.systems.number(0), 2);
    assert_eq!(eng.world.systems.number(12), 1);
    assert_eq!(eng.world.systems.number(13), 1);
    assert_eq!(
        t1.render_scene
            .quads
            .iter()
            .filter(|q| matches!(q.layer, RenderLayer::UiPicture(900_000..=900_009)))
            .count(),
        0,
        "custom Sys[1]/Sys[2] message must suppress fallback dark-navy box"
    );
    assert!(
        t1.render_scene
            .text_overlays
            .iter()
            .all(|o| o.picture_id != MESSAGE_OVERLAY_PICTURE_ID),
        "custom Sys[1]/Sys[2] message must omit empty text overlay before chars reveal"
    );
    // Step 4 ticks at default Sys[9]=120 (4 units/tick) -> "Hello Tiny" (10 chars) finishes
    // revealing AND immediately attaches to the following off-screen `102` Choice
    // (`Sys[12] == 1 && Sys[20] == 0`), keeping the message visible while culling choice quads!
    let mut t_revealed = t1;
    for _ in 0..4 {
        t_revealed = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    let msg_ov = t_revealed
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == MESSAGE_OVERLAY_PICTURE_ID)
        .unwrap();
    assert_eq!(msg_ov.font_size, 10);
    assert_eq!(msg_ov.text, "Hello Tiny");
    assert_eq!(msg_ov.rect[0] + msg_ov.runs[0].x as f32, 20.0);
    assert_eq!(msg_ov.rect[1] + msg_ov.runs[0].y as f32, 178.0);
    assert!(msg_ov.rect[0] + msg_ov.rect[2] <= 320.0);
    assert_eq!(eng.world.systems.number(12), 1);
    assert_eq!(eng.world.systems.number(20), 0);
    assert_eq!(
        t_revealed
            .render_scene
            .quads
            .iter()
            .filter(|q| matches!(q.layer, RenderLayer::UiPicture(900_100..=900_199)))
            .count(),
        0,
        "off-screen Sys[3]/Sys[4] 102 choice must emit zero quads"
    );
    assert!(
        t_revealed
            .render_scene
            .text_overlays
            .iter()
            .all(|o| o.picture_id > CHOICE_OVERLAY_PICTURE_ID_BASE),
        "off-screen 102 choice must emit zero text overlays"
    );

    // ArrowDown moves Sys[20] 0 -> 1, confirm picks option 2 (V[1] = 2) and clears BOTH Sys[12] -> 0 & Sys[20] -> -1
    let mut confirm = InputState::default();
    confirm.logical.buttons = 1;
    let mut down = InputState::default();
    down.logical.directions[0] = 2;
    eng.step_tick(&down, &mut assets, &mut saves).unwrap();
    assert_eq!(eng.world.systems.number(20), 1);
    eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    eng.step_tick(&confirm, &mut assets, &mut saves).unwrap();
    assert_eq!(eng.world.globals.number(1), 2);
    assert_eq!(eng.world.systems.number(12), 0);
    assert_eq!(eng.world.systems.number(20), -1);
}

#[test]
fn milestone6_wave2_e2e_transfer_preserves_player_graphic_sys_clock_and_key_labels() {
    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // 1. Boot defaults: Sys[15]=25, Sys[16]=15, Sys[77..=82] = 2026-01-01 00:00:00, SysS[1..=6] non-empty
    assert_eq!(eng.world.systems.number(15), 25);
    assert_eq!(eng.world.systems.number(16), 15);
    assert_eq!(eng.world.systems.number(77), 2026);
    assert_eq!(eng.world.systems.number(78), 1);
    assert_eq!(eng.world.systems.number(79), 1);
    assert_eq!(eng.world.systems.number(80), 0);
    assert_eq!(eng.world.systems.number(81), 0);
    assert_eq!(eng.world.systems.number(82), 0);
    assert_eq!(eng.world.systems.string(1), "Z");
    assert_eq!(eng.world.systems.string(2), "X");
    assert_eq!(eng.world.systems.string(3), "C");

    // Advance 60 ticks -> deterministic clock ticks 00:00:00 -> 00:00:01
    let empty = InputState::default();
    for _ in 0..60 {
        eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    }
    assert_eq!(eng.world.systems.number(82), 1);

    // 2. Customize player graphic + follower via `270` party command, then transfer to Map 1
    let party_p1 = wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode: 270,
        args: vec![2, 1],
        indent: 0,
        strings: vec![wolf_data::WolfString {
            span: wolf_data::Span::new(0, 0),
            raw: b"CharaChip/aki_custom.png".to_vec(),
            text: "CharaChip/aki_custom.png".into(),
            encoding: wolf_data::TextEncoding::Utf8,
        }],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let party_p2 = wolf_data::RawCommand {
        args: vec![2, 2],
        strings: vec![wolf_data::WolfString {
            span: wolf_data::Span::new(0, 0),
            raw: b"CharaChip/partner.png".to_vec(),
            text: "CharaChip/partner.png".into(),
            encoding: wolf_data::TextEncoding::Utf8,
        }],
        ..party_p1.clone()
    };
    {
        let sc = eng.scene.as_mut().unwrap();
        sc.execute_party_command(
            &party_p1,
            &eng.world,
            wolf_core::world::VarContext::default(),
        )
        .unwrap();
        sc.execute_party_command(
            &party_p2,
            &eng.world,
            wolf_core::world::VarContext::default(),
        )
        .unwrap();
    }

    // Transfer to Map 1 at half-tile [6, 8] facing UP (8)
    eng.load_map(1, [6, 8], Some(8), &mut assets).unwrap();
    let sc = eng.scene.as_ref().unwrap();
    assert_eq!(sc.player.graphic, "CharaChip/aki_custom.png");
    assert_eq!(sc.player.direction, 8);
    assert_eq!(sc.player.position, [6, 8]);
    let follower = sc
        .actor(-3)
        .expect("follower -3 must carry over across map transfer");
    assert_eq!(follower.graphic, "CharaChip/partner.png");
    assert_eq!(follower.position, [6, 8]);
}

fn wave3_raw_cmd(opcode: u32, args: Vec<i32>, strings: Vec<&str>) -> wolf_data::RawCommand {
    wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strings
            .into_iter()
            .map(|s| wolf_data::WolfString {
                span: wolf_data::Span::new(0, 0),
                raw: s.as_bytes().to_vec(),
                text: s.to_owned(),
                encoding: wolf_data::TextEncoding::Utf8,
            })
            .collect(),
        terminator: 0,
        movement: None,
        extension: None,
    }
}

#[test]
fn milestone6_wave3_e2e_222_autocreate_220_clear_fibers_and_font_slot_overrides() {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Clear initial Map 0 autorun so we drive Wave 3 CEs deterministically
    eng.world.globals.set_number(1, 1);
    eng.scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng.world, true)
        .unwrap();

    // 1. CE 30: writes V[8]=1 directly to ABSENT SaveData99.sav via `222`, then reads back via `221`
    eng.world.globals.set_number(50, 1);
    eng.library.register_program(
        ProgramId::Common(30),
        "TitleInitSettings",
        vec![
            wave3_raw_cmd(222, vec![2_000_050, 99, 2_000_008, 0], vec![]),
            wave3_raw_cmd(221, vec![2_000_051, 99, 2_000_008, 0], vec![]),
            wave3_raw_cmd(221, vec![2_000_052, 99, 9_000_024, 0], vec![]),
        ],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Common(30),
            VarContext {
                common_event: Some(30),
                ..VarContext::default()
            },
            &eng.library,
        )
        .unwrap();
    let out_settings = eng
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        out_settings.diagnostics.is_empty(),
        "222 on absent slot 99 must auto-create with ZERO diagnostics, got {:?}",
        out_settings.diagnostics
    );
    assert_eq!(eng.world.globals.number(51), 1);
    assert_eq!(eng.world.globals.number(52), 1);

    verify_wave3_save_menu_clear_and_parallel_respawn(&mut eng, &mut assets, &mut saves);
    verify_wave3_font_slot_overrides(&mut eng);
}

fn verify_wave3_save_menu_clear_and_parallel_respawn(
    eng: &mut WolfEngine,
    assets: &mut MemoryAssets,
    saves: &mut InMemorySaveStore,
) {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;
    use wolf_data::{CommonCondition, CommonEvent, CommonMetadata};

    let ws_e2e = |s: &str| wolf_data::WolfString {
        span: wolf_data::Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: wolf_data::TextEncoding::Utf8,
    };

    // 2. CE 35 (PARANOIAC Save-Menu pattern): saves Slot 1 (`220 [0, 1]`), then IMMEDIATELY
    //    sets V[55] = 999 and draws Save Menu picture 10000 (`150`) on the next instructions!
    eng.library.register_program(
        ProgramId::Common(35),
        "SaveMenu",
        vec![
            wave3_raw_cmd(220, vec![0, 1], vec![]),
            wave3_raw_cmd(121, vec![2_000_055, 999, 0, 0x04 | 0x08], vec![]),
            wave3_raw_cmd(
                150,
                vec![0x30, 10_000, 0, 40, 20, 1, 255, 10, 10, 100, 0],
                vec!["<BOX>"],
            ),
        ],
    );
    // Register an Always-Parallel CE 95 (`trigger_mode == 3`) that sets V[95] += 1 to prove
    // parallel CEs respawn cleanly after `220` Load!
    eng.library.register_common_event(&CommonEvent {
        span: wolf_data::Span::new(0, 0),
        id: 95,
        unknown1: 0,
        unknown2: [0; 7],
        name: ws_e2e("PostLoadParallel"),
        condition: CommonCondition {
            flags: 3, // Always parallel
            encoded_lhs: 0,
            raw_rhs: 0,
            remaining: [0, 0],
        },
        commands: vec![wave3_raw_cmd(
            121,
            vec![2_000_095, 1, 0, 0x04 | 0x08 | 0x100],
            vec![],
        )],
        metadata: CommonMetadata {
            unknown11: ws_e2e(""),
            description: ws_e2e(""),
            arg_names: vec![],
            arg_special_types: vec![],
            arg_choice_strings: vec![],
            arg_choice_values: vec![],
            unknown7: vec![],
            local_names: vec![],
            section_tail_marker: 0x91,
            unknown9: None,
            tail_marker: 0x92,
            tail: None,
        },
    });

    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Common(35),
            VarContext {
                common_event: Some(35),
                ..VarContext::default()
            },
            &eng.library,
        )
        .unwrap();
    // Tick A commits Save Slot 1 (while CE 35 is suspended right after `220 [0, 1]`)
    eng.step_tick(&InputState::default(), assets, saves)
        .unwrap();
    // Tick B in the LIVE session runs the Save-Menu redraw tail (V[55]=999, pic 10000)
    eng.step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert_eq!(eng.world.globals.number(55), 999);
    assert!(eng.pictures.picture_dimensions(10_000).is_some());

    // 3. Now execute in-game `220 [1, 1]` Load -> MUST clear CE 35's fiber so Save Menu does NOT
    //    re-open (`V[55] == 0`, pic `10000` absent), reset Sys[12]=0 / Sys[13]=0 / Sys[20]=-1,
    //    and let Parallel CE 95 respawn naturally on the next tick!
    eng.library.register_program(
        ProgramId::Named("load_slot_1".into()),
        "load_slot_1",
        vec![wave3_raw_cmd(220, vec![1, 1], vec![])],
    );
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("load_slot_1".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();
    eng.step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert!(!eng.vm.is_main_active());
    assert_eq!(eng.world.systems.number(12), 0);
    assert_eq!(eng.world.systems.number(13), 0);
    assert_eq!(eng.world.systems.number(20), -1);
    assert_eq!(eng.world.globals.number(55), 0);
    assert!(eng.pictures.picture_dimensions(10_000).is_none());

    let before_v95 = eng.world.globals.number(95);
    eng.step_tick(&InputState::default(), assets, saves)
        .unwrap();
    assert_eq!(
        eng.world.globals.number(55),
        0,
        "Save Menu fiber must NEVER resume after 220 Load"
    );
    assert!(eng.pictures.picture_dimensions(10_000).is_none());
    assert_eq!(
        eng.world.globals.number(95),
        before_v95 + 1,
        "Always-parallel CE 95 must respawn cleanly after 220 Load"
    );
}

fn verify_wave3_font_slot_overrides(eng: &mut WolfEngine) {
    // 4. `WolfEngine::font_slot_overrides()` exposes runtime Pro SysS[62..=65] overrides cleanly
    assert_eq!(eng.font_slot_overrides(), [None, None, None, None]);
    eng.world
        .systems
        .set_string(62, "Aozora Mincho Regular".into())
        .unwrap();
    eng.world
        .systems
        .set_string(63, "Aozora Mincho Bold".into())
        .unwrap();
    eng.world
        .systems
        .set_string(64, "Mgen+ 1pp regular".into())
        .unwrap();
    eng.world.systems.set_string(65, "   ".into()).unwrap();
    assert_eq!(
        eng.font_slot_overrides(),
        [
            Some("Aozora Mincho Regular"),
            Some("Aozora Mincho Bold"),
            Some("Mgen+ 1pp regular"),
            None,
        ]
    );
}

#[test]
fn wolf_2x_and_31x_220_load_preserves_live_input_policy_while_350_restores_it() {
    use wolf_core::host::InputPolicy;
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;

    let mk = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };

    // 1. WOLF 2.x / 3.14 (`is_utf8=false` or `string_count < 14 && cfg_len < 36`):
    //    Save-Menu pattern executes `126 [0x2F7]` (locks ALL dirs + confirm/cancel/sub -> 0x00)
    //    right before `220 [0, 1]` Save, then unlocks after save (like Misao 2.225 CE#6 & HD CE#61).
    let mut assets_v2 = MemoryAssets::synthetic_game();
    let mut saves_v2 = InMemorySaveStore::new();
    let mut eng_v2 =
        WolfEngine::boot(&mut assets_v2, &mut saves_v2, EngineConfig::default()).unwrap();
    eng_v2.game_config.is_utf8 = false;
    eng_v2.game_config.string_count = 9;
    eng_v2.game_config.configuration.truncate(22);
    assert!(!eng_v2.persists_input_policy_in_saves());

    // Clear initial intro autorun so player is free on Map 0
    eng_v2.world.globals.set_number(1, 1);
    eng_v2
        .scene
        .as_mut()
        .unwrap()
        .reselect_all_pages(&eng_v2.world, true)
        .unwrap();

    // Save-Menu CE locks `126 [0x2F7]` then calls `220 [0, 1]` Save
    eng_v2.library.register_program(
        ProgramId::Common(6),
        "MisaoSaveMenu",
        vec![
            mk(126, vec![0x2F7]), // disable ALL 0xF7 logical+player inputs
            mk(220, vec![0, 1]),  // save slot 1 while locked!
            mk(126, vec![0x0F7]), // unlock after save (not reached on load!)
        ],
    );
    eng_v2
        .vm
        .spawn(
            FiberKind::Main,
            ProgramId::Common(6),
            VarContext {
                common_event: Some(6),
                ..VarContext::default()
            },
            &eng_v2.library,
        )
        .unwrap();
    eng_v2
        .step_tick(&InputState::default(), &mut assets_v2, &mut saves_v2)
        .unwrap();
    assert_eq!(eng_v2.vm.input_policy.player_mask, 0x00);

    // Boot a fresh WOLF 2.x engine (live InputPolicy is default 0xF7) and load Slot 1 via `220 [1, 1]`.
    let mut loaded_v2 =
        WolfEngine::boot(&mut assets_v2, &mut saves_v2, EngineConfig::default()).unwrap();
    loaded_v2.game_config.is_utf8 = false;
    loaded_v2.game_config.string_count = 9;
    loaded_v2.game_config.configuration.truncate(22);
    loaded_v2.library.register_program(
        ProgramId::Named("load1".into()),
        "load1",
        vec![mk(220, vec![1, 1])],
    );
    loaded_v2
        .vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("load1".into()),
            VarContext::default(),
            &loaded_v2.library,
        )
        .unwrap();
    loaded_v2
        .step_tick(&InputState::default(), &mut assets_v2, &mut saves_v2)
        .unwrap();
    assert_eq!(
        loaded_v2.vm.input_policy,
        InputPolicy::default(),
        "WOLF 2.x/3.1x 220 Load must NOT overwrite live InputPolicy with Save-Menu's 0x00 lock"
    );
    // Verify player can immediately walk right on the loaded map (no soft-lock!)
    let start_x = loaded_v2.scene.as_ref().unwrap().player.position[0];
    loaded_v2
        .step_tick(&dir_input(6), &mut assets_v2, &mut saves_v2)
        .unwrap();
    assert!(
        loaded_v2.scene.as_ref().unwrap().player.position[0] > start_x,
        "player must walk freely after WOLF 2.x 220 Load"
    );

    // 2. WOLF 3.14 UTF-8 (`is_utf8=true`, `string_count=13`, `cfg_len=35`, decoy `word[15]=10000`,
    //    true `word[18]=317 < 330`): MUST NOT persist locked `126` InputPolicy across `220` Load!
    let mut assets_v314 = MemoryAssets::synthetic_game();
    let mut saves_v314 = InMemorySaveStore::new();
    let mut eng_v314 =
        WolfEngine::boot(&mut assets_v314, &mut saves_v314, EngineConfig::default()).unwrap();
    let set_word = |words: &mut [u8], idx: usize, val: i16| {
        words[idx * 2..idx * 2 + 2].copy_from_slice(&val.to_le_bytes());
    };
    eng_v314.game_config.is_utf8 = true;
    eng_v314.game_config.string_count = 13;
    eng_v314.game_config.configuration.truncate(35);
    set_word(&mut eng_v314.game_config.unknown_words, 15, 10_000);
    set_word(&mut eng_v314.game_config.unknown_words, 18, 317);
    assert_eq!(eng_v314.game_config.native_version_word(), Some(317));
    assert!(
        !eng_v314.persists_input_policy_in_saves(),
        "WOLF 3.14 (word[18]=317 < 330, decoy word[15]=10000) must NOT persist 126 InputPolicy"
    );
    eng_v314.vm.input_policy.update(0x2F7); // lock all inputs as Save Book CE does before 220 Save
    let snap_v314 = eng_v314.create_snapshot();

    let mut loaded_v314 =
        WolfEngine::boot(&mut assets_v314, &mut saves_v314, EngineConfig::default()).unwrap();
    loaded_v314.game_config.is_utf8 = true;
    loaded_v314.game_config.string_count = 13;
    loaded_v314.game_config.configuration.truncate(35);
    set_word(&mut loaded_v314.game_config.unknown_words, 15, 10_000);
    set_word(&mut loaded_v314.game_config.unknown_words, 18, 317);
    loaded_v314.restore_snapshot(snap_v314).unwrap();
    assert_eq!(
        loaded_v314.vm.input_policy,
        InputPolicy::default(),
        "WOLF 3.14 220 Load must preserve live unlocked InputPolicy instead of Save-Book 0x00 lock"
    );

    // 3. WOLF 3.50 (`is_utf8=true`, `string_count=14`, `cfg_len=41`, decoy `word[15]=229`,
    //    true `word[18]=369 >= 330`): `save_ver >= 0x8D` DOES persist `126` InputPolicy, reports
    //    `Sys[115]=369` (and `SysS[71]=""` when no gamepad is connected), and does NOT apply `< 230` tile-gap shifting!
    let mut assets_v35 = MemoryAssets::synthetic_game();
    let mut saves_v35 = InMemorySaveStore::new();
    let mut eng_v35 =
        WolfEngine::boot(&mut assets_v35, &mut saves_v35, EngineConfig::default()).unwrap();
    assert_eq!(eng_v35.world.systems.number(115), 369);
    assert_eq!(eng_v35.world.systems.string(71), "");
    assert_eq!(eng_v35.scene.as_ref().unwrap().external_tile_number(40), 40);
    eng_v35.game_config.is_utf8 = true;
    eng_v35.game_config.string_count = 14;
    eng_v35.game_config.configuration.resize(41, 0);
    assert!(eng_v35.persists_input_policy_in_saves());
    eng_v35.vm.input_policy.update(0x202); // disable cancel (0x02)
    let saved_policy = eng_v35.vm.input_policy;
    let snap_v35 = eng_v35.create_snapshot();

    let mut loaded_v35 =
        WolfEngine::boot(&mut assets_v35, &mut saves_v35, EngineConfig::default()).unwrap();
    loaded_v35.game_config.is_utf8 = true;
    loaded_v35.game_config.string_count = 14;
    loaded_v35.game_config.configuration.resize(41, 0);
    loaded_v35.restore_snapshot(snap_v35).unwrap();
    assert_eq!(
        loaded_v35.vm.input_policy, saved_policy,
        "WOLF 3.30+ (save_ver >= 0x8D) 220 Load must preserve saved 126 InputPolicy"
    );
}

#[test]
fn wave4_e2e_sys10_opening_wait_hides_premature_101_text_until_custom_box_fades_in() {
    use wolf_core::vm::{FiberKind, ProgramId};
    use wolf_core::world::VarContext;
    use wolf_data::{RawCommand, Span};

    let mut assets = MemoryAssets::synthetic_game();
    let mut saves = InMemorySaveStore::new();
    let mut eng = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Configure PARANOIAC-style custom dialogue window position (`Sys[1]=20, Sys[2]=178`)
    // and `Sys[10]=10` opening wait (`Sys[9]=120` = 4 units/tick).
    eng.world.systems.set_number(1, 20);
    eng.world.systems.set_number(2, 178);
    eng.world.systems.set_number(10, 10);

    let msg_cmd = RawCommand {
        span: Span::new(0, 0),
        opcode: 101,
        args: vec![],
        indent: 0,
        strings: vec![wolf_data::WolfString {
            span: Span::new(0, 0),
            raw: b"(...Hm...?)\nIn coat pocket.".to_vec(),
            text: "(...Hm...?)\nIn coat pocket.".into(),
            encoding: wolf_data::TextEncoding::Utf8,
        }],
        terminator: 0,
        movement: None,
        extension: None,
    };
    eng.library.register_program(
        ProgramId::Named("custom_msg".into()),
        "custom_msg",
        vec![msg_cmd],
    );
    // Replace initial map autorun with our direct custom_msg fiber
    eng.vm.clear_for_game_load();
    eng.vm
        .spawn(
            FiberKind::Main,
            ProgramId::Named("custom_msg".into()),
            VarContext::default(),
            &eng.library,
        )
        .unwrap();

    let empty = InputState::default();
    // Ticks 1..=10 (open tick + 9 wait ticks): Sys[12]==1 so a parallel CE can fade in its custom
    // crimson dialogue box, while 101 emits ZERO premature naked text quads/overlays!
    for step in 1..=10 {
        let out = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
        assert_eq!(eng.world.systems.number(12), 1);
        assert!(
            out.render_scene
                .text_overlays
                .iter()
                .all(|o| o.picture_id != MESSAGE_OVERLAY_PICTURE_ID),
            "tick {step}: 101 must emit zero text overlays during Sys[10]=10 opening wait"
        );
        assert!(
            out.render_scene.quads.iter().all(|q| {
                !matches!(
                    q.texture,
                    TextureRef::DynamicText {
                        picture_id: MESSAGE_OVERLAY_PICTURE_ID,
                        ..
                    }
                )
            }),
            "tick {step}: 101 must emit zero text quads during Sys[10]=10 opening wait"
        );
    }

    // Tick 11: opening wait finished -> progressive typewriter begins at 4 units/tick ("(...").
    let out11 = eng.step_tick(&empty, &mut assets, &mut saves).unwrap();
    let ov11 = out11
        .render_scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == MESSAGE_OVERLAY_PICTURE_ID)
        .expect("tick 11 must begin progressive 101 reveal");
    assert_eq!(ov11.text, "(...");
}
