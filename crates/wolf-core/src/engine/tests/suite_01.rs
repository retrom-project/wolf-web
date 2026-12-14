use super::*;

#[test]
fn choice_overlay_anchors_sys3_top_center_fits_compact_320x240_and_culls_offscreen() {
    let mut metrics = FixedTextMetrics::default();
    let make_choice = |opts: &[&str]| ChoiceState {
        options: opts.iter().map(|s| (*s).to_owned()).collect(),
        targets: vec![0; opts.len()],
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

    // 1. Compact 320x240 at Sys[3]=200 (top-center), Sys[4]=160, font=10 (3 CJK options)
    let mut sc1 = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc1,
        &make_choice(&["开始", "继续", "离开"]),
        1,
        [320, 240],
        false,
        160.0,
        [200, 160],
        [160, 85],
        10,
        0,
        true,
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
        &mut metrics,
    );
    assert_all_within_viewport(&sc1, [320, 240]);
    let box_quad = sc1
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_100))
        .unwrap();
    if let QuadGeometry::Rect { x, y, width, .. } = box_quad.geometry {
        assert!(
            ((x + width * 0.5) - 200.0).abs() < 0.01,
            "Sys[3] must center box horizontally"
        );
        assert!((y - 160.0).abs() < 0.01, "Sys[4] must anchor box top");
    } else {
        panic!("expected rect");
    }
    assert_eq!(sc1.text_overlays.len(), 3);

    // 2. Compact 320x240 at Sys[3]=250, Sys[4]=175, font=12 (3 katakana/kanji options)
    let mut sc2 = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc2,
        &make_choice(&["　スタート", "コンティニュー", "  ゲーム終了"]),
        1,
        [320, 240],
        false,
        160.0,
        [250, 175],
        [160, 85],
        12,
        0,
        true,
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
        &mut metrics,
    );
    assert_all_within_viewport(&sc2, [320, 240]);
    assert_eq!(sc2.text_overlays.len(), 3);

    // 3. Sentinel `-1` and explicit `Sys[3] == default_sys3 == 160` BOTH center horizontally at `160`!
    let mut sc_def = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_def,
        &make_choice(&["Yes", "No"]),
        1,
        [320, 240],
        false,
        160.0,
        [-1, -1],
        [160, 85],
        12,
        0,
        true,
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
        &mut metrics,
    );
    assert_all_within_viewport(&sc_def, [320, 240]);
    assert_eq!(sc_def.text_overlays.len(), 2);
    if let QuadGeometry::Rect { x, width, .. } = sc_def
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_100))
        .unwrap()
        .geometry
    {
        assert!(((x + width * 0.5) - 160.0).abs() < 0.01);
    }

    // 3b. `Sys[3] == 160 == default_sys3` + `show_window_box == false` (`Sys[14] == 0`):
    // centers horizontally at `x = 160`, omits `900_100..=900_104` window frame, keeps cursor & text!
    let mut sc_fe2 = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_fe2,
        &make_choice(&["はじめから", "つづきから"]),
        1,
        [320, 240],
        false,
        160.0,
        [160, 130],
        [160, 85],
        12,
        0,
        false,
        None,
        None,
        &[],
        0,
        32,
        true,
        false,
        1,
        1,
        9,
        BlendMode::Normal,
        0,
        false,
        &mut metrics,
    );
    assert_all_within_viewport(&sc_fe2, [320, 240]);
    assert!(
        sc_fe2
            .quads
            .iter()
            .all(|q| !matches!(q.layer, RenderLayer::UiPicture(900_100..=900_108))),
        "Sys[14] == 0 must omit built-in 102 window box quads"
    );
    let cursor_quad = sc_fe2
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_109))
        .unwrap();
    if let QuadGeometry::Rect { x, width, .. } = cursor_quad.geometry {
        assert!(
            ((x + width * 0.5) - 160.0).abs() < 0.01,
            "Sys[3]=160 == default_sys3 must still center horizontally at 160"
        );
    } else {
        panic!("expected rect");
    }
    assert_eq!(sc_fe2.text_overlays.len(), 2);

    // 4. Off-screen hiding sentinels (`-1000, -1000` and `Sys[4] >= vh`) cull cleanly to 0 quads!
    for off in [[-1000, -1000], [310, 376]] {
        let mut sc_off = RenderScene::new(640, 360);
        emit_choice_overlay(
            &mut sc_off,
            &make_choice(&["A", "B"]),
            1,
            [640, 360],
            false,
            240.0,
            off,
            [320, 170],
            16,
            0,
            true,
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
            &mut metrics,
        );
        assert!(sc_off.quads.is_empty());
        assert!(sc_off.text_overlays.is_empty());
    }

    // 5. Native `Sys[21]` drop shadow & `default_outline_width = 0` (`Circle` vs `Fire Embrace II`):
    // - `shadow == 0` (`Circle`): single foreground run with `outline_width == 0` (no 360° halo).
    assert_eq!(sc_def.text_overlays[0].runs.len(), 1);
    assert!(matches!(
        sc_def.text_overlays[0].runs[0].kind,
        crate::render_scene::DynamicTextRunKind::Text {
            outline_width: 0,
            ..
        }
    ));
    // - `shadow == 1` (`Fire Embrace II`): pure-black shadow run at `(+1, +1)` BEFORE foreground.
    let mut sc_shadow = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_shadow,
        &make_choice(&["Yes"]),
        1,
        [320, 240],
        false,
        160.0,
        [-1, -1],
        [160, 85],
        12,
        0,
        true,
        None,
        None,
        &[],
        0,
        32,
        true,
        false,
        1,
        1,
        9,
        BlendMode::Normal,
        0,
        false,
        &mut metrics,
    );
    let ov_sh = &sc_shadow.text_overlays[0];
    assert_eq!(ov_sh.runs.len(), 2);
    assert!(matches!(
        ov_sh.runs[0].kind,
        crate::render_scene::DynamicTextRunKind::Text {
            color_rgb: [0, 0, 0],
            outline_width: 0,
            ..
        }
    ));
    assert!(matches!(
        ov_sh.runs[1].kind,
        crate::render_scene::DynamicTextRunKind::Text {
            color_rgb: [255, 255, 255],
            outline_width: 0,
            ..
        }
    ));
    assert_eq!(ov_sh.runs[0].x, ov_sh.runs[1].x);
    assert_eq!(ov_sh.runs[0].y, ov_sh.runs[1].y);
    assert_eq!(ov_sh.runs[0].backbuffer_offset, [1, 1]);
    assert_eq!(ov_sh.runs[1].backbuffer_offset, [0, 0]);

    // 6. `#652` Misao HD (`640x360`, `base_screen_scale = 2`): choice layout uses `cursor_scale = 2`
    // so consecutive odd `\my[-9]` shifts accumulate in sub-units without per-tag truncation loss.
    let mut sc_hd = RenderScene::new(640, 360);
    emit_choice_overlay(
        &mut sc_hd,
        &make_choice(&[r"A\my[-9]\my[-9]B"]),
        1,
        [640, 360],
        false,
        240.0,
        [-1, -1],
        [320, 170],
        15,
        0,
        true,
        None,
        None,
        &[],
        0,
        32,
        true,
        false,
        0,
        2,
        9,
        BlendMode::Normal,
        0,
        false,
        &mut metrics,
    );
    let ov_hd = &sc_hd.text_overlays[0];
    assert_eq!(ov_hd.runs.len(), 2);
    assert_eq!(
        ov_hd.runs[1].y - ov_hd.runs[0].y,
        -9,
        "base_screen_scale=2 on 640x360 must divide combined -18 by 2 -> -9px"
    );
}

