use super::*;

#[test]
fn milestone6_move_rgb_reset_vs_keep_and_delayed_delete_recreated_target() {
    let mut mgr = PictureManager::new(640, 480).unwrap();

    // Create picture 10 at neutral tint [0, 0, 0]
    let create = [0, 10, 0, 1, 1, 1, 255, 100, 100, 100, 0];
    mgr.execute(150, &create, &create, "Picture/opt.png", |_| Ok([64, 24]))
        .unwrap();

    // 1. Move with `arg12 = 0x0200_0000` sets explicit red tint [150, 0, 0] -> [+127, -255, -255]
    let set_red = [
        0x0041_0f21,
        10,
        0,
        0,
        0,
        -1_000_000,
        -1_000_000,
        0,
        0,
        -1_000_000,
        -1_000_000,
        0,
        0x0200_0000,
        0,
        0,
        150,
        0,
        0,
    ];
    mgr.execute(150, &set_red, &set_red, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![]).unwrap().quads[0].rgb_tint,
        [127, -254, -254]
    );

    // 2. Move with `arg12 = 0x0100_0000` ("同値" keep-RGB bit) preserves red tint while moving
    let keep_rgb = [
        0x0041_0f01,
        10,
        0,
        0,
        0,
        -1_000_000,
        200,
        0,
        0,
        -1_000_000,
        -1_000_000,
        0,
        0x0100_0000,
    ];
    mgr.execute(150, &keep_rgb, &keep_rgb, "", |_| unreachable!())
        .unwrap();
    let sc_kept = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(sc_kept.quads[0].rgb_tint, [127, -254, -254]);
    assert_eq!(sc_kept.quads[0].opacity, 200);

    // 3. Standard 11-arg Move (`arg12 = 0`, no keep-RGB bit) resets tint back to neutral [0, 0, 0]
    let reset_white = [
        0x0041_0f01,
        10,
        0,
        0,
        0,
        -1_000_000,
        -1_000_000,
        0,
        0,
        -1_000_000,
        -1_000_000,
    ];
    mgr.execute(150, &reset_white, &reset_white, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![]).unwrap().quads[0].rgb_tint,
        [0, 0, 0]
    );

    // 4. Delayed `150 op=2` delete enqueued BEFORE picture 93000 exists must still delete
    //    picture 93000 if it gets created during the delay window!
    let del_delayed = [2, 93_000, 0, 1];
    mgr.execute(150, &del_delayed, &del_delayed, "", |_| unreachable!())
        .unwrap();
    let create_93k = [0, 93_000, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &create_93k, &create_93k, "Picture/pt.png", |_| {
        Ok([80, 20])
    })
    .unwrap();
    assert!(mgr.picture_exists(93_000));
    // Pre-decrement semantics: tick 1 drops delay 1->0, tick 2 fires queued delete!
    mgr.tick(1).unwrap();
    assert!(mgr.picture_exists(93_000));
    mgr.tick(1).unwrap();
    assert!(
        !mgr.picture_exists(93_000),
        "delayed op=2 delete must remove recreated picture"
    );

    // 5. Delayed range delete (`0x0100_0002`) also fires on pictures created during delay,
    //    and `150 op=3` cancels queued range deletes cleanly.
    let del_range = [0x0100_0002, 93_100, 0, 1, 0, 93_102];
    mgr.execute(150, &del_range, &del_range, "", |_| unreachable!())
        .unwrap();
    let create_93101 = [0, 93_101, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &create_93101, &create_93101, "Picture/r.png", |_| {
        Ok([10, 10])
    })
    .unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert!(!mgr.picture_exists(93_101));

    // Enqueue another delayed range delete and cancel it via op=3 before it fires
    mgr.execute(150, &del_range, &del_range, "", |_| unreachable!())
        .unwrap();
    mgr.execute(150, &create_93101, &create_93101, "Picture/r.png", |_| {
        Ok([10, 10])
    })
    .unwrap();
    let cancel_q = [3, 93_101];
    mgr.execute(150, &cancel_q, &cancel_q, "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert!(mgr.picture_exists(93_101));
}

