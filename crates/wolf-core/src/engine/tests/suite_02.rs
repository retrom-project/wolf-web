use super::*;

#[test]
fn choice_overlay_carries_rich_text_font_size_and_outline_across_options() {
    // Issue #15 (`Drago Noka` 1.59 Simplified Chinese): option 0 specifies `\E\f[50]` while
    // option 1 (`设置`) omits it. Native WOLF concatenates all `102` options with `"\n"` in
    // one rich-text pass (`Game.exe` `sub_458E60`), so `\f[50]` and `\E` carry forward.
    let mut choice = make_choice(&["\\E\\f[50]新游戏", "设置"]);
    choice.targets = vec![0, 1];
    let mut scene = RenderScene::new(1280, 720);
    let mut metrics = FixedTextMetrics::default();
    emit_choice_overlay(
        &mut scene,
        &choice,
        &ChoiceOverlayParams {
            viewport: [1280, 720],
            msg_y: 0.0,
            sys_pos: [890, 424],
            default_sys_pos: [640, 360],
            default_choice_font: 28,
            show_window_box: false,
            palette: &[[255, 255, 255]],
            ..Default::default()
        },
        &mut metrics,
    );
    assert_eq!(scene.text_overlays.len(), 2);
    let opt0 = &scene.text_overlays[0];
    let opt1 = &scene.text_overlays[1];
    assert_eq!(opt0.text, "新游戏");
    assert_eq!(opt1.text, "设置");
    assert_eq!(opt0.font_size, 50);
    assert_eq!(
        opt1.font_size, 50,
        "second choice option must inherit \\f[50] from first option"
    );
    assert!(
        opt0.runs.iter().any(|r| matches!(
            r.kind,
            crate::render_scene::DynamicTextRunKind::Text { outline_width, .. } if outline_width >= 1
        )),
        "first option must enable \\E outline"
    );
    assert!(
        opt1.runs.iter().any(|r| matches!(
            r.kind,
            crate::render_scene::DynamicTextRunKind::Text { outline_width, .. } if outline_width >= 1
        )),
        "second option must inherit \\E outline"
    );
    assert_eq!(
        opt0.canvas_size[1], opt1.canvas_size[1],
        "both choice rows must have matching text canvas height"
    );
}

fn assert_phase2_timings_and_sys127(
    engine: &mut WolfEngine,
    moved: &InputState,
    assets: &mut MiniAssets,
    saves: &mut InMemorySaveStore,
) {
    engine.set_prev_frame_timings_us(2450, 1890);
    let prog = ProgramId::Named("timings_wait".into());
    let mk_cmd = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    engine.library.register_program(
        prog.clone(),
        "timings_wait",
        vec![
            mk_cmd(124, vec![2_000_001, 0x3000, 34]),
            mk_cmd(124, vec![2_000_002, 0x3000, 35]),
            mk_cmd(180, vec![4]), // 4 frames @ frame_step=2 completes in 2 ticks!
            mk_cmd(121, vec![2_000_003, 99, 0, 0x04 | 0x08]),
        ],
    );
    engine
        .vm
        .spawn(
            crate::vm::FiberKind::Main,
            prog,
            crate::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine.step_tick(moved, assets, saves).unwrap();
    assert_eq!(engine.world.globals.number(1), 24);
    assert_eq!(engine.world.globals.number(2), 18);
    assert_eq!(engine.world.globals.number(3), 0);
    engine.step_tick(moved, assets, saves).unwrap();
    assert_eq!(engine.world.globals.number(3), 0);
    engine.step_tick(moved, assets, saves).unwrap();
    assert_eq!(engine.world.globals.number(3), 99);

    let ws = |s: &str| wolf_data::WolfString {
        text: s.into(),
        raw: s.as_bytes().to_vec(),
        encoding: wolf_data::TextEncoding::Utf8,
        span: wolf_data::Span::new(0, 0),
    };
    let test_map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: ws("M"),
        tileset: 0,
        width: 2,
        height: 2,
        unknown: None,
        layers: 1,
        tiles_span: wolf_data::Span::new(0, 0),
        tiles: Some(vec![1, 2, 3, 4]),
        events: vec![],
    };
    let ts = engine.tilesets.tilesets[0].clone();
    engine.scene = Some(
        MapScene::load(
            0,
            &test_map,
            ts,
            Some(&engine.game_config),
            [0, 0],
            &engine.world,
        )
        .unwrap(),
    );
    engine.world.write_system_number(127, 1).unwrap();
    let snap = engine.create_snapshot();
    assert_eq!(snap.scene.as_ref().unwrap().tiles, None);
}