#[test]
fn wave13_choice_cursor_blend_sys22_cfg12_spacing_and_snap_coords() {
    assert_eq!(decode_system_blend_mode(0), BlendMode::Normal);
    assert_eq!(decode_system_blend_mode(1), BlendMode::Add);
    assert_eq!(decode_system_blend_mode(2), BlendMode::Sub);
    assert_eq!(decode_system_blend_mode(3), BlendMode::Multiply);
    assert_eq!(decode_system_blend_mode(99), BlendMode::Normal);

    let mut metrics = FixedTextMetrics::default();
    let choice = ChoiceState {
        options: vec!["First".into(), "Second".into()],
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

    // 1. Default cfg[12]=9 + Sys[22]=1 (Add)
    let mut sc_compact = RenderScene::new(640, 480);
    emit_choice_overlay(
        &mut sc_compact,
        &choice,
        1,
        [640, 480],
        false,
        320.0,
        [-1, -1],
        [320, 170],
        14,
        0,
        true,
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
        decode_system_blend_mode(1),
        0,
        false,
        &mut metrics,
    );
    let cursor_add = sc_compact
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_109))
        .unwrap();
    assert_eq!(cursor_add.blend, BlendMode::Add);
    let pitch_compact = sc_compact.text_overlays[1].rect[1] - sc_compact.text_overlays[0].rect[1];

    // 2. Wider cfg[12]=24 + Sys[22]=3 (Multiply) + cfg[14] integer coordinate snap
    let mut sc_wide = RenderScene::new(640, 480);
    emit_choice_overlay(
        &mut sc_wide,
        &choice,
        1,
        [640, 480],
        false,
        320.0,
        [-1, -1],
        [320, 170],
        14,
        0,
        true,
        None,
        None,
        &[],
        0,
        32,
        true,
        false,
        0,
        1,
        24,
        decode_system_blend_mode(3),
        0,
        true,
        &mut metrics,
    );
    let cursor_mul = sc_wide
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_109))
        .unwrap();
    assert_eq!(cursor_mul.blend, BlendMode::Multiply);
    let pitch_wide = sc_wide.text_overlays[1].rect[1] - sc_wide.text_overlays[0].rect[1];
    assert!(
        pitch_wide > pitch_compact,
        "cfg[12]=24 pitch ({pitch_wide}) must exceed cfg[12]=9 pitch ({pitch_compact})"
    );
    for ov in &sc_wide.text_overlays {
        assert_eq!(ov.rect[0].fract(), 0.0, "cfg[14]>=1 must snap X to integer");
        assert_eq!(ov.rect[1].fract(), 0.0, "cfg[14]>=1 must snap Y to integer");
    }
}

