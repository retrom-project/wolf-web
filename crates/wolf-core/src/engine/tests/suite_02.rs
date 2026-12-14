use super::*;

#[test]
fn choice_overlay_carries_rich_text_font_size_and_outline_across_options() {
    // Issue #15 (`Drago Noka` 1.59 Simplified Chinese): option 0 specifies `\E\f[50]` while
    // option 1 (`设置`) omits it. Native WOLF concatenates all `102` options with `"\n"` in
    // one rich-text pass (`Game.exe` `sub_458E60`), so `\f[50]` and `\E` carry forward.
    let choice = ChoiceState {
        options: vec!["\\E\\f[50]新游戏".into(), "设置".into()],
        targets: vec![0, 1],
        cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
        exit_pc: 0,
        cursor: 0,
        prev_up: false,
        prev_down: false,
        prev_confirm: false,
        prev_cancel: false,
        left_target: None,
        right_target: None,
        force_exit_target: None,
        prev_left: false,
        prev_right: false,
        attached_message: None,
    };
    let mut scene = RenderScene::new(1280, 720);
    let mut metrics = FixedTextMetrics::default();
    emit_choice_overlay(
        &mut scene,
        &choice,
        1,
        [1280, 720],
        false,
        0.0,
        [890, 424],
        [640, 360],
        28,
        0,
        false,
        None,
        None,
        &[[255, 255, 255]],
        0,
        32,
        true,
        false,
        0,
        1,
        9,
        BlendMode::Normal,
        0,
        false,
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

#[test]
fn phase2_engine_writable_sys28_sys71_72_cfg4_frame_step_render_flags_timings_and_sys127_reload() {
    use crate::host::InMemorySaveStore;
    use std::collections::BTreeMap;

    struct MiniAssets(BTreeMap<String, Vec<u8>>);
    impl AssetHost for MiniAssets {
        fn exists(&self, path: &str) -> bool {
            self.0.contains_key(path)
        }
        fn read_bytes(&mut self, path: &str) -> Result<Vec<u8>, HostError> {
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| HostError::NotFound(path.to_owned()))
        }
        fn image_dimensions(&mut self, _path: &str) -> Result<[u32; 2], HostError> {
            Ok([256, 256])
        }
    }

    let push_u32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    let push_i32 = |out: &mut Vec<u8>, v: i32| out.extend_from_slice(&v.to_le_bytes());
    let push_bytes = |out: &mut Vec<u8>, b: &[u8]| {
        push_u32(out, b.len() as u32);
        out.extend_from_slice(b);
    };
    let push_str = |out: &mut Vec<u8>, s: &str| {
        let mut raw = s.as_bytes().to_vec();
        raw.push(0);
        push_bytes(out, &raw);
    };

    // Game.dat with cfg[4]=30 (30 FPS -> frame_step=2), cfg[17]=5 (EN -> 2), cfg[18]=1 (smooth),
    // cfg[34]=1 (cyclic walk), cfg[37]=1 (250 coercion), cfg[38]=1 (PMA), cfg[40]=1 (numpad diag).
    let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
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
    push_bytes(&mut game_dat, &cfg);
    push_u32(&mut game_dat, 8);
    push_str(&mut game_dat, "Phase2Title");
    push_str(&mut game_dat, "0000-0000");
    push_bytes(&mut game_dat, b"KEY");
    for _ in 0..4 {
        push_str(&mut game_dat, "");
    }
    push_str(&mut game_dat, "CharaChip/hero.png");
    let size_pos = game_dat.len();
    push_u32(&mut game_dat, 0);
    push_u32(&mut game_dat, 0);
    let word_count = 24usize;
    push_u32(&mut game_dat, word_count as u32);
    let mut words = vec![0i16; word_count];
    words[16] = 640;
    words[17] = 480;
    words[18] = 372;
    for w in words {
        game_dat.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut game_dat, 0);
    push_u32(&mut game_dat, 0);
    let declared = (game_dat.len() - 1) as u32;
    game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

    let mut empty_db = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut empty_db, 1);
    empty_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
    push_u32(&mut empty_db, 0);
    push_u32(&mut empty_db, 1);
    push_u32(&mut empty_db, 1000);
    push_u32(&mut empty_db, 0);
    empty_db.push(0xC3);

    let mut ts_dat = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xD3,
    ];
    push_u32(&mut ts_dat, 1);
    push_str(&mut ts_dat, "MainSet");
    push_str(&mut ts_dat, "MapChip/base.png");
    for _ in 1..32 {
        push_str(&mut ts_dat, "");
    }
    ts_dat.push(0xFF);
    push_u32(&mut ts_dat, 32);
    ts_dat.extend(std::iter::repeat_n(0u8, 32));
    ts_dat.push(0xFF);
    push_u32(&mut ts_dat, 32);
    for _ in 0..32 {
        push_i32(&mut ts_dat, 0);
    }
    ts_dat.push(0xD3);

    let mut files = BTreeMap::new();
    files.insert("BasicData/Game.dat".into(), game_dat);
    files.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
    files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
    files.insert("BasicData/CDataBase.dat".into(), empty_db);
    files.insert("BasicData/TileSetData.dat".into(), ts_dat);

    let mut assets = MiniAssets(files);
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
    // Writable Sys[71/72] preserved across unchanged host pointer ticks, cleared on move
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

    // set_prev_frame_timings_us wired into 124 0x3000 sel 34/35 and frame_step=2 advances 180 wait by 2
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
    // Tick 1: reads sel 34/35 and enters 4-frame wait
    engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(1), 24);
    assert_eq!(engine.world.globals.number(2), 18);
    assert_eq!(engine.world.globals.number(3), 0);
    // Tick 2: wait decrements 4 -> 2
    engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(3), 0);
    // Tick 3: wait decrements 2 -> 0 -> Ready -> V[3] = 99!
    engine.step_tick(&moved, &mut assets, &mut saves).unwrap();
    assert_eq!(engine.world.globals.number(3), 99);

    // Sys[127] = 1 strips scene.tiles from create_snapshot()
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
fn cmp3x_commit5a_choice_space_sys26_margins_and_center_align() {
    let mut scene = RenderScene::new(1280, 720);
    let choice = ChoiceState {
        options: vec!["<C>\\space[40]通常".into(), "スキップ".into()],
        targets: vec![0, 0],
        cancel_mode: crate::vm::ChoiceCancelMode::Disallow,
        exit_pc: 0,
        cursor: 0,
        prev_up: false,
        prev_down: false,
        prev_confirm: false,
        prev_cancel: false,
        left_target: None,
        right_target: None,
        force_exit_target: None,
        prev_left: false,
        prev_right: false,
        attached_message: None,
    };
    let mut metrics = FixedTextMetrics::default();
    let rects = emit_choice_overlay_with_margins(
        &mut scene,
        &choice,
        1,
        [1280, 720],
        false,
        500.0,
        [640, 300],
        [640, 170],
        28,
        0,
        false,
        None,
        None,
        &[],
        0,
        32,
        true,
        false,
        0,
        1,
        9,
        BlendMode::Normal,
        0,
        false,
        350,
        [24, 24],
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