#[test]
fn phase2_engine_writable_sys28_sys71_72_cfg4_frame_step_render_flags_timings_and_sys127_reload() {
    let mut cfg = vec![0u8; 43];
    cfg[0] = 32;
    cfg[1] = 4;
    cfg[2] = 4;
    cfg[4] = 30;
    cfg[7] = 3;
    cfg[8] = 1;
    cfg[17] = 5;
    cfg[18] = 1;
    cfg[34] = 1;
    cfg[37] = 1;
    cfg[38] = 1;
    cfg[40] = 1;
    let game_dat = build_game_dat(&cfg, "Phase2Title", 640, 480, 372);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Check cfg[4]=30, cfg[17]=5, cfg[18]=1, cfg[37]=1, cfg[40]=1 boot setup
    assert_eq!(engine.frame_step, 2);
    assert_eq!(engine.target_fps(), 30);
    assert_eq!(engine.vm.frame_step, 2);
    assert_eq!(engine.world.systems.number(31), 30);
    assert_eq!(engine.world.systems.number(32), 30);
    assert_eq!(engine.world.game_language_id, 2);
    assert!(engine.world.db_250_type_coercion);
    assert!(engine.world.numpad_diagonal_enabled);
    assert_eq!(engine.world.systems.number(140), 1);

    // Writable Sys[28] increments in place `(cur + 1) % 10_000_000`
    engine.world.write_system_number(28, 9_999_999).unwrap();
    let out1 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.systems.number(28), 0);
    engine.world.write_system_number(28, 500).unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.systems.number(28), 501);

    // RenderScene flags wired from Sys[122], Sys[125], Sys[140], cfg[38]
    assert_eq!(out1.render_scene.font_weight, 5);
    assert!(out1.render_scene.smooth_scaling);
    assert!(!out1.render_scene.map_smooth_zoom);
    assert!(out1.render_scene.premultiplied_alpha);

    engine.world.write_system_number(122, 1).unwrap();
    engine.world.write_system_number(125, 8).unwrap();
    engine.world.write_system_number(140, 0).unwrap();
    engine.world.write_system_number(71, 210).unwrap();
    engine.world.write_system_number(72, 145).unwrap();
    let out2 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(out2.render_scene.font_weight, 8);
    assert!(!out2.render_scene.smooth_scaling);
    assert!(out2.render_scene.map_smooth_zoom);
    assert_eq!(engine.world.systems.number(71), 210);
    assert_eq!(engine.world.systems.number(72), 145);

    let mut moved = InputState::default();
    moved.pointer.position = [44.0, 55.0];
    engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.systems.number(71), 44);
    assert_eq!(engine.world.systems.number(72), 55);
    assert_eq!(engine.world.script_mouse_override, None);

    assert_phase2_timings_and_sys127(&mut engine, &moved, &mut assets, &mut saves);
}

#[test]
fn cmp3x_commit5a_choice_space_sys26_margins_and_center_align() {
    let mut scene = RenderScene::new(1280, 720);
    let choice = make_choice(&["<C>\\space[40]通常", "スキップ"]);
    let mut metrics = FixedTextMetrics::default();
    let rects = emit_choice_overlay(
        &mut scene,
        &choice,
        &ChoiceOverlayParams {
            viewport: [1280, 720],
            msg_y: 500.0,
            sys_pos: [640, 300],
            default_sys_pos: [640, 170],
            default_choice_font: 28,
            show_window_box: false,
            eff_ver: 350,
            sys_choice_margin: [24, 24],
            ..Default::default()
        },
        &mut metrics,
    );
    assert_eq!(rects.len(), 2);
    // Row 1 must be spaced downward by row 0 height (28) + `\space[40]` = 68px!
    let dy = rects[1][1] - rects[0][1];
    assert!(
        (dy - 68.0).abs() < 1.0,
        "expected \\space[40] pitch ~68px, got {dy}"
    );
    // Shorter `<C>` option 0 ("通常") must center horizontally relative to wider option 1 ("スキップ").
    let o0 = &scene.text_overlays[0].rect;
    let o1 = &scene.text_overlays[1].rect;
    assert!(
        o0[0] > o1[0],
        "centered shorter option ({}) must start to the right of wider option ({})",
        o0[0],
        o1[0]
    );
}

