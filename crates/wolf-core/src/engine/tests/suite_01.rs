use super::*;

fn assert_choice_anchoring_and_culling(metrics: &mut FixedTextMetrics) {
    // 1. Compact 320x240 at Sys[3]=200 (top-center), Sys[4]=160, font=10 (3 CJK options)
    let mut sc1 = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc1,
        &make_choice(&["开始", "继续", "离开"]),
        &ChoiceOverlayParams {
            sys_pos: [200, 160],
            default_choice_font: 10,
            ..Default::default()
        },
        metrics,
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
        &ChoiceOverlayParams {
            sys_pos: [250, 175],
            ..Default::default()
        },
        metrics,
    );
    assert_all_within_viewport(&sc2, [320, 240]);
    assert_eq!(sc2.text_overlays.len(), 3);

    // 3. Sentinel `-1` and explicit `Sys[3] == default_sys3 == 160` BOTH center horizontally at `160`!
    let mut sc_def = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_def,
        &make_choice(&["Yes", "No"]),
        &ChoiceOverlayParams::default(),
        metrics,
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

    // 3b. `Sys[3] == 160 == default_sys3` + `show_window_box == false` (`Sys[14] == 0`)
    let mut sc_fe2 = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_fe2,
        &make_choice(&["はじめから", "つづきから"]),
        &ChoiceOverlayParams {
            sys_pos: [160, 130],
            show_window_box: false,
            shadow_offset: 1,
            ..Default::default()
        },
        metrics,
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
            &ChoiceOverlayParams {
                viewport: [640, 360],
                msg_y: 240.0,
                sys_pos: off,
                default_sys_pos: [320, 170],
                default_choice_font: 16,
                ..Default::default()
            },
            metrics,
        );
        assert!(sc_off.quads.is_empty());
        assert!(sc_off.text_overlays.is_empty());
    }

    // 5a. `shadow == 0` (`Circle`): single foreground run with `outline_width == 0`.
    assert_eq!(sc_def.text_overlays[0].runs.len(), 1);
    assert!(matches!(
        sc_def.text_overlays[0].runs[0].kind,
        crate::render_scene::DynamicTextRunKind::Text {
            outline_width: 0,
            ..
        }
    ));
}