#[test]
fn wave13_boot_defaults_cfg_getters_and_font_slot_5_syss67() {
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

    // Build minimal Game.dat with explicit Wave 13 cfg bytes
    let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
    let mut cfg = vec![0u8; 40];
    cfg[0] = 32; // tile_size
    cfg[1] = 4; // player dirs
    cfg[2] = 8; // event dirs
    cfg[5] = 1; // shadows enabled
    cfg[7] = 3; // patterns
    cfg[8] = 1; // full-tile steps
    cfg[10] = (-2_i8) as u8; // char_spacing_squeeze = -2
    cfg[11] = 4; // message line spacing = 4
    cfg[12] = 18; // choice line spacing = 18
    cfg[14] = 1; // snap_integer_coords = true
    cfg[17] = 5; // EN language ID -> `124 0x3000 sel 24` == 2 (IDA `0x9FDBB9`; cfg[20] & Sys[141] unmapped in 3.72)
    cfg[18] = 1; // smooth scaling default -> Sys[140] = 1
    cfg[36] = 2; // collision layer limit = 2
    push_bytes(&mut game_dat, &cfg);
    push_u32(&mut game_dat, 8);
    push_str(&mut game_dat, "Wave13Title");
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
    words[18] = 369;
    for w in words {
        game_dat.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut game_dat, 0);
    push_u32(&mut game_dat, 0);
    let declared = (game_dat.len() - 1) as u32;
    game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

    // Minimal empty database (valid UTF-8 v0xC3)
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

    // Minimal valid TileSetData.dat (32-slot UTF-8 v0xD3)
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

    let mut map = BTreeMap::new();
    map.insert("BasicData/Game.dat".into(), game_dat);
    map.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
    map.insert("BasicData/DataBase.dat".into(), empty_db.clone());
    map.insert("BasicData/CDataBase.dat".into(), empty_db);
    map.insert("BasicData/TileSetData.dat".into(), ts_dat);

    let mut assets = MiniAssets(map);
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Boot system variable defaults
    assert_eq!(engine.world.systems.number(7), 0);
    assert_eq!(engine.world.systems.number(17), -1);
    assert_eq!(engine.world.systems.number(18), -1);
    assert_eq!(engine.world.systems.number(19), -1);
    assert_eq!(engine.world.systems.number(22), 0);
    assert_eq!(engine.world.systems.number(37), 1);
    for slot in 87..=91 {
        assert_eq!(engine.world.systems.number(slot), -1);
    }
    assert_eq!(engine.world.systems.number(85), 0);
    assert_eq!(engine.world.systems.number(113), 0);
    assert_eq!(engine.world.systems.number(114), 369);
    assert_eq!(engine.world.systems.number(125), 5);
    assert_eq!(engine.world.systems.number(131), 0);
    assert_eq!(engine.world.systems.number(132), 0);
    assert_eq!(engine.world.systems.number(134), 1);
    assert_eq!(engine.world.systems.number(135), 1);
    assert_eq!(engine.world.systems.number(136), 1000);
    assert_eq!(engine.world.systems.number(140), 1);
    assert_eq!(engine.world.systems.number(143), 0);
    assert_eq!(engine.world.systems.number(150), 0);
    assert_eq!(engine.world.systems.number(163), 1);
    assert_eq!(engine.world.game_language_id, 2);
    // Read-only Game.dat config getters Sys[155..=160]
    assert_eq!(engine.world.systems.number(155), 8);
    assert_eq!(engine.world.systems.number(156), 1);
    assert_eq!(engine.world.systems.number(157), -2);
    assert_eq!(engine.world.systems.number(158), 4);
    assert_eq!(engine.world.systems.number(159), 18);
    assert_eq!(engine.world.systems.number(160), 2);
    // cfg[10] & cfg[14] runtime wiring
    assert_eq!(engine.world.default_char_spacing_squeeze, -2);
    assert!(engine.pictures.snap_text_coords());

    // SysS[70] gamepad type boot default & live `input.pad_connected` sync (`GamePro.exe` `0x9d7933`)
    assert_eq!(engine.world.systems.string(70), "");
    let mut connected_in = InputState {
        pad_connected: true,
        ..InputState::default()
    };
    engine
        .step_tick(&connected_in, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.systems.string(70), "XBOX_360");
    connected_in.pad_connected = false;
    engine
        .step_tick(&connected_in, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.systems.string(70), "");

    // SysS[67] 5th font slot override (while keeping 4-slot `font_slot_overrides()` compat)
    engine.world.systems.set_string(62, "FontA".into()).unwrap();
    engine
        .world
        .systems
        .set_string(67, "FontFifth".into())
        .unwrap();
    assert_eq!(
        engine.font_slot_overrides(),
        [Some("FontA"), None, None, None]
    );
    assert_eq!(
        engine.font_slot_overrides_all(),
        [Some("FontA"), None, None, None, Some("FontFifth")]
    );
}