#[test]
fn restore_snapshot_backfills_missing_boot_sys_defaults_and_preserves_explicit_zeros() {
    let mut cfg = vec![0u8; 42];
    cfg[0] = 32;
    cfg[4] = 60;
    cfg[11] = 6;
    let game_dat = build_game_dat(&cfg, "LegacyRestoreTitle", 320, 240, 369);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    let test_map = wolf_data::Map {
        version: 103,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0x66,
        label: wolf_data::WolfString {
            text: "LegacyMap".into(),
            raw: b"LegacyMap".to_vec(),
            encoding: wolf_data::TextEncoding::Utf8,
            span: wolf_data::Span::new(0, 0),
        },
        tileset: 0,
        width: 6,
        height: 6,
        unknown: None,
        layers: 1,
        tiles_span: wolf_data::Span::new(0, 0),
        tiles: Some(vec![0; 36]),
        events: vec![],
    };
    engine.tilesets.tilesets[0].tags.resize(64, 0);
    engine.tilesets.tilesets[0].flags.resize(64, 0);
    let ts = engine.tilesets.tilesets[0].clone();
    engine.scene = Some(
        MapScene::load(
            0,
            &test_map,
            ts,
            Some(&engine.game_config),
            [1, 1],
            &engine.world,
        )
        .unwrap(),
    );

    // 1. Simulate a legacy `WLFWEB01` snapshot saved before `Sys[14,31,32,61,65,74,87..=91,125,134,135,136,163]`
    //    were populated at boot (all keys completely absent from `world.systems.numbers`).
    let mut legacy = engine.create_snapshot();
    for slot in [
        14, 31, 32, 61, 65, 74, 87, 88, 89, 90, 91, 125, 134, 135, 136, 163,
    ] {
        legacy.world.systems.numbers.remove(&slot);
    }
    legacy.world.default_line_spacing = 0;

    engine
        .restore_snapshot_with_assets(legacy, Some(&mut assets))
        .unwrap();

    assert_eq!(engine.world.default_line_spacing, 6);
    assert_eq!(engine.world.systems.number(14), 1);
    assert_eq!(engine.world.systems.number(31), 60);
    assert_eq!(engine.world.systems.number(32), 60);
    assert_eq!(engine.world.systems.number(61), -1);
    assert_eq!(engine.world.systems.number(65), 255);
    assert_eq!(engine.world.systems.number(74), 1);
    for slot in 87..=91 {
        assert_eq!(engine.world.systems.number(slot), -1, "Sys[{slot}]");
    }
    assert_eq!(engine.world.systems.number(125), 5);
    assert_eq!(engine.world.systems.number(134), 1);
    assert_eq!(engine.world.systems.number(135), 1);
    assert_eq!(engine.world.systems.number(136), 0);
    assert_eq!(engine.world.systems.number(146), 1);
    assert_eq!(engine.world.systems.number(163), 1);

    // Gamepad POV D-Pad & L-Stick directional control must immediately move the player after restore!
    let start_pos = engine.scene.as_ref().unwrap().player.position;
    let mut pov_input = InputState {
        pad_connected: true,
        ..InputState::default()
    };
    pov_input.set_pad_pov_dpad(0x08); // Right
    for _ in 0..20 {
        let out = engine
            .step_tick(&pov_input, &mut assets, &mut saves)
            .unwrap();
        assert!(out.render_scene.cursor_visible);
        assert_eq!(out.render_scene.font_weight, 5);
    }
    let after_pov = engine.scene.as_ref().unwrap().player.position;
    assert_ne!(
        after_pov, start_pos,
        "gamepad POV D-Pad must move player after loading legacy save missing Sys[134]"
    );

    let mut lstick_input = InputState {
        pad_connected: true,
        ..InputState::default()
    };
    lstick_input.set_pad_lstick_dpad(0x02); // Down
    for _ in 0..20 {
        engine
            .step_tick(&lstick_input, &mut assets, &mut saves)
            .unwrap();
    }
    let after_lstick = engine.scene.as_ref().unwrap().player.position;
    assert_ne!(
        after_lstick, after_pov,
        "gamepad L-Stick must move player after loading legacy save missing Sys[135]"
    );

    // 2. Explicit `0` entries written by a game script must NEVER be overwritten on restore!
    let mut explicit_zero = engine.create_snapshot();
    for slot in [14, 74, 100, 134, 135] {
        explicit_zero.world.systems.set_number(slot, 0);
    }
    engine
        .restore_snapshot_with_assets(explicit_zero, Some(&mut assets))
        .unwrap();
    for slot in [14, 74, 100, 134, 135] {
        assert_eq!(
            engine.world.systems.number(slot),
            0,
            "explicit Sys[{slot}]=0 in snapshot must be preserved on restore"
        );
    }
    let locked_pos = engine.scene.as_ref().unwrap().player.position;
    for _ in 0..20 {
        let out = engine
            .step_tick(&pov_input, &mut assets, &mut saves)
            .unwrap();
        assert!(!out.render_scene.cursor_visible);
    }
    assert_eq!(
        engine.scene.as_ref().unwrap().player.position,
        locked_pos,
        "explicit Sys[134]=0 must continue blocking POV D-Pad movement"
    );
}

#[test]
fn load_map_preserves_camera_lock_mask_across_map_transfer() {
    let mut cfg = vec![0u8; 42];
    cfg[0] = 32;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "CameraLockPersist", 320, 240, 225);

    // Build a valid SysDatabase with Type 0 (map table) containing Map 0 and Map 1 paths.
    let mut sys_db = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut sys_db, 1); // 1 type (Type 0 = Map list)
    sys_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut sys_db, 0); // tag
    push_u32(&mut sys_db, 1); // 1 field (string: Map path)
    push_u32(&mut sys_db, 2000); // string field
    push_u32(&mut sys_db, 2); // 2 rows (Map 0, Map 1)
    push_str(&mut sys_db, "MapData/Map000.mps");
    push_str(&mut sys_db, "MapData/Map001.mps");
    sys_db.push(0xC3);

    let build_empty_map = |w: u32, h: u32| -> Vec<u8> {
        let mut m = vec![
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 10 zero prefix
            b'W', b'O', b'L', b'F', b'M', 0x00, // magic
            0x55, // UTF-8
            0x00, 0x00, 0x00, // 3-byte padding
        ];
        push_u32(&mut m, 100); // version 100
        m.push(0x66); // unknown_byte_24
        push_str(&mut m, "M");
        push_u32(&mut m, 0); // tileset 0
        push_u32(&mut m, w);
        push_u32(&mut m, h);
        push_u32(&mut m, 0); // 0 events
        for _ in 0..(3 * w * h) {
            push_i32(&mut m, 0);
        }
        m.push(0x66); // MAP_END_MARKER
        m
    };

    let mut files = build_minimal_boot_files(game_dat);
    files.insert("BasicData/SysDatabase.dat".into(), sys_db);
    files.insert("MapData/Map000.mps".into(), build_empty_map(30, 30));
    files.insert("MapData/Map001.mps".into(), build_empty_map(40, 40));

    let mut assets = MiniAssets::new(files);
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    engine.load_map(0, [10, 10], None, &mut assets).unwrap();

    // Lock camera XY via `op=281 args=[2]` on Map 0.
    let lock_cmd = wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode: 281,
        args: vec![2, 0, 0],
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    engine
        .scene
        .as_mut()
        .unwrap()
        .execute_camera_command(
            &lock_cmd,
            &engine.world,
            crate::world::VarContext::default(),
        )
        .unwrap();
    assert_eq!(engine.scene.as_ref().unwrap().camera.lock_mask, 3);

    // Transfer to Map 1 at half-tile `[20, 20]` (tile `(10, 10)` -> px `(320, 320)`):
    // camera initializes centered on player on Map 1 while preserving `lock_mask == 3`.
    engine.load_map(1, [20, 20], None, &mut assets).unwrap();
    let sc = engine.scene.as_mut().unwrap();
    assert_eq!(sc.camera.lock_mask, 3);
    assert!(sc.camera.position[0] > 0 && sc.camera.position[1] > 0);

    // Subsequent script camera writes (`Sys[104]`/`Sys[105]`) must survive `update_camera` ticks!
    sc.write_camera_axis(0, 144, &mut engine.world);
    sc.write_camera_axis(1, 512, &mut engine.world);
    sc.update_camera(engine.viewport);
    assert_eq!(sc.camera.position, [144, 512]);
}