#[test]
fn wave2_non_divisible_nine_slice_emits_exact_integer_corner_uvs_and_collapses_tiny_skins() {
    let mut mgr = PictureManager::new(640, 360).unwrap();
    // 1. 640x360 non-3-divisible fullscreen effect skin (e.g. `Effect/Eff_hiiro.png`):
    //    cw = 640/3 = 213, ch = 360/3 = 120 -> u_steps = [0, 213/640, 427/640, 1].
    let args_hd = [0x30, 10, 0, 640, 360, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &args_hd, &args_hd, "Effect/Eff_hiiro.png", |_| {
        Ok([640, 360])
    })
    .unwrap();
    let sc = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(sc.quads.len(), 9);
    // Native `imouto_game.exe` draw order `0,2,6,8,3,5,1,4,7`:
    // quads[0]=TL(0), quads[1]=TR(2), quads[6]=TM(1).
    assert!((sc.quads[0].uv.u_max - 213.0 / 640.0).abs() < 1e-6);
    assert!((sc.quads[6].uv.u_min - 213.0 / 640.0).abs() < 1e-6);
    assert!((sc.quads[6].uv.u_max - 427.0 / 640.0).abs() < 1e-6);
    assert!((sc.quads[1].uv.u_min - 427.0 / 640.0).abs() < 1e-6);
    assert!((sc.quads[0].uv.v_max - 120.0 / 360.0).abs() < 1e-6);

    // 2. Tiny 2x2 skin: cw = 0, ch = 0 -> corners collapse cleanly to 1 full-UV quad (no fault!)
    let mut mgr2 = PictureManager::new(320, 240).unwrap();
    let args_tiny = [0x30, 11, 0, 64, 32, 1, 255, 10, 20, 100, 0];
    mgr2.execute(150, &args_tiny, &args_tiny, "tiny.png", |_| Ok([2, 2]))
        .unwrap();
    let sc2 = mgr2.emit_render_scene(vec![]).unwrap();
    assert_eq!(sc2.quads.len(), 1);
    assert_eq!(sc2.quads[0].uv, UvRect::FULL);

    // 3. Wave 8 (`Imouto! Life` `imouto_game.exe 0x491957..0x492194`): short window (`h < 2*ch`)
    //    keeps unclamped corner height `ch = 24` on a `3x72` skin inside a `92x30` window,
    //    skipping middle vertical strips (`row=1`) and drawing bottom slices `[486..510]` AFTER
    //    top slices `[480..504]` so bottom overlaps top cleanly with zero 9px gap.
    let mut mgr3 = PictureManager::new(1024, 576).unwrap();
    let args_short = [0x30, 12, 0, 92, 30, 1, 255, 222, 480, 100, 0];
    mgr3.execute(150, &args_short, &args_short, "name_base.png", |_| {
        Ok([3, 72])
    })
    .unwrap();
    let sc3 = mgr3.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        sc3.quads.len(),
        6,
        "middle vertical row must be skipped when h < 2*ch"
    );
    // Verify bottom-mid (last quad in `0,2,6,8,3,5,1,4,7`) covers exact y=486..510 (height=24)
    let last = sc3.quads.last().unwrap();
    assert!((last.uv.v_min - 2.0 / 3.0).abs() < 1e-6);
    assert!((last.uv.v_max - 1.0).abs() < 1e-6);
    match last.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            assert!((x - 223.0).abs() < 1e-4);
            assert!((y - 486.0).abs() < 1e-4);
            assert!((width - 90.0).abs() < 1e-4);
            assert!((height - 24.0).abs() < 1e-4);
        }
        _ => panic!("expected rect geometry"),
    }
}

#[test]
fn wave7_transitions_161_freeze_130_mode2_162_dur1_290_delay_150_move_and_legacy_serde() {
    let mut mgr = PictureManager::new(320, 240).unwrap();
    assert_wave7_freeze_dur1_and_two_phase(&mut mgr);
    assert_wave7_delayed_290_and_map_relative_move();
    // 7. `#316` legacy JSON without `fade_in_from_black` on `TransitionSlot`.
    let mut mgr_json = serde_json::to_value(&mgr).unwrap();
    mgr_json["transition"]
        .as_object_mut()
        .unwrap()
        .remove("fade_in_from_black");
    let restored: PictureManager = serde_json::from_value(mgr_json).unwrap();
    assert!(!restored.transition_active());
}