#[test]
fn wave13c_wolf220_cfg35_absent_spacing_scale_and_choice_cursor_9slice_snug_width() {
    use crate::host::InMemorySaveStore;
    use std::collections::BTreeMap;

    // 1. WOLF 2.20 (`cfg.len() == 22 < 36`, `tile_size = 16`, `cfg[11] = 6` like `The Boogie Man`):
    //    absent `cfg[35]` must set `world.spacing_scale == 16` (NOT 32!).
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
        fn image_dimensions(&mut self, path: &str) -> Result<[u32; 2], HostError> {
            if path.eq_ignore_ascii_case("SystemFile/CursorBase.png") {
                Ok([18, 18])
            } else {
                Ok([256, 256])
            }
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

    let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
    let mut cfg = vec![0u8; 22]; // cfg.len() == 22 < 36 (no cfg[35]!)
    cfg[0] = 16; // 16px tiles (320x240 WOLF 2.20)
    cfg[1] = 4;
    cfg[7] = 3;
    cfg[8] = 1;
    cfg[11] = 6; // default_line_spacing = 6
    push_bytes(&mut game_dat, &cfg);
    push_u32(&mut game_dat, 8);
    push_str(&mut game_dat, "BoogieStyle220");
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
    words[16] = 320;
    words[17] = 240;
    words[18] = 220;
    for w in words {
        game_dat.extend_from_slice(&w.to_le_bytes());
    }
    push_u32(&mut game_dat, 0);
    push_u32(&mut game_dat, 0);
    let declared = (game_dat.len() - 1) as u32;
    game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());

    // SysDB with types 0..=10 where SysDB[10][2] field 0 = "SystemFile/CursorBase.png"
    let mut sys_db = vec![
        0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x55, 0x46, 0x4D, 0x00, 0xC3,
    ];
    push_u32(&mut sys_db, 11);
    for t in 0..11 {
        sys_db.extend_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        push_u32(&mut sys_db, 0);
        if t == 10 {
            push_u32(&mut sys_db, 1);
            push_u32(&mut sys_db, 2000);
            push_u32(&mut sys_db, 3);
            push_str(&mut sys_db, "");
            push_str(&mut sys_db, "SystemFile/WindowBase.png");
            push_str(&mut sys_db, "SystemFile/CursorBase.png");
        } else {
            push_u32(&mut sys_db, 1);
            push_u32(&mut sys_db, 1000);
            push_u32(&mut sys_db, 0);
        }
    }
    sys_db.push(0xC3);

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
    files.insert("BasicData/SysDatabase.dat".into(), sys_db);
    files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
    files.insert("BasicData/CDataBase.dat".into(), empty_db);
    files.insert("BasicData/TileSetData.dat".into(), ts_dat);

    let mut assets = MiniAssets(files);
    let mut saves = InMemorySaveStore::default();
    let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    assert_eq!(engine.world.default_line_spacing, 6);
    assert_eq!(
        engine.world.spacing_scale, 16,
        "WOLF 2.20 absent cfg[35] with 16px tiles must default spacing_scale to 16"
    );
    assert_eq!(
        engine.resolve_cursor_skin(&mut assets),
        Some(("SystemFile/CursorBase.png".into(), [18, 18]))
    );

    // 2. Choice cursor renders 9-slice `SysDB[10][2]` quads + snug width when `!show_window_box`
    let mut metrics = FixedTextMetrics::default();
    let choice = ChoiceState {
        options: vec!["Yes".into(), "No".into()],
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
    let mut sc_skin = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_skin,
        &choice,
        1,
        [320, 240],
        false,
        160.0,
        [160, 120],
        [160, 85],
        12,
        0,
        false,
        None,
        Some(("SystemFile/CursorBase.png", [18, 18])),
        &[],
        6,
        16,
        true,
        false,
        0,
        1,
        9,
        BlendMode::Add,
        0,
        false,
        &mut metrics,
    );
    let cursor_quads: Vec<_> = sc_skin
        .quads
        .iter()
        .filter(|q| q.layer == RenderLayer::UiPicture(900_109))
        .collect();
    assert_eq!(
        cursor_quads.len(),
        9,
        "9-slice cursor skin must emit 9 quads on layer 900_109"
    );
    assert!(cursor_quads.iter().all(|q| {
        q.texture == TextureRef::ImagePath("SystemFile/CursorBase.png".into())
            && q.blend == BlendMode::Add
    }));
    let min_x = cursor_quads
        .iter()
        .map(|q| match q.geometry {
            QuadGeometry::Rect { x, .. } => x,
            _ => panic!("expected rect"),
        })
        .fold(f32::INFINITY, f32::min);
    let max_x = cursor_quads
        .iter()
        .map(|q| match q.geometry {
            QuadGeometry::Rect { x, width, .. } => x + width,
            _ => panic!("expected rect"),
        })
        .fold(f32::NEG_INFINITY, f32::max);
    let cursor_w = max_x - min_x;
    assert!(
        cursor_w < 50.0,
        "snug !show_window_box Yes/No cursor width ({cursor_w}) must be < 50px (not forced to 64px)"
    );
    assert!(
        ((min_x + max_x) * 0.5 - 160.0).abs() < 0.01,
        "snug cursor must stay centered on anchor_x=160"
    );
    // Option text sits centered horizontally inside the snug cursor box
    let yes_rect = sc_skin.text_overlays[0].rect;
    assert!(
        ((yes_rect[0] + yes_rect[2] * 0.5) - 160.0).abs() < 0.01,
        "Yes text center must align with anchor_x=160"
    );

    // 3. Fallback to single SolidWhite quad when `cursor_skin` is None
    let mut sc_fallback = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_fallback,
        &choice,
        1,
        [320, 240],
        false,
        160.0,
        [160, 120],
        [160, 85],
        12,
        0,
        false,
        None,
        None,
        &[],
        6,
        16,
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
    let fb_quads: Vec<_> = sc_fallback
        .quads
        .iter()
        .filter(|q| q.layer == RenderLayer::UiPicture(900_109))
        .collect();
    assert_eq!(fb_quads.len(), 1);
    assert_eq!(fb_quads[0].texture, TextureRef::SolidWhite);
}