#[test]
fn pro_op1000_case5_freezes_engine_simulation_for_equivalent_ticks() {
    let mut cfg = vec![0u8; 42];
    cfg[0] = 32;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "ProFreezeWait", 320, 240, 338);
    let files = build_minimal_boot_files(game_dat);

    let mut assets = MiniAssets::new(files);
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    let raw = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };

    // Program: queue 50ms freeze (3 ticks at 60Hz), yield 1 tick, then set V[0] = 42.
    let prog = ProgramId::Named("pro_freeze".into());
    engine.library.register_program(
        prog.clone(),
        "pro_freeze",
        vec![
            raw(1000, vec![5, 50]),
            raw(180, vec![1]),
            raw(121, vec![2_000_000, 42, 0, 0]),
        ],
    );
    engine
        .vm
        .spawn(
            crate::vm::FiberKind::Main,
            prog,
            crate::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();

    // Tick 1: executes op=1000(5, 50) + op=180(1), queues 3 freeze ticks.
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.globals.number(0), 0);

    // Ticks 2..=4: frozen (3 ticks), simulation does not advance.
    for _ in 0..3 {
        engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
        assert_eq!(
            engine.world.globals.number(0),
            0,
            "engine must stay frozen during pro op=1000 case 5 wait ticks"
        );
    }

    // Tick 5: freeze complete -> VM resumes and sets V[0] = 42!
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.globals.number(0), 42);
}

#[test]
fn issue75_choice_latches_sys3_sys4_position_on_open() {
    let mut cfg = vec![0u8; 42];
    cfg[0] = 32;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "ChoiceLatch", 640, 480, 338);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    let raw = |opcode: u32, args: Vec<i32>, strings: Vec<&str>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: strings
            .into_iter()
            .map(|s| {
                wolf_data::WolfString::from_raw(
                    s.as_bytes().to_vec(),
                    wolf_data::Span::new(0, s.len()),
                    wolf_data::TextEncoding::Utf8,
                    true,
                )
            })
            .collect(),
        terminator: 0,
        movement: None,
        extension: None,
    };

    let prog = ProgramId::Common(75);
    engine.library.register_program(
        prog.clone(),
        "choice_latch",
        vec![
            raw(121, vec![9_000_003, 180, 0, 0], vec![]),
            raw(121, vec![9_000_004, 120, 0, 0], vec![]),
            raw(102, vec![2], vec!["A", "B"]),
            raw(401, vec![1], vec![]),
            raw(401, vec![2], vec![]),
            raw(499, vec![], vec![]),
        ],
    );
    engine
        .vm
        .spawn(
            crate::vm::FiberKind::Main,
            prog,
            crate::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();

    let out1 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    let choice_before = engine
        .vm
        .active_choice()
        .expect("choice must be open after tick 1");
    assert_eq!(choice_before.latched_sys_pos, Some([180, 120]));
    let overlay_pos_1: Vec<[f32; 4]> = out1
        .render_scene
        .text_overlays
        .iter()
        .map(|t| t.rect)
        .collect();
    assert_eq!(overlay_pos_1.len(), 2);

    engine.world.systems.set_number(3, 260);
    engine.world.systems.set_number(4, 200);
    let out2 = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    let overlay_pos_2: Vec<[f32; 4]> = out2
        .render_scene
        .text_overlays
        .iter()
        .map(|t| t.rect)
        .collect();
    assert_eq!(overlay_pos_1, overlay_pos_2);
}

#[test]
fn issue78_save_and_restore_clear_op161_transient_transition_freeze() {
    let mut cfg = vec![0u8; 42];
    cfg[0] = 32;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "FreezeSave", 640, 480, 338);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    let raw = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };

    let prog = ProgramId::Common(78);
    engine.library.register_program(
        prog.clone(),
        "freeze_then_save",
        vec![raw(160, vec![-1, 20]), raw(161, vec![]), raw(180, vec![10])],
    );
    engine
        .vm
        .spawn(
            crate::vm::FiberKind::Main,
            prog,
            crate::world::VarContext::default(),
            &engine.library,
        )
        .unwrap();
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    assert!(
        engine.pictures.transition_blocks_player_control(),
        "op=161 must freeze screen before snapshot"
    );

    let snap = engine.create_snapshot();
    assert!(
        !snap.pictures.transition_blocks_player_control(),
        "saved snapshot must clear transient op=161 screen freeze"
    );

    let mut legacy_snap = engine.create_snapshot();
    legacy_snap.pictures = engine.pictures.clone();
    assert!(legacy_snap.pictures.transition_blocks_player_control());
    engine
        .restore_snapshot_with_assets(legacy_snap, Some(&mut assets))
        .unwrap();
    assert!(
        !engine.pictures.transition_blocks_player_control(),
        "restoring a snapshot with persisted op=161 freeze must clear it"
    );
}