fn assert_wave7_freeze_dur1_and_two_phase(mgr: &mut PictureManager) {
    // 1. `161` freeze emits captured TransitionState at opacity=255 while `!transition_active()`.
    mgr.execute(160, &[-1, 3], &[-1, 3], "", |_| unreachable!())
        .unwrap();
    mgr.execute(161, &[], &[], "", |_| unreachable!()).unwrap();
    assert!(!mgr.transition_active());
    assert!(mgr.transition_blocks_player_control());
    let frozen = mgr.emit_render_scene(vec![]).unwrap();
    let tr_frozen = frozen
        .transition
        .expect("161 must freeze screen before 162");
    assert_eq!(tr_frozen.opacity, 255);
    assert!(matches!(tr_frozen.kind, TransitionKind::Fade));
    assert_eq!(mgr.take_pending_captures().len(), 1);

    // `map_transition(0)` (mode 0) is a no-op returning `Ok(true)` without clearing `161` capture!
    assert!(mgr.map_transition(0).unwrap());
    assert!(!mgr.transition_active());
    assert!(mgr.emit_render_scene(vec![]).unwrap().transition.is_some());

    // `162` consumes the prepared capture and completes cleanly.
    mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();
    assert!(mgr.transition_active());
    for _ in 0..3 {
        mgr.tick(1).unwrap();
        let _ = mgr.emit_render_scene(vec![]).unwrap();
        mgr.complete_transition_frame();
    }
    assert!(!mgr.transition_active());

    // 2. `162` with `duration == 1` renders 1 visible transition frame before clearing on Tick 1.
    mgr.execute(160, &[-1, 1], &[-1, 1], "", |_| unreachable!())
        .unwrap();
    mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();
    mgr.tick(1).unwrap();
    let dur1_scene = mgr.emit_render_scene(vec![]).unwrap();
    assert!(
        dur1_scene.transition.is_some(),
        "duration == 1 must still emit 1 visible transition frame"
    );
    mgr.complete_transition_frame();
    assert!(!mgr.transition_active());

    // 3. `130` mode 2 (`flags = 32`) runs 2-phase black fade (Phase 1 fade-out -> handoff black
    //    -> Phase 2 black ScreenOverlay fade-in) with ZERO unmasked destination flash!
    mgr.execute(160, &[-1, 2], &[-1, 2], "", |_| unreachable!())
        .unwrap();
    assert!(mgr.map_transition(32).unwrap());
    assert!(mgr.vm_blocked());
    assert!(!mgr.map_transition(16).unwrap()); // blocked while active
    // Phase 1 Tick 1 (`draw_timer = 0`, black_backdrop = true)
    mgr.tick(1).unwrap();
    let p1_t1 = mgr.emit_render_scene(vec![]).unwrap();
    assert!(p1_t1.transition.as_ref().is_some_and(|t| t.black_backdrop));
    mgr.complete_transition_frame();
    assert!(mgr.vm_blocked());
    // Phase 1 Tick 2 (`draw_timer = -1`): handoff frame emits full black ScreenOverlay (opacity 255)
    mgr.tick(1).unwrap();
    let p1_handoff = mgr.emit_render_scene(vec![]).unwrap();
    assert!(
        p1_handoff
            .quads
            .iter()
            .any(|q| { q.layer == RenderLayer::ScreenOverlay(i32::MAX) && q.opacity == 255 })
    );
    mgr.complete_transition_frame();
    assert!(mgr.transition_active());
    assert!(mgr.vm_blocked());
    // Phase 2 Tick 1 (`draw_timer = 0`) & Tick 2 (`draw_timer = -1`) -> completes cleanly!
    mgr.tick(1).unwrap();
    let _ = mgr.emit_render_scene(vec![]).unwrap();
    mgr.complete_transition_frame();
    mgr.tick(1).unwrap();
    let p2_done = mgr.emit_render_scene(vec![]).unwrap();
    assert!(p2_done.transition.is_none());
    mgr.complete_transition_frame();
    assert!(!mgr.transition_active());
    assert!(!mgr.vm_blocked());
}