#[test]
fn choice_overlay_anchors_sys3_top_center_fits_compact_320x240_and_culls_offscreen() {
    let mut metrics = FixedTextMetrics::default();
    assert_choice_anchoring_and_culling(&mut metrics);

    // 5b. `shadow == 1` (`Fire Embrace II`): pure-black shadow run at `(+1, +1)` BEFORE foreground.
    let mut sc_shadow = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_shadow,
        &make_choice(&["Yes"]),
        &ChoiceOverlayParams {
            shadow_offset: 1,
            ..Default::default()
        },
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
    let mut sc_hd = RenderScene::new(640, 360);
    emit_choice_overlay(
        &mut sc_hd,
        &make_choice(&[r"A\my[-9]\my[-9]B"]),
        &ChoiceOverlayParams {
            viewport: [640, 360],
            msg_y: 240.0,
            default_sys_pos: [320, 170],
            default_choice_font: 15,
            base_screen_scale: 2,
            ..Default::default()
        },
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
    let choice = make_choice(&["First", "Second"]);

    // 1. Default cfg[12]=9 + Sys[22]=1 (Add)
    let mut sc_compact = RenderScene::new(640, 480);
    emit_choice_overlay(
        &mut sc_compact,
        &choice,
        &ChoiceOverlayParams {
            viewport: [640, 480],
            msg_y: 320.0,
            default_sys_pos: [320, 170],
            default_choice_font: 14,
            choice_cursor_blend: decode_system_blend_mode(1),
            ..Default::default()
        },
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
        &ChoiceOverlayParams {
            viewport: [640, 480],
            msg_y: 320.0,
            default_sys_pos: [320, 170],
            default_choice_font: 14,
            choice_line_spacing: 24,
            choice_cursor_blend: decode_system_blend_mode(3),
            snap_integer_coords: true,
            ..Default::default()
        },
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
    cfg[17] = 5; // EN language ID -> `124 0x3000 sel 24` == 2
    cfg[18] = 1; // smooth scaling default -> Sys[140] = 1
    cfg[36] = 2; // collision layer limit = 2

    let game_dat = build_game_dat(&cfg, "Wave13Title", 640, 480, 369);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // Boot system variable defaults
    for (slot, expected) in [
        (7, 0),
        (17, -1),
        (18, -1),
        (19, -1),
        (22, 0),
        (37, 1),
        (85, 0),
        (113, 0),
        (114, 369),
        (125, 5),
        (131, 0),
        (132, 0),
        (134, 1),
        (135, 1),
        (136, 0),
        (140, 1),
        (143, 0),
        (146, 1),
        (150, 0),
        (163, 1),
        (155, 8),
        (156, 1),
        (157, -2),
        (158, 4),
        (159, 18),
        (160, 2),
    ] {
        assert_eq!(engine.world.systems.number(slot), expected, "Sys[{slot}]");
    }
    for slot in 87..=91 {
        assert_eq!(engine.world.systems.number(slot), -1);
    }
    assert_eq!(engine.world.game_language_id, 2);
    assert_eq!(engine.world.default_char_spacing_squeeze, -2);
    assert!(engine.pictures.snap_text_coords());

    // SysS[52] (`[読]起動データフォルダ`), SysS[73] (`[読]Basicﾃﾞｰﾀﾌｫﾙﾀﾞ`), SysS[76] (`[読]OSの言語名`)
    assert_eq!(engine.world.systems.string(52), "Data/");
    assert_eq!(engine.world.systems.string(73), "BasicData");
    assert_eq!(engine.world.systems.string(76), "Japanese");

    // SysS[70] (gamepad device name) and SysS[71] (gamepad type) boot empty and sync live.
    assert_eq!(engine.world.systems.string(70), "");
    assert_eq!(engine.world.systems.string(71), "");
    let mut connected_in = InputState {
        pad_connected: true,
        ..InputState::default()
    };
    engine
        .step_tick(&connected_in, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.systems.string(70), "XBOX 360 Controller");
    assert_eq!(engine.world.systems.string(71), "XBOX_360");
    connected_in.pad_connected = false;
    engine
        .step_tick(&connected_in, &mut assets, &mut saves)
        .unwrap();
    assert_eq!(engine.world.systems.string(70), "");
    assert_eq!(engine.world.systems.string(71), "");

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
    let mut cfg = vec![0u8; 22]; // cfg.len() == 22 < 36 (no cfg[35]!)
    cfg[0] = 16; // 16px tiles (320x240 WOLF 2.20)
    cfg[1] = 4;
    cfg[7] = 3;
    cfg[8] = 1;
    cfg[11] = 6; // default_line_spacing = 6
    let game_dat = build_game_dat(&cfg, "BoogieStyle220", 320, 240, 220);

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

    let mut files = build_minimal_boot_files(game_dat);
    files.insert("BasicData/SysDatabase.dat".into(), sys_db);
    let mut assets = MiniAssets {
        files,
        cursor_skin_dims: Some([18, 18]),
    };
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
    let choice = make_choice(&["Yes", "No"]);
    let mut sc_skin = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc_skin,
        &choice,
        &ChoiceOverlayParams {
            sys_pos: [160, 120],
            show_window_box: false,
            cursor_skin: Some(("SystemFile/CursorBase.png", [18, 18])),
            spacing_scale: 16,
            choice_cursor_blend: BlendMode::Add,
            ..Default::default()
        },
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
        &ChoiceOverlayParams {
            sys_pos: [160, 120],
            show_window_box: false,
            spacing_scale: 16,
            ..Default::default()
        },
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
    let make_hd_game = |w: i16, h: i16, base_scale: u8| {
        let mut cfg = vec![0u8; 36];
        cfg[0] = 32;
        cfg[1] = 8;
        cfg[4] = 60;
        cfg[32] = base_scale;
        build_game_dat(&cfg, "HdScaleTest", w, h, 350)
    };

    // 1. 640x360 with WOLF 3.x cfg[32]=2 -> render_scale=2 (1280x720 HiDPI backing)
    let mut assets = MiniAssets::new(build_minimal_boot_files(make_hd_game(640, 360, 2)));
    let mut saves = InMemorySaveStore::default();
    let engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    assert_eq!(engine.viewport, [640, 360]);
    assert_eq!(engine.render_scale, 2);
    assert_eq!(engine.backing_dimensions(), [1280, 720]);

    // 2. 1280x720 with cfg[32]=2 would exceed 1920x1080 -> capped to render_scale=1
    let mut assets_capped = MiniAssets::new(build_minimal_boot_files(make_hd_game(1280, 720, 2)));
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

#[test]
fn issues_88_89_90_91_101_sys_defaults_readonly_syss_party_sync_and_parallax_link() {
    use crate::arithmetic::StringVarAddress;
    use crate::world::{ExecLocation, VarContext};

    // 1. 640x480 boot defaults (#88, #89, #90, #91)
    let mut cfg = vec![0u8; 41];
    cfg[0] = 32;
    cfg[1] = 8;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "SysDefaults640", 640, 480, 373);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();

    // #90 numeric defaults: Sys[40]=75, Sys[41]=200, Sys[42]=1, Sys[136]=0, Sys[146]=1
    assert_eq!(engine.world.systems.number(40), 75);
    assert_eq!(engine.world.systems.number(41), 200);
    assert_eq!(engine.world.systems.number(42), 1);
    assert_eq!(engine.world.systems.number(136), 0);
    assert_eq!(engine.world.systems.number(146), 1);

    // #88/#89/#91 string defaults
    assert_eq!(engine.world.systems.string(52), "Data/");
    assert_eq!(engine.world.systems.string(73), "BasicData");
    assert_eq!(engine.world.systems.string(75), "");
    assert_eq!(engine.world.systems.string(76), "Japanese");
    assert_eq!(engine.world.systems.string(70), "");
    assert_eq!(engine.world.systems.string(71), "");

    // #88 SysS[55] live event execution path
    engine.world.current_exec_location = Some(ExecLocation::MapPage {
        map_id: 0,
        event_id: 0,
        page_index: 0,
        pc: 26,
    });
    assert_eq!(
        engine
            .world
            .read_string_with_ctx(StringVarAddress::System(55), VarContext::default())
            .unwrap(),
        "Map0 Ev0 P1 line27"
    );
    assert_eq!(
        engine
            .world
            .expand_text(r"\sysS[55]", VarContext::default())
            .unwrap(),
        "Map0 Ev0 P1 line27"
    );

    // #101 read-only SysS write guard prevents script writes from polluting saves
    for ro in [19, 25, 33, 52, 55, 70, 71, 73, 75, 76, 79, 80] {
        let before = engine.world.systems.string(ro).to_owned();
        engine
            .world
            .write_string_with_ctx(
                StringVarAddress::System(ro),
                "POLLUTED".into(),
                VarContext::default(),
            )
            .unwrap();
        assert_eq!(
            engine.world.systems.string(ro),
            before,
            "SysS[{ro}] must ignore script writes"
        );
    }

    // #91 SysS[11..=15] party member graphic sync (both actor -> SysS and SysS -> scene)
    let wstr = |s: &str| wolf_data::WolfString {
        span: wolf_data::Span::new(0, 0),
        raw: s.as_bytes().to_vec(),
        text: s.to_owned(),
        encoding: wolf_data::TextEncoding::Utf8,
    };
    let map = wolf_data::Map {
        version: 100,
        is_utf8: true,
        compressed: false,
        had_guidelines_notice: false,
        unknown_byte_24: 0,
        label: wstr("Map000"),
        tileset: 0,
        width: 10,
        height: 10,
        unknown: None,
        layers: 1,
        tiles: Some(vec![0; 100]),
        tiles_span: wolf_data::Span::new(0, 0),
        events: vec![],
    };
    let ts = wolf_data::TileSet {
        span: wolf_data::Span::new(0, 0),
        name: wstr("base"),
        images: vec![wstr(""); 16],
        tags: vec![0; 512],
        flags_marker: 0,
        flags: vec![0; 512],
    };
    let mut scene = MapScene::load(0, &map, ts, None, [5, 5], &engine.world).unwrap();
    scene.write_actor_graphic(-3, "CharaChip/Ally1.png".into(), &mut engine.world);
    scene.write_actor_graphic(-7, "CharaChip/Ally5.png".into(), &mut engine.world);
    scene.sync_actor_props_to_world(&mut engine.world);
    assert_eq!(engine.world.systems.string(11), "CharaChip/Ally1.png");
    assert_eq!(engine.world.systems.string(15), "CharaChip/Ally5.png");
    engine
        .world
        .write_string_with_ctx(
            StringVarAddress::System(12),
            "CharaChip/Ally2.png".into(),
            VarContext::default(),
        )
        .unwrap();
    scene.apply_pending_world_writes(&mut engine.world);
    scene.sync_actor_props_to_world(&mut engine.world);
    assert_eq!(engine.world.systems.string(12), "CharaChip/Ally2.png");

    // #101 SysS[30] linked to Sys[66] (inline spec sets Sys[66]=-2; empty sets Sys[66]=-1)
    engine
        .world
        .write_string_with_ctx(
            StringVarAddress::System(30),
            "Picture/Sky.png\n4\n-2\n100".into(),
            VarContext::default(),
        )
        .unwrap();
    scene.parallax.sync_from_world(&mut engine.world);
    assert_eq!(engine.world.systems.number(66), -2);
    assert_eq!(engine.world.systems.number(67), 4);
    assert_eq!(engine.world.systems.number(68), -2);
    assert_eq!(engine.world.systems.string(30), "Picture/Sky.png");

    engine
        .world
        .write_string_with_ctx(
            StringVarAddress::System(30),
            String::new(),
            VarContext::default(),
        )
        .unwrap();
    scene.parallax.sync_from_world(&mut engine.world);
    assert_eq!(engine.world.systems.number(66), -1);
}

#[test]
fn issue_92_cross_tick_diagnostic_dedup_suppresses_per_frame_flooding() {
    use crate::vm::{FiberKind, ProgramId};
    use crate::world::VarContext;
    use wolf_data::{RawCommand, Span};

    let mut cfg = vec![0u8; 41];
    cfg[0] = 32;
    cfg[1] = 8;
    cfg[4] = 60;
    let game_dat = build_game_dat(&cfg, "DiagDedup", 640, 480, 373);
    let mut assets = MiniAssets::new(build_minimal_boot_files(game_dat));
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(
        &mut assets,
        &mut saves,
        EngineConfig {
            execution_mode: ExecutionMode::Compat,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let prog = ProgramId::Named("poll_bad_device".into());
    engine.library.register_program(
        prog.clone(),
        "poll_bad_device",
        vec![RawCommand {
            span: Span::new(0, 0),
            opcode: 123,
            indent: 0,
            args: vec![2_000_000, 0x701],
            strings: vec![],
            movement: None,
            extension: None,
            terminator: 0,
        }],
    );

    let mut total_emitted = 0usize;
    for _ in 0..10 {
        engine
            .vm
            .spawn(
                FiberKind::Main,
                prog.clone(),
                VarContext::default(),
                &engine.library,
            )
            .unwrap();
        let out = engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
        total_emitted += out
            .diagnostics
            .iter()
            .filter(|d| d.code == "UNSUPPORTED_123_DEVICE")
            .count();
    }
    assert_eq!(
        total_emitted, 1,
        "identical Compat diagnostic across ticks must only emit once"
    );
}

#[test]
fn wolf2x_choice_box_and_cursor_fit_native_320x240_margins() {
    // Native WOLF 2.x (`sub_4C3D20` + `sub_4C40F0`) 320x240 choice box & cursor sizing:
    // row height uses logical text height (not shadow-padded canvas height), cursor hugs
    // row by `1px` top/bottom (`10 + 2 = 12` logical = 24px physical), and box width fits
    // `max_opt_w + 19` without inflating short choices to 64px.
    let mut metrics = FixedTextMetrics::default();
    let mut sc = RenderScene::new(320, 240);
    emit_choice_overlay(
        &mut sc,
        &make_choice(&["接受指导", "不用了！"]),
        &ChoiceOverlayParams {
            viewport: [320, 240],
            sys_pos: [160, 100],
            default_choice_font: 10,
            spacing_scale: 16,
            choice_line_spacing: 9,
            shadow_offset: 1,
            base_screen_scale: 2,
            ..Default::default()
        },
        &mut metrics,
    );
    let box_quad = sc
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_100))
        .unwrap();
    let cursor_quad = sc
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_109))
        .unwrap();
    if let QuadGeometry::Rect { width, height, .. } = box_quad.geometry {
        // `FixedTextMetrics` measures 4 CJK chars as 64px + 19 native margin = 83.0
        assert!(
            (width - 83.0).abs() < 0.01,
            "expected native 320x240 box_w=83 (64 + 19), got {width}"
        );
        // 2 rows * 10 + 1 gap * 4 + 16 vertical margin = 40.0
        assert!(
            (height - 40.0).abs() < 0.01,
            "expected native 320x240 box_h=40, got {height}"
        );
    } else {
        panic!("expected rect box quad");
    }
    if let QuadGeometry::Rect { height, .. } = cursor_quad.geometry {
        assert!(
            (height - 12.0).abs() < 0.01,
            "expected native cursor_h=12 logical (24px physical), got {height}"
        );
    } else {
        panic!("expected rect cursor quad");
    }
}