#[test]
fn confirm_on_empty_under_player_event_still_triggers_solid_front_door() {
    let mut cfg = vec![0u8; 42];
    cfg[0] = 32;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "DecideDoor", 640, 480, 229);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    let wstr = |s: &str| wolf_data::WolfString {
        span: wolf_data::Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: wolf_data::TextEncoding::Utf8,
    };
    let raw = |opcode: u32, args: Vec<i32>| wolf_data::RawCommand {
        span: wolf_data::Span::new(0, 0),
        opcode,
        args,
        indent: 0,
        strings: vec![],
        terminator: 0,
        movement: None,
        extension: None,
    };
    let blank_conds = wolf_data::PageConditions {
        trigger: 0,
        conditions: [wolf_data::PageCondition {
            op: 32,
            var: 1_000_000,
            value: 0,
        }; 4],
        raw: vec![0; 37],
    };
    let default_move = wolf_data::PageMovement {
        animation_speed: 3,
        move_speed: 3,
        move_frequency: 3,
        move_type: 0,
    };

    // Ev#11 under player at (10, 9): invisible Decide page with ONLY a blank `op=0` command.
    let ev_under = wolf_data::MapEvent {
        span: wolf_data::Span::new(0, 0),
        id: 11,
        name: wstr("EmptyUnderPlayer"),
        x: 10,
        y: 9,
        pages: vec![wolf_data::Page {
            span: wolf_data::Span::new(0, 0),
            graphic: wolf_data::PageGraphic {
                tile_id: -1,
                name: wstr(""),
                direction: 2,
                frame: 1,
                opacity: 255,
                render_mode: 0,
            },
            conditions: blank_conds.clone(),
            movement: default_move,
            flags: 35,
            route_flags: 2,
            routes: vec![],
            commands: vec![raw(0, vec![])],
            features_count: 3,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        }],
    };
    // Ev#12 solid door in front at (10, 10): sets V[15] = 42 on Confirm.
    let ev_door = wolf_data::MapEvent {
        span: wolf_data::Span::new(0, 0),
        id: 12,
        name: wstr("Door"),
        x: 10,
        y: 10,
        pages: vec![wolf_data::Page {
            span: wolf_data::Span::new(0, 0),
            graphic: wolf_data::PageGraphic {
                tile_id: -1,
                name: wstr("CharaChip/door.png"),
                direction: 2,
                frame: 0,
                opacity: 255,
                render_mode: 0,
            },
            conditions: blank_conds,
            movement: default_move,
            flags: 36,
            route_flags: 2,
            routes: vec![],
            commands: vec![raw(121, vec![2_000_015, 42, 0, 0]), raw(0, vec![])],
            features_count: 3,
            shadow_graphic: 0,
            collision_width: 0,
            collision_height: 0,
            page_transfer: None,
            extra_features: vec![],
        }],
    };
    let map = wolf_data::Map {
        version: 100,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: wstr("Map007"),
        tileset: 0,
        width: 20,
        height: 15,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 300]),
        tiles_span: wolf_data::Span::new(0, 0),
        events: vec![ev_under, ev_door],
    };
    let ts = wolf_data::TileSet {
        span: wolf_data::Span::new(0, 0),
        name: wstr("base"),
        images: vec![wstr(""); 16],
        tags: vec![0; 512],
        flags_marker: 0,
        flags: vec![0; 512],
    };
    engine.library.register_map_events(7, &map);
    let mut scene = MapScene::load(7, &map, ts, None, [10, 9], &engine.world).unwrap();
    scene.player.direction = 2; // facing down toward Ev#12 at (10, 10)
    engine.scene = Some(scene);
    engine.world.active_map_id = Some(7);

    let mut confirm = InputState::default();
    confirm.logical.buttons = 0x01;
    engine.step_tick(&confirm, &mut assets, &mut saves).unwrap();
    assert_eq!(
        engine.world.globals.number(15),
        42,
        "Confirm while standing on blank-only Ev#11 must execute solid front Ev#12"
    );
    assert_eq!(engine.vm.last_triggered_event_id, 12);

    // Facing away (up) with only blank-only Ev#11 under player still reports Ev#11 via sel 28.
    engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    engine.scene.as_mut().unwrap().player.direction = 8;
    engine.step_tick(&confirm, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.vm.last_triggered_event_id, 11);
}

#[test]
fn sys115_native_engine_version_defaults_positive_when_word18_is_zero() {
    let mut cfg_bytes = vec![0u8; 42];
    cfg_bytes[0] = 16;
    cfg_bytes[4] = 60;

    // 1. Explicit positive `word[18]` (e.g. 358) is exposed verbatim in `Sys[115]`.
    let mut assets = MiniAssets::new(build_minimal_boot_files(build_game_dat(
        &cfg_bytes, "Ver358", 320, 240, 358,
    )));
    let mut saves = InMemorySaveStore::default();
    let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    assert_eq!(engine.world.systems.number(115), 358);

    // 2. WOLF 3.x (`is_utf8 = true`) with `word[18] == 0` exposes a `3xx` version (>= 220, never 0).
    let mut assets_3x_zero = MiniAssets::new(build_minimal_boot_files(build_game_dat(
        &cfg_bytes,
        "Ver3xZero",
        320,
        240,
        0,
    )));
    let engine_3x_zero =
        WolfEngine::boot(&mut assets_3x_zero, &mut saves, EngineConfig::default()).unwrap();
    assert!(engine_3x_zero.game_config.is_utf8);
    assert_eq!(engine_3x_zero.world.systems.number(115), 314);

    // 3. Non-UTF-8 WOLF 2.x with `word[18] == 0` falls back to 220.
    let mut cfg_2x = engine_3x_zero.game_config.clone();
    cfg_2x.is_utf8 = false;
    assert_eq!(boot::resolve_native_engine_version(&cfg_2x), 220);
}