fn assert_wave7_delayed_290_and_map_relative_move() {
    // 4. `290` `delay > 0` preserves `[first, last]` range for pictures created AFTER enqueue,
    //    and `150` queue-clear (`op=3`) cancels overlapping ranged `290` commands.
    let mut mgr2 = PictureManager::new(320, 240).unwrap();
    // Enqueue delayed `290` opacity effect (`0xe0`) on range `10..=12` BEFORE pic 11 exists!
    let eff_290 = [0xe0, 0, 10, 12, -100, 0, 0, 2];
    mgr2.execute(290, &eff_290, &eff_290, "", |_| unreachable!())
        .unwrap();
    // Create pic 11 immediately (opacity 255) -> after 3 ticks delayed `290` drops opacity by 100!
    let create_11 = [0, 11, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr2.execute(150, &create_11, &create_11, "a.png", |_| Ok([10, 10]))
        .unwrap();
    mgr2.tick(1).unwrap();
    mgr2.tick(1).unwrap();
    assert_eq!(mgr2.picture_opacity(11), Some(255));
    mgr2.tick(1).unwrap();
    assert_eq!(mgr2.picture_opacity(11), Some(155));

    // Verify `150 op=3` queue clear cancels overlapping ranged `290`!
    let eff_290_b = [0xe0, 0, 20, 25, -200, 0, 0, 2];
    mgr2.execute(290, &eff_290_b, &eff_290_b, "", |_| unreachable!())
        .unwrap();
    let create_22 = [0, 22, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr2.execute(150, &create_22, &create_22, "b.png", |_| Ok([10, 10]))
        .unwrap();
    mgr2.execute(150, &[3, 22], &[3, 22], "", |_| unreachable!())
        .unwrap();
    for _ in 0..4 {
        mgr2.tick(1).unwrap();
    }
    assert_eq!(mgr2.picture_opacity(22), Some(255));

    // 5. Native WOLF (`sub_4A8850` / `sub_4A9880`): `150 op=1` absolute move on a `map_relative`
    //    picture writes map-origin coordinates directly WITHOUT adding `camera_offset` (used by
    //    `PicParallaxe` to pin map-linked background pictures to map `(0, 0)`), while `-1_000_000`
    //    keeps the existing stored map-world coordinate.
    mgr2.set_camera_offset([100, 200]);
    let create_mr = [0x0200_0000, 30, 0, 1, 1, 1, 255, 10, 20, 100, 0];
    mgr2.execute(150, &create_mr, &create_mr, "m.png", |_| Ok([8, 8]))
        .unwrap();
    assert_eq!(mgr2.picture_position(30).unwrap(), Some([10, 20]));
    mgr2.set_camera_offset([150, 250]);
    // Move X to map-origin 40, keep Y (`-1_000_000` = stored 220) -> screen X=(40-150)=-110, Y=(220-250)=-30!
    let move_mr = [1, 30, 0, 0, 0, 1, 255, 40, -1_000_000, 100, 0];
    mgr2.execute(150, &move_mr, &move_mr, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr2.picture_position(30).unwrap(), Some([-110, -30]));

    // `PicParallaxe` pattern (`SHOW map_relative (0, 0)` -> `MOVE absolute (0, 0)` -> `290 zoom 200%`):
    // with `camera_offset = [0, 156]`, map-origin `(0, 0)` renders at `(0 - 156) * 2 = -312`.
    mgr2.set_camera_offset([0, 156]);
    let show_bg = [0x0200_0000, -999_998, 0, 1, 1, 1, 255, 0, 0, 200, 0];
    mgr2.execute(150, &show_bg, &show_bg, "bg.png", |_| Ok([800, 800]))
        .unwrap();
    assert_eq!(mgr2.picture_position(-999_998).unwrap(), Some([0, 0]));
    let pin_origin = [1, -999_998, 0, 0, 0, 1, 255, 0, 0, 100, 0];
    mgr2.execute(150, &pin_origin, &pin_origin, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr2.picture_position(-999_998).unwrap(), Some([0, -156]));
    let zoom_bg = [0x40, 0, -999_998, -999_998, 0, 0, 200];
    mgr2.execute(290, &zoom_bg, &zoom_bg, "", |_| unreachable!())
        .unwrap();
    let scene_bg = mgr2.emit_render_scene(vec![]).unwrap();
    let bg_quad = scene_bg
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::BackgroundPicture(-999_998))
        .expect("background picture quad");
    assert_eq!(
        bg_quad.geometry,
        QuadGeometry::Rect {
            x: 0.0,
            y: -312.0,
            width: 1600.0,
            height: 1600.0,
        }
    );

    // Free-deform absolute move (`sub_4A9880`) on `map_relative` picture also writes map-origin corners.
    let mut fd_move = [0_i32; 25];
    fd_move[0] = 0x0400_0001; // op=1 | free_deform (absolute)
    fd_move[1] = -999_998;
    fd_move[6] = 255;
    fd_move[7] = 10;
    fd_move[8] = 20; // TL
    fd_move[19] = 110;
    fd_move[20] = 20; // TR
    fd_move[21] = 10;
    fd_move[22] = 120; // BL
    fd_move[23] = 110;
    fd_move[24] = 120; // BR
    mgr2.execute(150, &fd_move, &fd_move, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr2.picture_free_corner(-999_998, 0), Some([10, 20 - 156]));
    assert_eq!(
        mgr2.picture_free_corner(-999_998, 3),
        Some([110, 120 - 156])
    );

    // 6. `150 op=1` (`delay == 0`) on a `pending: true` stub defers cleanly after the queued create.
    mgr2.set_camera_offset([0, 0]);
    let delayed_create = [0, 40, 0, 1, 1, 1, 255, 10, 15, 100, 0, 0, 0, 2, 0];
    mgr2.execute(150, &delayed_create, &delayed_create, "p.png", |_| {
        Ok([8, 8])
    })
    .unwrap();
    let immediate_move = [0x10001, 40, 0, 0, 0, 1, 255, 5, -5, 100, 0];
    mgr2.execute(
        150,
        &immediate_move,
        &immediate_move,
        "",
        |_| unreachable!(),
    )
    .unwrap();
    mgr2.tick(2).unwrap();
    assert_eq!(mgr2.picture_dimensions(40), Some([0, 0])); // still pending
    mgr2.tick(1).unwrap();
    assert_eq!(mgr2.picture_dimensions(40), Some([8, 8]));
    assert_eq!(mgr2.picture_position(40).unwrap(), Some([15, 10]));
}

#[test]
fn wave9_opcode_150_ranged_show_creates_all_ids_in_span_and_enforces_limit() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    // Pre-create picture #2 with custom scale=150 so `-1_000_000` (scale_mode=4) preserves it
    // independently while newly created IDs 1, 3, 4 default to 100.
    let seed_2 = [0, 2, 0, 1, 1, 1, 255, 10, 20, 150, 0];
    mgr.execute(150, &seed_2, &seed_2, "Picture/seed.png", |_| Ok([64, 64]))
        .unwrap();

    // Exact real-world pattern (`0x0140_0000`: range=1, scale_mode=4, op=0 Show, id=1..=4,
    // color_mode=0x0200_0000, RGB=(100,100,100)).
    let ranged_show = [
        0x0140_0000,
        1,
        0,
        1,
        1,
        1,
        255,
        360,
        88,
        -1_000_000,
        0,
        0,
        0x0200_0000,
        0,
        4,
        100,
        100,
        100,
    ];
    mgr.execute(150, &ranged_show, &ranged_show, "Picture/wall.png", |_| {
        Ok([128, 96])
    })
    .unwrap();

    for pic_id in 1..=4 {
        assert_eq!(mgr.picture_dimensions(pic_id), Some([128, 96]));
        assert_eq!(mgr.picture_position(pic_id).unwrap(), Some([360, 88]));
        assert_eq!(mgr.picture_opacity(pic_id), Some(255));
    }
    assert_eq!(mgr.pictures.get(&1).unwrap().to.scale, 100);
    assert_eq!(mgr.pictures.get(&2).unwrap().to.scale, 150);
    assert_eq!(mgr.pictures.get(&3).unwrap().to.scale, 100);
    assert_eq!(mgr.pictures.get(&4).unwrap().to.scale, 100);

    // Span exceeding `MAX_PICTURES` returns `LimitExceeded` cleanly.
    let mut huge = ranged_show;
    huge[1] = 1;
    huge[14] = (MAX_PICTURES as i32) + 10;
    let err = mgr
        .execute(150, &huge, &huge, "Picture/wall.png", |_| Ok([16, 16]))
        .unwrap_err();
    assert!(matches!(err, PictureError::LimitExceeded(_)));
}