#[test]
fn pause_cursor_clamp_uses_physical_height_at_2x_scale() {
    // Native `Text_Pause.png` (`sub_4C2F90`) vertical clamp uses `vh * base_screen_scale`:
    // on `320x240` (`scale=2`), `Sys[2]+Sys[6] = 239` is NOT artificially pulled up to `233`.
    use crate::vm::FiberKind;
    use crate::world::VarContext;
    use wolf_data::{
        Database, DatabaseRow, DatabaseType, RawCommand, Span, TextEncoding, WolfString,
    };

    let mut cfg = vec![0u8; 36];
    cfg[0] = 16;
    cfg[1] = 4;
    cfg[4] = 60;
    // Leave `cfg[21]` / `cfg[32]` at 0 (`base_screen_scale == 1`): native WOLF 2.x `320x240`
    // games always upscale 2x (`dword_84B248 = 2`, `native_draw_scale = 2`).
    let game_dat = build_game_dat(&cfg, "PauseClampTest", 320, 240, 222);
    let mut files = build_minimal_boot_files(game_dat);
    files.insert("Data/SystemFile/Text_Pause.png".into(), vec![0u8; 8]);
    let mut assets = MiniAssets::new(files);
    let mut saves = InMemorySaveStore::default();
    let mut engine = WolfEngine::boot(&mut assets, &mut saves, EngineConfig::default()).unwrap();
    assert_eq!(engine.pictures.base_screen_scale(), 1);
    let mut sys_types = Vec::with_capacity(11);
    for idx in 0..=10 {
        let rows = if idx == 10 {
            vec![DatabaseRow {
                span: Span::new(0, 0),
                integers: vec![6],
                strings: vec![WolfString::from_raw(
                    b"SystemFile/Text_Pause.png".to_vec(),
                    Span::new(0, 0),
                    TextEncoding::Utf8,
                    true,
                )],
            }]
        } else {
            Vec::new()
        };
        sys_types.push(DatabaseType {
            span: Span::new(0, 0),
            tag: 0,
            extra: None,
            fields: if idx == 10 { vec![2000, 1000] } else { vec![] },
            rows,
        });
    }
    engine
        .world
        .databases
        .load(
            crate::arithmetic::DatabaseKind::System,
            &Database {
                version: 0,
                is_utf8: true,
                compressed: false,
                had_guidelines_notice: false,
                types: sys_types,
                terminator: 0xC1,
            },
            None,
        )
        .unwrap();
    engine.world.systems.set_number(2, 171);
    engine.world.systems.set_number(5, 160);
    engine.world.systems.set_number(6, 68);
    let prog_id = ProgramId::Named("msg_pause".into());
    engine.library.register_program(
        prog_id.clone(),
        "msg_pause",
        vec![RawCommand {
            span: Span::new(0, 0),
            opcode: 101,
            indent: 0,
            args: vec![],
            strings: vec![WolfString::from_raw(
                b"\\>Hello".to_vec(),
                Span::new(0, 0),
                TextEncoding::Utf8,
                true,
            )],
            movement: None,
            extension: None,
            terminator: 0,
        }],
    );
    engine
        .vm
        .spawn(
            FiberKind::Main,
            prog_id,
            VarContext::default(),
            &engine.library,
        )
        .unwrap();
    let mut out = engine
        .step_tick(&InputState::default(), &mut assets, &mut saves)
        .unwrap();
    for _ in 0..8 {
        if out
            .render_scene
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::UiPicture(900_015))
        {
            break;
        }
        out = engine
            .step_tick(&InputState::default(), &mut assets, &mut saves)
            .unwrap();
    }
    let pause_quad = out
        .render_scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::UiPicture(900_015))
        .expect("pause cursor quad must emit");
    if let QuadGeometry::Rect { y, .. } = pause_quad.geometry {
        assert!(
            (y - 239.0).abs() < 0.01,
            "320x240 scale=2 pause cursor must draw at native y=239 (478px physical), got {y}"
        );
    } else {
        panic!("expected rect pause cursor quad");
    }
}