#[test]
fn detect_project_cjk_hint_respects_chinese_game_header_and_cp932_keeps_jp_ui_labels() {
    use wolf_data::{
        CommonCondition, CommonEvent, CommonEvents, CommonMetadata, ParseOptions, Span,
        TextEncoding, WolfString, parse_game,
    };

    let make_ws = |raw: &[u8]| {
        WolfString::from_raw(
            raw.to_vec(),
            Span::new(0, raw.len()),
            TextEncoding::Auto,
            false,
        )
    };
    let empty_ws = || WolfString::empty(Span::new(0, 0), TextEncoding::Cp932);
    // 60 untranslated Japanese CP932 common events (mimicking `1bitHeart`'s CommonEvent.dat).
    let jp_raw = wolf_data::encode_cp932("システム初期化");
    let ce_events: Vec<CommonEvent> = (0..60)
        .map(|idx| CommonEvent {
            span: Span::new(0, 0),
            id: idx,
            unknown1: 0,
            unknown2: [0; 7],
            condition: CommonCondition::decode(0, [0; 7]),
            name: make_ws(&jp_raw),
            commands: Vec::new(),
            metadata: CommonMetadata {
                unknown11: empty_ws(),
                description: empty_ws(),
                arg_names: Vec::new(),
                arg_special_types: Vec::new(),
                arg_choice_strings: Vec::new(),
                arg_choice_values: Vec::new(),
                unknown7: Vec::new(),
                local_names: Vec::new(),
                section_tail_marker: 0x91,
                unknown9: None,
                tail_marker: 0x91,
                tail: None,
            },
        })
        .collect();
    let ce = CommonEvents {
        version: 0x91,
        is_utf8: false,
        compressed: false,
        had_guidelines_notice: false,
        events: ce_events,
        terminator: 0x91,
    };

    let mut cfg_bytes = vec![0u8; 42];
    cfg_bytes[0] = 16;
    cfg_bytes[4] = 60;
    let mut cfg = parse_game(
        &build_game_dat(&cfg_bytes, "Base", 320, 240, 220),
        &ParseOptions::default(),
    )
    .unwrap();
    cfg.is_utf8 = false;
    // GBK bytes for `"数据之心 (汉化：对世界没爱)"`.
    cfg.title = make_ws(&[
        0xCA, 0xFD, 0xBE, 0xDD, 0xD6, 0xAE, 0xD0, 0xC4, 0x20, 0x28, 0xBA, 0xBA, 0xBB, 0xAF, 0xA3,
        0xBA, 0xB6, 0xD4, 0xCA, 0xC0, 0xBD, 0xE7, 0xC3, 0xBB, 0xB0, 0xAE, 0x29,
    ]);
    assert_eq!(cfg.title.encoding, TextEncoding::Gbk);
    cfg.font = make_ws(b"MS Gothic");

    // Localized Chinese Game.dat title must NEVER yield `Some(Cp932)` even with 60+ CP932 CEs.
    assert_eq!(
        boot::detect_project_cjk_hint(&cfg, Some(&ce)),
        Some(TextEncoding::Gbk)
    );

    // Same for a Big5-encoded Game.dat font with ASCII title.
    cfg.title = make_ws(b"Traditional Title");
    // Big5 bytes for `"新細明體"`.
    cfg.font = make_ws(&[0xB7, 0x73, 0xB2, 0xD3, 0xA9, 0xFA, 0xC5, 0xE9]);
    assert_eq!(cfg.font.encoding, TextEncoding::Big5);
    assert_eq!(
        boot::detect_project_cjk_hint(&cfg, Some(&ce)),
        Some(TextEncoding::Big5)
    );

    // Pure Japanese CP932 game yields `Some(Cp932)`, and `resolve_effective_text_encoding`
    // stays `Auto` while `Gbk`/`Big5` hints resolve explicitly.
    cfg.title = make_ws(&wolf_data::encode_cp932("ハーデリアクエスト"));
    cfg.font = make_ws(&wolf_data::encode_cp932("ＭＳ ゴシック"));
    assert_eq!(
        boot::detect_project_cjk_hint(&cfg, Some(&ce)),
        Some(TextEncoding::Cp932)
    );
    let opts_cp932 = ParseOptions::default().with_cjk_hint(Some(TextEncoding::Cp932));
    assert_eq!(opts_cp932.cjk_hint, Some(TextEncoding::Cp932));
    assert_eq!(
        boot::resolve_effective_text_encoding(&cfg, &opts_cp932),
        TextEncoding::Auto
    );
    let opts_gbk = ParseOptions::default().with_cjk_hint(Some(TextEncoding::Gbk));
    assert_eq!(
        boot::resolve_effective_text_encoding(&cfg, &opts_gbk),
        TextEncoding::Gbk
    );

    // `Some(Cp932)` project hint must keep Japanese UI labels (`ascii_ui_labels == false`),
    // while `Some(Gbk)` switches to ASCII UI labels (`ascii_ui_labels == true`).
    let ini = GameIni::default();
    let world_jp = boot::init_boot_world_state(
        &cfg,
        &ini,
        "JP",
        [320, 240],
        1,
        1,
        &opts_cp932,
        &EngineConfig::default(),
    )
    .unwrap();
    assert!(!world_jp.ascii_ui_labels);
    let world_zh = boot::init_boot_world_state(
        &cfg,
        &ini,
        "ZH",
        [320, 240],
        1,
        1,
        &opts_gbk,
        &EngineConfig::default(),
    )
    .unwrap();
    assert!(world_zh.ascii_ui_labels);
}