#[test]
fn wave10_290_scale_effect_zero_negative_flip_and_bounds_clamping() {
    let mut mgr = PictureManager::new(1280, 720).unwrap();
    // Centered dialog picture (`Don't Return to Wonderland Demo` CE#18 / `Thicc Rogue Demo`)
    let show = [0x1000, 10, 0, 1, 1, 1, 255, 640, 360, 100, 0];
    mgr.execute(150, &show, &show, "dialog.png", |_| Ok([200, 100]))
        .unwrap();

    // 1. Scale Y -> 0% (`[192, 0, 10, 10, 100, 0, 0, 0]`): valid, collapses cleanly to 0 quads!
    let zero_y = [0xc0, 0, 10, 10, 100, 0, 0, 0];
    mgr.execute(290, &zero_y, &zero_y, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    // 2. Scale Y -> -100% (`[192, 0, 10, 10, 100, -100, 0, 0]`): vertical flip without crashing!
    let flip_y = [0xc0, 0, 10, 10, 100, -100, 0, 0];
    mgr.execute(290, &flip_y, &flip_y, "", |_| unreachable!())
        .unwrap();
    let flipped = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(flipped.quads.len(), 1);
    match flipped.quads[0].geometry {
        QuadGeometry::Rect { width, height, .. } => {
            assert!((width - 200.0).abs() < 0.01);
            assert!((height - (-100.0)).abs() < 0.01);
        }
        other => panic!("expected flipped Rect, got {other:?}"),
    }

    // 3. Extreme percentages, non-zero extra arg[6], negative duration, and scale pulse/offset/swing clamp cleanly.
    for args in [
        [0xc0, -5, 10, 10, 50_000, -50_000, 99],
        [0x70, 4, 10, 10, 5_000, -5_000, 0],
        [0x20, 2, 10, 10, 99_999, -99_999, 0],
        [0x30, 0, 10, 10, 99_999, -99_999, 2],
    ] {
        mgr.execute(290, &args, &args, "", |_| unreachable!())
            .unwrap();
    }
    // Reset scale effect to 100% -> normal 200x100 quad restored.
    let restore = [0xc0, 0, 10, 10, 100, 100, 0, 0];
    mgr.execute(290, &restore, &restore, "", |_| unreachable!())
        .unwrap();
    let clear = [0x190, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &clear, &clear, "", |_| unreachable!())
        .unwrap();
    let normal = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(normal.quads.len(), 1);
    assert!(matches!(
        normal.quads[0].geometry,
        QuadGeometry::Rect { width, height, .. } if (width - 200.0).abs() < 0.01 && (height - 100.0).abs() < 0.01
    ));
}

#[test]
fn wave10_unpadded_text_anchor_sys21_drop_shadow_and_legacy_text_reveal_serde() {
    use crate::host::ProportionalTextMetrics;
    use crate::render_scene::DynamicTextRunKind;
    use crate::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

    let mut metrics = ProportionalTextMetrics;
    let palette = [[255, 255, 255], [255, 50, 50]];
    let layout = layout_rich_text_lenient(
        r"\E\f[18]Title",
        LayoutOptions {
            default_font_size: 18,
            progressive: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();

    // 1. Unpadded logical dimensions + TopLeft anchor (`Misao Title` at y=148)
    let mut reveal_tl =
        TextReveal::from_layout_styled_with_shadow(&layout, 1_000_000, &palette, 0, 0);
    reveal_tl.reveal_all();
    assert_eq!(reveal_tl.width, layout.width);
    assert_eq!(reveal_tl.height, layout.height);
    assert!(reveal_tl.canvas_size[0] >= layout.width + 4);
    assert!(reveal_tl.canvas_size[1] >= layout.height + 4);
    assert_eq!(reveal_tl.pad, [1, 2]); // outline=1 on x, outline=1 + top_margin=1 on y

    let mut mgr = PictureManager::new(640, 480).unwrap();
    // TopLeft anchor (`flags = 0x20`) at (100, 148)
    let args_tl = [0x20, 1, 0, 1, 1, 1, 255, 100, 148, 100, 0];
    mgr.execute_text(&args_tl, &args_tl, r"\E\f[18]Title", reveal_tl)
        .unwrap();
    assert_eq!(
        mgr.picture_dimensions(1),
        Some([layout.width, layout.height])
    );

    // 2. Center anchor (`Imouto 妈妈` / `Wonderland [決定]OK`) with `Sys[21] = 1` drop shadow
    let plain_layout = layout_rich_text_lenient(
        "OK",
        LayoutOptions {
            default_font_size: 12,
            progressive: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let mut reveal_c =
        TextReveal::from_layout_styled_with_shadow(&plain_layout, 1_000_000, &palette, 0, 1);
    reveal_c.reveal_all();
    let args_c = [0x1020, 2, 0, 1, 1, 1, 255, 320, 240, 100, 0]; // 0x1000 = Center, 0x20 = Text
    mgr.execute_text(&args_c, &args_c, "OK", reveal_c).unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let ov_tl = scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 1)
        .unwrap();
    // Quad shifts by (-pad_x, -pad_y) so glyph origin lands at exact (100, 148)!
    assert!((ov_tl.rect[0] + ov_tl.runs[0].x as f32 - 100.0).abs() < 0.01);
    assert!((ov_tl.rect[1] + ov_tl.runs[0].y as f32 - 148.0).abs() < 0.01);

    let ov_c = scene
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 2)
        .unwrap();
    // Sys[21] = 1 emits 2 runs: pure-black zero-outline shadow at (+1,+1) FIRST, then foreground!
    assert_eq!(ov_c.runs.len(), 2);
    assert!(matches!(
        &ov_c.runs[0].kind,
        DynamicTextRunKind::Text {
            text,
            color_rgb: [0, 0, 0],
            outline_width: 0,
            ..
        } if text == "OK"
    ));
    assert!(matches!(
        &ov_c.runs[1].kind,
        DynamicTextRunKind::Text {
            text,
            color_rgb: [255, 255, 255],
            outline_width: 0,
            ..
        } if text == "OK"
    ));
    assert_eq!(ov_c.runs[0].x, ov_c.runs[1].x);
    assert_eq!(ov_c.runs[0].y, ov_c.runs[1].y);
    assert_eq!(ov_c.runs[0].backbuffer_offset, [1, 1]);
    assert_eq!(ov_c.runs[1].backbuffer_offset, [0, 0]);
    // Logical center of foreground glyph box matches exact (320, 240)!
    let fg_x = ov_c.rect[0] + ov_c.runs[1].x as f32;
    let fg_y = ov_c.rect[1] + ov_c.runs[1].y as f32;
    assert!(((fg_x + plain_layout.width as f32 * 0.5) - 320.0).abs() <= 0.51);
    assert!(((fg_y + plain_layout.height as f32 * 0.5) - 240.0).abs() <= 0.51);

    // 3. #316 checkpoint compat: legacy TextReveal JSON without canvas_size/pad/shadow_offset deserializes cleanly
    let legacy_json = r#"{
        "width": 80,
        "height": 24,
        "run_thresholds": [1],
        "units": 1,
        "instant_ranges": [],
        "wait_points": [],
        "rate": 30,
        "accumulator": 1.0,
        "last_step": 1,
        "visible": 1,
        "next_wait_index": 0,
        "wait_remaining": 0,
        "runs": []
    }"#;
    let decoded: TextReveal = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(decoded.canvas_size, [0, 0]);
    assert_eq!(decoded.pad, [0, 0]);
    assert_eq!(decoded.shadow_offset, 0);
    assert_eq!(decoded.effective_canvas_size(), [80, 24]);
}

#[test]
fn wave10_delete_then_move_preserves_deleting_snaps_to_static_target_and_expires() {
    // Reproduces `Grand Intention Adjustment` `CE#63[280..284]` (`#578`):
    // `Delete(19506, dur=5)` followed on the SAME tick by `Move(19506, dur=4, op=255, x=320, y=560)`
    // MUST keep `deleting == true`, snap geometry immediately to static `to = (320, 560)` (no
    // diagonal fly-by from `(36, 344)` across screen center!), fade opacity `to.opacity * rem / dur`,
    // and expire cleanly after 4 ticks.
    let mut mgr = PictureManager::new(640, 480).unwrap();
    let show = [0x00, 19506, 0, 1, 1, 1, 255, 36, 344, 100, 0];
    mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
        .unwrap();

    // 1. Delete over 5 frames + same-tick Move to off-screen (320, 560) over 4 frames
    let del = [0x02, 19506, 5];
    mgr.execute(150, &del, &del, "", |_| unreachable!())
        .unwrap();
    let mv = [0x01, 19506, 4, 0, 0, -1_000_000, 255, 320, 560, 100, 0];
    mgr.execute(150, &mv, &mv, "", |_| unreachable!()).unwrap();

    // Every frame before expiration must stay statically at (320, 560) while fading linearly!
    for (step, expected_op) in [(0, 255u8), (1, 191), (2, 127), (3, 63)] {
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(
            sc.quads.len(),
            1,
            "step {step} must still be visible while fading"
        );
        assert_eq!(sc.quads[0].opacity, expected_op, "step {step} opacity");
        match sc.quads[0].geometry {
            QuadGeometry::Rect { x, y, .. } => {
                assert!(
                    (x - 320.0).abs() < 0.01,
                    "step {step} x={x} must not interpolate"
                );
                assert!(
                    (y - 560.0).abs() < 0.01,
                    "step {step} y={y} must not interpolate"
                );
            }
            other => panic!("expected Rect, got {other:?}"),
        }
        mgr.tick(1).unwrap();
    }
    // After 4 ticks, picture must be permanently deleted!
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
    assert_eq!(mgr.picture_dimensions(19506), None);

    // 2. `Move(dur=0)` on a deleting picture collects immediately; `Create(op=0)` clears `deleting`.
    mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
        .unwrap();
    mgr.execute(150, &del, &del, "", |_| unreachable!())
        .unwrap();
    let mv_zero = [0x01, 19506, 0, 0, 0, -1_000_000, 255, 320, 560, 100, 0];
    mgr.execute(150, &mv_zero, &mv_zero, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_dimensions(19506), None);

    mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
        .unwrap();
    mgr.execute(150, &del, &del, "", |_| unreachable!())
        .unwrap();
    // Recreate (`op=0`) resets `deleting = false` so the recreated picture survives past 5 ticks.
    mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
        .unwrap();
    for _ in 0..6 {
        mgr.tick(1).unwrap();
    }
    assert_eq!(mgr.picture_dimensions(19506), Some([60, 20]));
}

#[test]
fn wave10_op290_0x1c0_draw_priority_sorts_within_layer_resets_and_legacy_serde() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    let show10 = [0x00, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    let show20 = [0x00, 20, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    let show_ui = [0x00, 100_010, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &show10, &show10, "a.png", |_| Ok([32, 32]))
        .unwrap();
    mgr.execute(150, &show20, &show20, "b.png", |_| Ok([32, 32]))
        .unwrap();
    mgr.execute(150, &show_ui, &show_ui, "u.png", |_| Ok([32, 32]))
        .unwrap();

    let layers_of = |m: &PictureManager| -> Vec<RenderLayer> {
        m.emit_render_scene(vec![])
            .unwrap()
            .quads
            .into_iter()
            .map(|q| q.layer)
            .collect()
    };
    assert_eq!(
        layers_of(&mgr),
        vec![
            RenderLayer::MapPicture(10),
            RenderLayer::MapPicture(20),
            RenderLayer::UiPicture(100_010),
        ]
    );

    // 1. Set `draw_priority = 1` on pic 10 (`op=290 flags=0x1c0`): pic 10 sorts AFTER pic 20
    // within MapPicture, while staying strictly BELOW UiPicture(100_010)!
    let prio_hi = [0x1c0, 0, 10, 10, 1, 0, 0];
    mgr.execute(290, &prio_hi, &prio_hi, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        layers_of(&mgr),
        vec![
            RenderLayer::MapPicture(20),
            RenderLayer::MapPicture(10),
            RenderLayer::UiPicture(100_010),
        ]
    );

    // 2. Delayed `0x1c0` (`args[7] = 2`, 996B80 pre-decrement: 2->1, 1->0, 0->-1 fires on tick 3!)
    let prio_delayed = [0x1c0, 0, 10, 10, -1, 0, 0, 2];
    mgr.execute(290, &prio_delayed, &prio_delayed, "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20)); // delay 2->1
    mgr.tick(1).unwrap();
    assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20)); // delay 1->0
    mgr.tick(1).unwrap();
    assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(10)); // fires: now prio -1!

    // 3. IDA `0x98B5F0`: `0x190` preserves `draw_priority` (only Create `op=0` resets it to 0!).
    mgr.execute(290, &prio_hi, &prio_hi, "", |_| unreachable!())
        .unwrap();
    assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20));
    let reset_all = [0x190, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &reset_all, &reset_all, "", |_| unreachable!())
        .unwrap();
    assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20));

    mgr.execute(150, &show10, &show10, "a.png", |_| Ok([32, 32]))
        .unwrap();
    assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(10));

    // 4. #316 checkpoint compat: legacy JSON without `draw_priority` / `picture_priorities` deserializes cleanly.
    let json = serde_json::to_string(&mgr).unwrap();
    let legacy_json = json.replace(",\"draw_priority\":0", "");
    let restored: PictureManager = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(layers_of(&restored), layers_of(&mgr));
}