#[test]
fn boot_honors_base_screen_scale_for_hd_backing_render_scale() {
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

    let make_game_dat = |w: i16, h: i16, base_scale: u8| -> Vec<u8> {
        let mut game_dat = vec![0x00, 0x57, 0x00, 0x00, 0x4F, 0x4C, 0x00, 0x46, 0x4D, 0x55];
        let mut cfg = vec![0u8; 36];
        cfg[0] = 32;
        cfg[1] = 8;
        cfg[4] = 60;
        cfg[32] = base_scale;
        push_bytes(&mut game_dat, &cfg);
        push_u32(&mut game_dat, 8);
        push_str(&mut game_dat, "HdScaleTest");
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
        words[16] = w;
        words[17] = h;
        words[18] = 350;
        for word in words {
            game_dat.extend_from_slice(&word.to_le_bytes());
        }
        push_u32(&mut game_dat, 0);
        push_u32(&mut game_dat, 0);
        let declared = (game_dat.len() - 1) as u32;
        game_dat[size_pos..size_pos + 4].copy_from_slice(&declared.to_le_bytes());
        game_dat
    };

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

    let mut base_files = BTreeMap::new();
    base_files.insert("BasicData/SysDatabase.dat".into(), empty_db.clone());
    base_files.insert("BasicData/DataBase.dat".into(), empty_db.clone());
    base_files.insert("BasicData/CDataBase.dat".into(), empty_db);
    base_files.insert("BasicData/TileSetData.dat".into(), ts_dat);

    // 1. 640x360 with WOLF 3.x cfg[32]=2 -> render_scale=2 (1280x720 HiDPI backing)
    let mut hd_files = base_files.clone();
    hd_files.insert("BasicData/Game.dat".into(), make_game_dat(640, 360, 2));
    let mut assets = MiniAssets(hd_files);
    let mut saves = InMemorySaveStore::default();
    let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    assert_eq!(engine.viewport, [640, 360]);
    assert_eq!(engine.render_scale, 2);
    assert_eq!(engine.backing_dimensions(), [1280, 720]);

    // 2. 1280x720 with cfg[32]=2 would exceed 1920x1080 -> capped to render_scale=1
    let mut capped_files = base_files;
    capped_files.insert("BasicData/Game.dat".into(), make_game_dat(1280, 720, 2));
    let mut assets_capped = MiniAssets(capped_files);
    let mut saves_capped = InMemorySaveStore::default();
    let engine_capped = WolfEngine::boot(
        &mut assets_capped,
        &mut saves_capped,
        EngineConfig::default(),
    )
    .unwrap();
    assert_eq!(engine_capped.viewport, [1280, 720]);
    assert_eq!(engine_capped.render_scale, 1);
    assert_eq!(engine_capped.backing_dimensions(), [1280, 720]);
}