#[test]
fn engine_config_text_encoding_defaults_for_serde_and_overrides_boot_decoding() {
    use wolf_data::TextEncoding;

    // 1. Backward-compatible serde deserialization when `text_encoding` is absent.
    let legacy_json = r#"{
        "execution_mode": "Compat",
        "instruction_budget_per_tick": 10000,
        "initial_rng_seed": 1,
        "fallback_viewport": [640, 480],
        "window_skin_path": null
    }"#;
    let decoded_cfg: EngineConfig =
        serde_json::from_str(legacy_json).expect("deserialize legacy EngineConfig JSON");
    assert_eq!(decoded_cfg.text_encoding, TextEncoding::Auto);

    // 2. Explicit `text_encoding` overrides legacy non-UTF-8 `Game.dat` decoding on boot.
    //    `0xBA 0xBA 0xD7 0xD6` is valid GBK ("汉字") and valid CP932 ("ｺｺﾗﾖ").
    let mut cfg_bytes = vec![0u8; 42];
    cfg_bytes[0] = 16;
    cfg_bytes[4] = 60;
    let mut game_dat = build_game_dat(&cfg_bytes, "XXXX", 320, 240, 220);
    // Flip header byte 9 (`0x55` -> `0x00`) to mark non-UTF-8 WOLF 2.x `Game.dat`.
    game_dat[9] = 0x00;
    let title_pos = game_dat
        .windows(4)
        .position(|w| w == b"XXXX")
        .expect("locate title placeholder");
    game_dat[title_pos..title_pos + 4].copy_from_slice(&[0xBA, 0xBA, 0xD7, 0xD6]);

    let files = build_minimal_boot_files(game_dat);
    let mut saves = InMemorySaveStore::default();

    let mut assets_gbk = MiniAssets::new(files.clone());
    let eng_gbk = WolfEngine::boot(
        &mut assets_gbk,
        &mut saves,
        EngineConfig {
            text_encoding: TextEncoding::Gbk,
            ..EngineConfig::default()
        },
    )
    .expect("boot with explicit GBK");
    assert_eq!(eng_gbk.inferred_encoding(), TextEncoding::Gbk);
    assert_eq!(eng_gbk.game_config.title.as_str(), "汉字");

    let mut assets_cp932 = MiniAssets::new(files);
    let eng_cp932 = WolfEngine::boot(
        &mut assets_cp932,
        &mut saves,
        EngineConfig {
            text_encoding: TextEncoding::Cp932,
            ..EngineConfig::default()
        },
    )
    .expect("boot with explicit CP932");
    assert_eq!(eng_cp932.inferred_encoding(), TextEncoding::Cp932);
    assert_eq!(eng_cp932.game_config.title.as_str(), "ｺｺﾗﾖ");
}

fn push_raw_wolf_str(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut with_nul = bytes.to_vec();
    with_nul.push(0);
    push_bytes(out, &with_nul);
}

fn build_cp932_common_events_fixture(count: u32) -> Vec<u8> {
    let mut ce_dat = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x43, 0x00, 0x91,
    ];
    push_u32(&mut ce_dat, count);
    let jp_ce_name = encoding_rs::SHIFT_JIS
        .encode("システム初期化")
        .0
        .into_owned();
    for id in 0..count {
        ce_dat.push(0x8E);
        push_u32(&mut ce_dat, id);
        ce_dat.extend_from_slice(&[0u8; 11]);
        push_raw_wolf_str(&mut ce_dat, &jp_ce_name);
        push_u32(&mut ce_dat, 0); // commands
        push_raw_wolf_str(&mut ce_dat, b""); // unknown11
        push_raw_wolf_str(&mut ce_dat, b""); // description
        ce_dat.push(0x8F);
        push_u32(&mut ce_dat, 0); // arg_names
        push_u32(&mut ce_dat, 0); // arg_special_types
        push_u32(&mut ce_dat, 0); // arg_choice_strings
        push_u32(&mut ce_dat, 0); // arg_choice_values
        ce_dat.extend_from_slice(&[0u8; 29]); // unknown7
        for _ in 0..100 {
            push_raw_wolf_str(&mut ce_dat, b"");
        }
        ce_dat.push(0x91);
        push_raw_wolf_str(&mut ce_dat, b"");
        ce_dat.push(0x91);
    }
    ce_dat.push(0x91);
    ce_dat
}