#[test]
fn wave11_rotation_suppressed_on_nine_slice_and_wolf2x_text_pictures_but_kept_on_wolf3x_and_legacy_serde()
 {
    use crate::host::FixedTextMetrics;
    use crate::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

    let mut mgr = PictureManager::new(640, 480).unwrap();
    mgr.set_allow_text_picture_rotation(false); // WOLF 2.x (e.g. Thicc Rogue Demo)

    // 1. Image pic 1 with +45° rotation (450 tenth-degrees)
    let img_args = [0x00, 1, 0, 1, 1, 1, 255, 100, 100, 100, 450];
    mgr.execute(150, &img_args, &img_args, "frame.png", |_| Ok([64, 64]))
        .unwrap();
    // 2. NineSlice window pic 2 with +45° rotation (`0x30` = variant 3 Window)
    let win_args = [0x30, 2, 0, 120, 60, 1, 255, 200, 100, 100, 450];
    mgr.execute(150, &win_args, &win_args, "skin.png", |_| Ok([18, 18]))
        .unwrap();
    // 3. DynamicText pic 3 with +45° rotation (`0x20` = String)
    let mut metrics = FixedTextMetrics::default();
    let layout =
        layout_rich_text_lenient("EXAMGAMES", LayoutOptions::default(), &mut metrics).unwrap();
    let mut reveal = TextReveal::from_layout(&layout, 1_000_000);
    reveal.reveal_all();
    let txt_args = [0x20, 3, 0, 1, 1, 1, 255, 300, 100, 100, 450];
    mgr.execute_text(&txt_args, &txt_args, "EXAMGAMES", reveal)
        .unwrap();

    // Stored numeric angle stays 450 on all three pictures.
    assert_eq!(mgr.picture_rotation(1), Some(450));
    assert_eq!(mgr.picture_rotation(2), Some(450));
    assert_eq!(mgr.picture_rotation(3), Some(450));

    // WOLF 2.x (`allow_text_picture_rotation == false`): Image rotates, NineSlice & DynamicText stay 0.0!
    let sc2 = mgr.emit_render_scene(vec![]).unwrap();
    let img_q = sc2
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(1))
        .unwrap();
    assert!((img_q.rotation - DrawQuad::wolf_tenths_to_radians(450)).abs() < 1e-5);
    for win_q in sc2
        .quads
        .iter()
        .filter(|q| q.layer == RenderLayer::MapPicture(2))
    {
        assert_eq!(win_q.rotation, 0.0);
        assert!(matches!(win_q.geometry, QuadGeometry::Rect { .. }));
    }
    let txt_q2 = sc2
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(3))
        .unwrap();
    assert_eq!(txt_q2.rotation, 0.0);

    // WOLF 3.x (`allow_text_picture_rotation == true`): DynamicText rotates, NineSlice STILL stays 0.0!
    mgr.set_allow_text_picture_rotation(true);
    let sc3 = mgr.emit_render_scene(vec![]).unwrap();
    let txt_q3 = sc3
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(3))
        .unwrap();
    assert!((txt_q3.rotation - DrawQuad::wolf_tenths_to_radians(450)).abs() < 1e-5);
    for win_q in sc3
        .quads
        .iter()
        .filter(|q| q.layer == RenderLayer::MapPicture(2))
    {
        assert_eq!(win_q.rotation, 0.0);
        assert!(matches!(win_q.geometry, QuadGeometry::Rect { .. }));
    }

    // #316 legacy JSON without `allow_text_picture_rotation` deserializes cleanly to `true`.
    let json = serde_json::to_string(&mgr).unwrap();
    let legacy_json = json.replace(",\"allow_text_picture_rotation\":true", "");
    let restored: PictureManager = serde_json::from_str(&legacy_json).unwrap();
    assert!(restored.allow_text_picture_rotation());
}