fn build_mixed_big5_map_fixture(big5_cmds: &[&str]) -> Vec<u8> {
    let mut map_bytes = vec![0u8; 10];
    map_bytes.extend_from_slice(b"WOLFM\0");
    map_bytes.push(0x00);
    map_bytes.extend_from_slice(&[0, 0, 0]);
    push_u32(&mut map_bytes, 100);
    map_bytes.push(0x66);
    push_raw_wolf_str(&mut map_bytes, &encoding_rs::SHIFT_JIS.encode("マップ").0);
    push_u32(&mut map_bytes, 0);
    push_u32(&mut map_bytes, 1);
    push_u32(&mut map_bytes, 1);
    push_u32(&mut map_bytes, 1);
    for _ in 0..3 {
        push_i32(&mut map_bytes, 0);
    }
    map_bytes.extend_from_slice(&[0x6F, 0x39, 0x30, 0x00, 0x00]);
    push_u32(&mut map_bytes, 0);
    push_raw_wolf_str(&mut map_bytes, &encoding_rs::SHIFT_JIS.encode("台詞１").0);
    push_u32(&mut map_bytes, 0);
    push_u32(&mut map_bytes, 0);
    push_u32(&mut map_bytes, 1);
    map_bytes.extend_from_slice(&[0, 0, 0, 0]);
    map_bytes.push(0x79);
    push_i32(&mut map_bytes, -1);
    push_raw_wolf_str(&mut map_bytes, b"");
    map_bytes.extend_from_slice(&[2, 1, 255, 0]);
    map_bytes.extend_from_slice(&[0u8; 37]);
    map_bytes.extend_from_slice(&[1, 3, 2, 0]);
    map_bytes.push(0);
    map_bytes.push(0);
    push_u32(&mut map_bytes, 0);
    push_u32(&mut map_bytes, big5_cmds.len() as u32);
    for text in big5_cmds {
        map_bytes.push(1);
        push_u32(&mut map_bytes, 101);
        map_bytes.push(0);
        map_bytes.push(1);
        push_raw_wolf_str(&mut map_bytes, &encoding_rs::BIG5.encode(text).0);
        map_bytes.push(0);
    }
    push_u32(&mut map_bytes, 3);
    map_bytes.extend_from_slice(&[0, 0, 0]);
    map_bytes.push(0x7A);
    map_bytes.push(0x70);
    map_bytes.push(0x66);
    map_bytes
}

#[test]
fn boot_with_cp932_common_events_preserves_big5_cdatabase_and_map_dialogue() {
    use crate::arithmetic::{DatabaseAddress, DatabaseKind};
    use encoding_rs::{BIG5, SHIFT_JIS};
    use wolf_data::{TextEncoding, parse_map};

    let mut cfg_bytes = vec![0u8; 42];
    cfg_bytes[0] = 16;
    cfg_bytes[4] = 60;
    let mut game_dat = build_game_dat(&cfg_bytes, "Alice mare", 320, 240, 220);
    game_dat[9] = 0x00; // legacy non-UTF-8 WOLF 2.x

    // Build non-UTF-8 CDataBase.dat mixing 12 JP template rows with 5 Big5 names including `萊蒂`.
    let mut cdb_dat = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x00, 0xC1,
    ];
    push_u32(&mut cdb_dat, 1);
    cdb_dat.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut cdb_dat, 0);
    push_u32(&mut cdb_dat, 1);
    push_u32(&mut cdb_dat, 2000);
    let jp_rows = [
        "ヒーローさん",
        "勇者",
        "ファイターさん",
        "戦士",
        "ウィッチさん",
        "魔法使い",
        "プリーストさん",
        "僧侶",
        "パイレーツさん",
        "海賊",
        "シーフさん",
        "盗賊",
    ];
    let big5_rows = ["亞連", "萊蒂", "雀兒喜", "約書亞", "費歐娜"];
    push_u32(&mut cdb_dat, (jp_rows.len() + big5_rows.len()) as u32);
    for jp in jp_rows {
        push_raw_wolf_str(&mut cdb_dat, &SHIFT_JIS.encode(jp).0);
    }
    for zh in big5_rows {
        push_raw_wolf_str(&mut cdb_dat, &BIG5.encode(zh).0);
    }
    cdb_dat.push(0xC1);

    let mut files = build_minimal_boot_files(game_dat);
    files.insert(
        "BasicData/CommonEvent.dat".into(),
        build_cp932_common_events_fixture(60),
    );
    files.insert("BasicData/CDataBase.dat".into(), cdb_dat);

    let mut assets = MiniAssets::new(files);
    let mut saves = InMemorySaveStore::default();
    let engine = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            text_encoding: TextEncoding::Auto,
            ..EngineConfig::default()
        },
    )
    .expect("boot mixed CP932/Big5 project");

    assert_eq!(engine.parse_opts.cjk_hint, Some(TextEncoding::Cp932));
    assert_eq!(
        engine
            .world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: jp_rows.len() + 1,
                field: 0,
            })
            .unwrap(),
        "萊蒂"
    );
    assert_eq!(
        engine
            .world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::Mutable,
                type_id: 0,
                row: 0,
                field: 0,
            })
            .unwrap(),
        "ヒーローさん"
    );

    let big5_cmds = [
        "「螞蟻告訴了我\n\u{3000}青蛙很壞。」",
        "「貓咪告訴了我\n\u{3000}不，其中最壞的是兔子。」",
        "什麼都不做",
    ];
    let map_bytes = build_mixed_big5_map_fixture(&big5_cmds);
    let parsed = parse_map(&map_bytes, &engine.parse_opts).unwrap().value;
    assert_eq!(parsed.label.as_str(), "マップ");
    assert_eq!(parsed.events[0].name.as_str(), "台詞１");
    for (idx, expected) in big5_cmds.iter().enumerate() {
        let ws = &parsed.events[0].pages[0].commands[idx].strings[0];
        assert_eq!(ws.encoding, TextEncoding::Big5);
        assert_eq!(ws.as_str(), *expected);
    }
}
