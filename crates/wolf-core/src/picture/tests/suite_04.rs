use super::*;

#[test]
fn phase2_290_copy_move_rot_offset_sawtooth_video_filters_mask_and_attach_zoom() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    assert_phase2_copy_move_and_rot_offset(&mut mgr);
    assert_phase2_additive_rotation_and_sawtooth(&mut mgr);
    assert_phase2_video_filters_and_mask(&mut mgr);
    assert_phase2_attach_zoom_and_ground_layer(&mut mgr);
}

fn assert_phase2_copy_move_and_rot_offset(mgr: &mut PictureManager) {
    // 1. `0x0F0` Copy & `0x100` Move Picture ID execute immediately (ignoring delay/dur!)
    let show1 = [0, 1, 0, 1, 1, 1, 255, 100, 120, 100, 0];
    mgr.execute(150, &show1, &show1, "hero.png", |_| Ok([32, 32]))
        .unwrap();
    let copy_cmd = [0x0F0, 99, 2, 3, 1, 0, 0, 10]; // delay=10 ignored!
    mgr.execute(290, &copy_cmd, &copy_cmd, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.picture_exists_active(1));
    assert!(mgr.picture_exists_active(2));
    assert!(mgr.picture_exists_active(3));
    assert_eq!(mgr.picture_position(2).unwrap(), Some([100, 120]));
    let move_cmd = [0x100, 99, 4, 5, 1, 0, 0, 10]; // moves 1 -> 4..=5 and deletes 1!
    mgr.execute(290, &move_cmd, &move_cmd, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.picture_exists_active(1));
    assert!(mgr.picture_exists_active(4));
    assert!(mgr.picture_exists_active(5));
    // Self-only & missing source are safe no-ops:
    let self_move = [0x100, 0, 4, 4, 4, 0, 0];
    mgr.execute(290, &self_move, &self_move, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.picture_exists_active(4));
    let missing_copy = [0x0F0, 0, 6, 6, 999, 0, 0];
    mgr.execute(290, &missing_copy, &missing_copy, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.picture_exists_active(6));

    // 2. `0x0B0` Rotation+Scale-Aware Local Offset:
    //    pic 10 centered at (200, 200), scale_x=200%, scale_y=100%, rot=+90° (900 tenths).
    //    Local offset (10, 0) -> (cos(90)*10*2, sin(90)*10*2) = (0, +20)!
    let show10 = [
        0x0030_1000,
        10,
        0,
        1,
        1,
        1,
        255,
        200,
        200,
        200,
        900,
        0,
        0,
        0,
        0,
        100,
        100,
        100,
        100,
    ];
    mgr.execute(150, &show10, &show10, "box.png", |_| Ok([20, 20]))
        .unwrap();
    let fx_rso = [0x0B0, 0, 10, 10, 10, 0, 0];
    mgr.execute(290, &fx_rso, &fx_rso, "", |_| unreachable!())
        .unwrap();
    let sc_rso = mgr.emit_render_scene(vec![]).unwrap();
    let q10 = sc_rso
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(10))
        .unwrap();
    match q10.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            let cx = x + width * 0.5;
            let cy = y + height * 0.5;
            assert!((cx - 200.0).abs() < 0.2, "cx={cx}");
            assert!((cy - 220.0).abs() < 0.2, "cy={cy}");
        }
        other => panic!("expected Rect, got {other:?}"),
    }
    assert!(mgr.picture_contains_point(10, [200.0, 220.0]));
    assert!(!mgr.picture_contains_point(10, [200.0, 195.0]));
}

fn assert_phase2_additive_rotation_and_sawtooth(mgr: &mut PictureManager) {
    // 3. `0x0D0` Additive Rotation does NOT clobber an active `150` Move rotation or duration!
    let show11 = [0, 11, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &show11, &show11, "a.png", |_| Ok([16, 16]))
        .unwrap();
    let move11 = [1, 11, 4, 0, 0, 1, 255, 0, 0, 100, 400];
    mgr.execute(150, &move11, &move11, "", |_| unreachable!())
        .unwrap();
    let rot11 = [0x0D0, 0, 11, 11, 50, 0, 0];
    mgr.execute(290, &rot11, &rot11, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_remaining_frames(11), Some(4)); // Move duration untouched!
    mgr.tick(2).unwrap();
    assert_eq!(mgr.picture_rotation(11), Some(250)); // 200 (Move) + 50 (0x0D0)
    mgr.tick(2).unwrap();
    assert_eq!(mgr.picture_rotation(11), Some(450)); // 400 (Move) + 50 (0x0D0)

    // 4. `0x060` sawtooth vs `0x050` triangle auto-flash, and clear on dur <= 0
    let fx60 = [0x60, 4, 11, 11, 100, 0, 0];
    mgr.execute(290, &fx60, &fx60, "", |_| unreachable!())
        .unwrap();
    let s0 = mgr.emit_render_scene(vec![]).unwrap();
    let q11_0 = s0
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(11))
        .unwrap();
    assert_eq!(q11_0.rgb_tint[0], 254); // sawtooth peak at phase 0 ((100 * 2.55) as i32 == 254)
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap(); // phase 2 / 4 => 50%
    let s2 = mgr.emit_render_scene(vec![]).unwrap();
    let q11_2 = s2
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(11))
        .unwrap();
    assert_eq!(q11_2.rgb_tint[0], 127);
    let fx60_stop = [0x60, 0, 11, 11, 100, 100, 100]; // dur <= 0 clears even with non-zero RGB!
    mgr.execute(290, &fx60_stop, &fx60_stop, "", |_| unreachable!())
        .unwrap();
    let s_stop = mgr.emit_render_scene(vec![]).unwrap();
    let q11_s = s_stop
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(11))
        .unwrap();
    assert_eq!(q11_s.rgb_tint[0], 0);
}

fn assert_phase2_video_filters_and_mask(mgr: &mut PictureManager) {
    // 5. `0x120`/`0x130`/`0x140` Video playback commands via `sync_video_commands`
    let show_vid = [0, 30, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &show_vid, &show_vid, "Movie/op.webm", |_| {
        Ok([320, 240])
    })
    .unwrap();
    let open_cmds = mgr.sync_video_commands();
    assert!(matches!(
        open_cmds.as_slice(),
        [VideoCommand::Open { picture_id: 30, .. }]
    ));
    let v_speed = [0x120, 0, 30, 30, 150, 0, 0];
    let v_seek = [0x130, 0, 30, 30, 2500, 0, 0];
    let v_vol = [0x140, 0, 30, 30, 60, 0, 0];
    mgr.execute(290, &v_speed, &v_speed, "", |_| unreachable!())
        .unwrap();
    mgr.execute(290, &v_seek, &v_seek, "", |_| unreachable!())
        .unwrap();
    mgr.execute(290, &v_vol, &v_vol, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_movie_position_ms(30), Some(2500));
    let ctrl_cmds = mgr.sync_video_commands();
    assert!(ctrl_cmds.contains(&VideoCommand::SetSpeed {
        picture_id: 30,
        speed_pct: 150
    }));
    assert!(ctrl_cmds.contains(&VideoCommand::SetPaused {
        picture_id: 30,
        paused: false
    }));
    assert!(ctrl_cmds.contains(&VideoCommand::SeekMs {
        picture_id: 30,
        time_ms: 2500
    }));
    assert!(ctrl_cmds.contains(&VideoCommand::SetVolume {
        picture_id: 30,
        volume_pct: 60
    }));
    // Pause via speed <= 0 stops time advancement
    let v_pause = [0x120, 0, 30, 30, 0, 0, 0];
    mgr.execute(290, &v_pause, &v_pause, "", |_| unreachable!())
        .unwrap();
    let pause_cmds = mgr.sync_video_commands();
    assert!(pause_cmds.contains(&VideoCommand::SetPaused {
        picture_id: 30,
        paused: true
    }));
    mgr.tick(10).unwrap();
    assert_eq!(mgr.picture_movie_position_ms(30), Some(2500));

    // 6. Conversion filters skip Video/Shape/DynamicText & unknown mode > 28 silently no-ops
    let inv_vid = [0x180, 0, 30, 30, 0, 0, 0];
    mgr.execute(290, &inv_vid, &inv_vid, "", |_| unreachable!())
        .unwrap();
    assert!(
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(30)
            .is_empty()
    );
    let unknown_mode = [0x1F0, 0, 11, 11, 1, 2, 3];
    assert_eq!(
        mgr.execute(290, &unknown_mode, &unknown_mode, "", |_| unreachable!())
            .unwrap(),
        MediaOutcome::Applied
    );

    // 7. `290[mask]` modes 9 (`0x93`), 10 (`0xA3`), 0 (`0x03` preserves map_masked!), 11..=15 no-op
    assert!(!mgr.map_masked());
    let m9 = [0x93, 0, 0, 0, 0, 0, 0];
    mgr.execute(290, &m9, &m9, "", |_| unreachable!()).unwrap();
    assert!(mgr.map_masked());
    let m0 = [0x03, 0, 0, 0, 0, 0, 0];
    mgr.execute(290, &m0, &m0, "", |_| unreachable!()).unwrap();
    assert!(mgr.map_masked()); // IDA §3.2.2: 0x03 does NOT clear map_masked!
    let m10 = [0xA3, 0, 0, 0, 0, 0, 0];
    mgr.execute(290, &m10, &m10, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.map_masked());
    for mode in 11..=15 {
        let noop = [(mode << 4) | 3, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            mgr.execute(290, &noop, &noop, "", |_| unreachable!())
                .unwrap(),
            MediaOutcome::Applied
        );
    }
}

fn assert_phase2_attach_zoom_and_ground_layer(mgr: &mut PictureManager) {
    // 8. `0x341` attach zoom (`ignore_map_zoom` false vs true) and ground Y (`layer_mode == -1`)
    let show40 = [0, 40, 0, 1, 1, 1, 255, 10, 0, 100, 0];
    let show41 = [0, 41, 0, 1, 1, 1, 255, 10, 0, 100, 0];
    mgr.execute(150, &show40, &show40, "a.png", |_| Ok([20, 20]))
        .unwrap();
    mgr.execute(150, &show41, &show41, "b.png", |_| Ok([20, 20]))
        .unwrap();
    mgr.execute_actor_picture_attach_ext(-2, 40, 1, false); // follows zoom, air pos
    mgr.execute_actor_picture_attach_ext(-2, 41, -1, true); // ignores zoom, ground pos
    mgr.sync_attached_actor_positions_ext(|id, ground_only| {
        (id == -2).then_some(if ground_only { [100, 200] } else { [100, 180] })
    });
    // Activate 200% map zoom around (0, 0)
    let zoom_cmd = [0x02, 0, 0, 0, 0, 0, 200];
    mgr.execute(290, &zoom_cmd, &zoom_cmd, "", |_| unreachable!())
        .unwrap();
    let sc_z = mgr.emit_render_scene(vec![]).unwrap();
    let q40 = sc_z
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapAttachedPicture(40))
        .unwrap();
    let q41 = sc_z
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapFloorPicture(41))
        .unwrap();
    match q40.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            assert!((x - 220.0).abs() < 0.1); // (10 + 100) * 2
            assert!((y - 360.0).abs() < 0.1); // (0 + 180) * 2
            assert!((width - 40.0).abs() < 0.1); // 20 * 2
            assert!((height - 40.0).abs() < 0.1);
        }
        other => panic!("expected Rect for q40, got {other:?}"),
    }
    match q41.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            assert!((x - 210.0).abs() < 0.1); // 10 + 100*2 (anchor zoomed, offset unscaled)
            assert!((y - 400.0).abs() < 0.1); // 0 + 200*2 (ground Y!)
            assert!((width - 20.0).abs() < 0.1); // unscaled!
            assert!((height - 20.0).abs() < 0.1);
        }
        other => panic!("expected Rect for q41, got {other:?}"),
    }
}

#[test]
fn phase2_map_screenshot_and_xy_image_dynamic_rgba() {
    let mut mgr = PictureManager::new(640, 480).unwrap();

    // 1. `<MAP_SCREENSHOT>` and `<CUT/...><MAP_SCREENSHOT>` emit `TextureRef::MapCapture`
    let map_ss = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(
        150,
        &map_ss,
        &map_ss,
        "<MAP_SCREENSHOT>",
        |_| unreachable!(),
    )
    .unwrap();
    let map_ss_cut = [0, 2, 0, 1, 1, 1, 255, 10, 20, 100, 0];
    mgr.execute(
        150,
        &map_ss_cut,
        &map_ss_cut,
        "<CUT/X64-384/Y48-288><MAP_SCREENSHOT>",
        |_| unreachable!(),
    )
    .unwrap();

    // 2. `<XY_IMAGE/...>` and `<CUT/...><XYN_IMAGE/...>` consume `pending_dynamic_rgba`
    let img = DynamicRgbaImage {
        width: 4,
        height: 4,
        rgba: vec![255u8; 4 * 4 * 4],
    };
    mgr.set_pending_dynamic_rgba(Some(img.clone()));
    let xy1 = [0, 3, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(
        150,
        &xy1,
        &xy1,
        "<XY_IMAGE/R=1/G=2/B=3>",
        |_| unreachable!(),
    )
    .unwrap();
    mgr.set_pending_dynamic_rgba(Some(img.clone()));
    let xy2 = [0, 4, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(
        150,
        &xy2,
        &xy2,
        "<CUT/X1-3/Y1-3><XYN_IMAGE/R=red>",
        |_| unreachable!(),
    )
    .unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let q1 = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(1))
        .unwrap();
    assert!(matches!(q1.texture, TextureRef::MapCapture { .. }));
    let q2 = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(2))
        .unwrap();
    assert!(matches!(q2.texture, TextureRef::MapCapture { .. }));
    assert!((q2.uv.u_min - 0.1).abs() < 1e-4 && (q2.uv.u_max - 0.6).abs() < 1e-4);

    let q3 = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(3))
        .unwrap();
    let id3 = match q3.texture {
        TextureRef::DynamicRgba { image_id } => image_id,
        ref other => panic!("expected DynamicRgba for pic 3, got {other:?}"),
    };
    assert_eq!(scene.dynamic_images.get(&id3), Some(&img));
    let q4 = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(4))
        .unwrap();
    let id4 = match q4.texture {
        TextureRef::DynamicRgba { image_id } => image_id,
        ref other => panic!("expected DynamicRgba for pic 4, got {other:?}"),
    };
    assert_ne!(id3, id4);
    assert_eq!(mgr.picture_dimensions(4), Some([2, 2]));
    assert!((q4.uv.u_min - 0.25).abs() < 1e-4 && (q4.uv.u_max - 0.75).abs() < 1e-4);

    // `ensure_monotonic_revisions` bumps DynamicRgba image_ids across save restores
    let mut restored = mgr.clone();
    restored.ensure_monotonic_revisions(&mgr);
    let sc_restored = restored.emit_render_scene(vec![]).unwrap();
    let q3_r = sc_restored
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(3))
        .unwrap();
    if let TextureRef::DynamicRgba { image_id } = q3_r.texture {
        assert!(image_id > id4);
    } else {
        panic!("expected DynamicRgba after restore");
    }
}

#[test]
fn conversion_filter_ordered_stack_double_invert_reset_1b0_and_190_preservation() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    let ops1 = assert_ordered_conversion_stack_and_190(&mut mgr);
    assert_double_invert_1b0_dedup_and_cap(&mut mgr, &ops1);
}

fn assert_ordered_conversion_stack_and_190(mgr: &mut PictureManager) -> Vec<ConversionFilterOp> {
    let create1 = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    let create2 = [0, 2, 0, 1, 1, 1, 255, 100, 0, 100, 0];
    mgr.execute(150, &create1, &create1, "a.png", |_| Ok([32, 32]))
        .unwrap();
    mgr.execute(150, &create2, &create2, "a.png", |_| Ok([32, 32]))
        .unwrap();

    // 1. Order matters: Pic 1 = Blur(4) -> Level, Pic 2 = Level -> Blur(4).
    let p1_blur = [0x170, 0, 1, 1, 4, 0, 0];
    let p1_level = [0x1a0, 255, 1, 1, 100, 160, 0];
    let p2_level = [0x1a0, 255, 2, 2, 100, 160, 0];
    let p2_blur = [0x170, 0, 2, 2, 4, 0, 0];
    for cmd in [p1_blur, p1_level, p2_level, p2_blur] {
        mgr.execute(290, &cmd, &cmd, "", |_| unreachable!())
            .unwrap();
    }
    let sc = mgr.emit_render_scene(vec![]).unwrap();
    let ops1 = sc.picture_conversion_ops(1);
    let ops2 = sc.picture_conversion_ops(2);
    assert_eq!(
        ops1.as_ref(),
        &[
            ConversionFilterOp::GaussianBlur { radius: 4 },
            ConversionFilterOp::Level {
                min: 100,
                max: 160,
                after_min: 0,
                after_max: 255,
            },
        ]
    );
    assert_eq!(
        ops2.as_ref(),
        &[
            ConversionFilterOp::Level {
                min: 100,
                max: 160,
                after_min: 0,
                after_max: 255,
            },
            ConversionFilterOp::GaussianBlur { radius: 4 },
        ]
    );
    assert_ne!(ops1.as_ref(), ops2.as_ref());

    // 2. Non-conversion effect `0x0D0` + `0x190` Reset Non-Conversion Effects MUST preserve conversion filters!
    let rot = [0x0d0, 0, 1, 1, 450, 0, 0];
    mgr.execute(290, &rot, &rot, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_rotation(1), Some(450));
    let reset_non_conv = [0x190, 0, 1, 1, 0, 0, 0];
    mgr.execute(
        290,
        &reset_non_conv,
        &reset_non_conv,
        "",
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(mgr.picture_rotation(1), Some(0));
    let sc_after_190 = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        sc_after_190.picture_conversion_ops(1).as_ref(),
        ops1.as_ref(),
        "0x190 must NOT clear conversion filters"
    );
    ops1.to_vec()
}

fn assert_double_invert_1b0_dedup_and_cap(mgr: &mut PictureManager, ops1: &[ConversionFilterOp]) {
    let rot = [0x0d0, 0, 1, 1, 450, 0, 0];
    // 3. Double adjacent `0x180` Invert cancels cleanly; non-adjacent `Invert -> Blur -> Invert` stays ordered.
    let inv1 = [0x180, 0, 1, 1, 0, 0, 0];
    mgr.execute(290, &inv1, &inv1, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(1)
            .len(),
        3
    );
    mgr.execute(290, &inv1, &inv1, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(1)
            .as_ref(),
        ops1,
        "consecutive 0x180 Invert must cancel out"
    );

    // 4. `0x1B0` resets conversion filters instantly while preserving non-conversion rotation effect.
    mgr.execute(290, &rot, &rot, "", |_| unreachable!())
        .unwrap();
    let reset_conv = [0x1b0, 30, 1, 1, 0, 0, 0]; // duration arg ignored -> instant
    mgr.execute(290, &reset_conv, &reset_conv, "", |_| unreachable!())
        .unwrap();
    assert!(
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(1)
            .is_empty()
    );
    assert_eq!(mgr.picture_rotation(1), Some(450));

    // 5. Non-adjacent `Invert -> Blur(2) -> Invert`, identity skipping, pure hue-lock dedup, and 32-op cap.
    let b2 = [0x170, 0, 1, 1, 2, 0, 0];
    let id_hsb = [0x150, 0, 1, 1, 0, 0, 0];
    let id_blur = [0x170, 0, 1, 1, 0, 0, 0];
    let id_lvl = [0x1a0, 255, 1, 1, 0, 255, 0];
    let hl_dup = [0x160, 0, 1, 1, 120, 0, 0];
    for cmd in [inv1, b2, inv1, id_hsb, id_blur, id_lvl, hl_dup, hl_dup] {
        mgr.execute(290, &cmd, &cmd, "", |_| unreachable!())
            .unwrap();
    }
    assert_eq!(
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(1)
            .as_ref(),
        &[
            ConversionFilterOp::Invert,
            ConversionFilterOp::GaussianBlur { radius: 2 },
            ConversionFilterOp::Invert,
            ConversionFilterOp::HsbAbsolute {
                hue_deg: 120,
                sat_delta: 0,
                bright_delta: 0,
            },
        ]
    );

    // 0x0F0 Copy Picture ID preserves the full ordered stack.
    let copy_to_3 = [0x0f0, 0, 3, 3, 1, 0, 0];
    mgr.execute(290, &copy_to_3, &copy_to_3, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(3)
            .as_ref(),
        mgr.emit_render_scene(vec![])
            .unwrap()
            .picture_conversion_ops(1)
            .as_ref()
    );

    // Bounded stack cap (`MAX_CONVERSION_FILTER_OPS == 32`).
    for i in 1..=50 {
        let hsb = [0x150, 0, 1, 1, i, 10, 0];
        mgr.execute(290, &hsb, &hsb, "", |_| unreachable!())
            .unwrap();
    }
    let capped = mgr.emit_render_scene(vec![]).unwrap();
    let capped_ops = capped.picture_conversion_ops(1);
    assert_eq!(
        capped_ops.len(),
        crate::render_scene::MAX_CONVERSION_FILTER_OPS
    );
    assert_eq!(
        capped_ops.last().copied(),
        Some(ConversionFilterOp::HsbRelative {
            hue_deg: 50,
            sat_delta: 10,
            bright_delta: 0,
        })
    );
}

#[test]
fn legacy_picture_entry_json_deserializes_and_synthesizes_ordered_conversion_ops() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    for id in [1, 2, 3] {
        let create = [0, id, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &create, &create, "legacy.png", |_| Ok([64, 64]))
            .unwrap();
    }

    // Inject legacy flat `hsb_filter` / `blur_radius` / `invert` / `level` & `level_filter`
    // fields without `conversion_filters` (exact `WLFWEB01` pre-stack save format).
    let mut val = serde_json::to_value(&mgr).unwrap();
    let pics = val["pictures"].as_object_mut().unwrap();

    let p1 = pics.get_mut("1").unwrap().as_object_mut().unwrap();
    p1.remove("conversion_filters");
    p1.insert(
        "hsb_filter".into(),
        serde_json::json!({
            "from": [-40, 50, -30],
            "to": [-40, 50, -30],
            "duration": 0,
            "remaining": 0,
            "hue_lock": false
        }),
    );
    p1.insert("blur_radius".into(), serde_json::json!(6));
    p1.insert("invert".into(), serde_json::json!(true));
    p1.insert("level".into(), serde_json::json!([16, 240, 32, 224]));

    let p2 = pics.get_mut("2").unwrap().as_object_mut().unwrap();
    p2.remove("conversion_filters");
    p2.insert(
        "hsb_filter".into(),
        serde_json::json!({
            "from": [0, 0, 0],
            "to": [0, 0, 0],
            "duration": 0,
            "remaining": 0,
            "hue_lock": true
        }),
    );
    p2.insert("level_filter".into(), serde_json::json!([40, 210, 10, 250]));

    let p3 = pics.get_mut("3").unwrap().as_object_mut().unwrap();
    p3.remove("conversion_filters");
    p3.insert("blur_radius".into(), serde_json::json!(0));
    p3.insert("invert".into(), serde_json::json!(false));

    let mut restored: PictureManager = serde_json::from_value(val).unwrap();
    let sc = restored.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        sc.picture_conversion_ops(1).as_ref(),
        &[
            ConversionFilterOp::HsbRelative {
                hue_deg: -40,
                sat_delta: 50,
                bright_delta: -30,
            },
            ConversionFilterOp::Level {
                min: 16,
                max: 240,
                after_min: 32,
                after_max: 224,
            },
            ConversionFilterOp::Invert,
            ConversionFilterOp::GaussianBlur { radius: 6 },
        ]
    );
    assert_eq!(
        sc.picture_conversion_ops(2).as_ref(),
        &[
            ConversionFilterOp::HsbAbsolute {
                hue_deg: 0,
                sat_delta: 0,
                bright_delta: 0,
            },
            ConversionFilterOp::Level {
                min: 40,
                max: 210,
                after_min: 10,
                after_max: 250,
            },
        ]
    );
    assert!(sc.picture_conversion_ops(3).is_empty());

    // Pushing a new filter onto a legacy-deserialized entry appends after synthesized ops.
    let post_inv = [0x180, 0, 1, 1, 0, 0, 0];
    restored
        .execute(290, &post_inv, &post_inv, "", |_| unreachable!())
        .unwrap();
    let sc2 = restored.emit_render_scene(vec![]).unwrap();
    assert_eq!(sc2.picture_conversion_ops(1).len(), 5);
    assert_eq!(
        sc2.picture_conversion_ops(1).last().copied(),
        Some(ConversionFilterOp::Invert)
    );

    // Re-serializing writes compact `conversion_filters` without dead legacy fields.
    let re_val = serde_json::to_value(&restored).unwrap();
    let re_p1 = re_val["pictures"]["1"].as_object().unwrap();
    assert!(re_p1.contains_key("conversion_filters"));
    assert!(!re_p1.contains_key("hsb_filter"));
    assert!(!re_p1.contains_key("blur_radius"));
    assert!(!re_p1.contains_key("invert"));
    assert!(!re_p1.contains_key("level"));
}

#[test]
fn cmp3x_p0_same_tick_delete_position_and_attached_actor_layer_orphan() {
    let mut mgr = PictureManager::new(1280, 720).unwrap();

    // 1. P0 (`やけくそ料理人と不良債権` CE#74): `op=150 delete (dur=0)` marks picture non-existent
    //    and hidden from render immediately, yet preserves `picture_position` on the same tick
    //    until `tick()` purges it.
    let show = [0, 100_000, 0, 1, 1, 1, 255, 320, 480, 100, 0];
    mgr.execute(150, &show, &show, "card.png", |_| Ok([120, 160]))
        .unwrap();
    assert_eq!(mgr.picture_position(100_000).unwrap(), Some([320, 480]));
    let del = [2, 100_000, 0];
    mgr.execute(150, &del, &del, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.picture_exists(100_000));
    assert_eq!(mgr.picture_count(), 0);
    assert_eq!(mgr.picture_position(100_000).unwrap(), Some([320, 480]));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
    mgr.tick(1).unwrap();
    assert_eq!(mgr.picture_position(100_000).unwrap(), None);

    // 2. P0/P1 (`いつか見た夢` CE#381): UI-range `pic_id = 2_020_000` attached to a map event
    //    sorts on `MapAttachedPicture` strictly below UI menus (`UiPicture(900_000)`),
    //    hides when missing instead of leaking at `(0,0)`, and stays hidden once orphaned by
    //    a cross-map transfer while player (`-2`) attachments survive.
    let show_icon = [0, 2_020_000, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    let show_player_icon = [0, 2_020_001, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    let show_menu = [0, 900_000, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    for (args, path) in [
        (show_icon, "icon.png"),
        (show_player_icon, "picon.png"),
        (show_menu, "menu.png"),
    ] {
        mgr.execute(150, &args, &args, path, |_| Ok([32, 32]))
            .unwrap();
    }
    mgr.execute_actor_picture_attach(4, 2_020_000, 1);
    mgr.execute_actor_picture_attach(-2, 2_020_001, 1);
    mgr.sync_attached_actor_positions_ext(|id, _| match id {
        4 => Some([400, 300]),
        -2 => Some([200, 200]),
        _ => None,
    });
    let sc = mgr.emit_render_scene(vec![]).unwrap();
    let icon_pos = sc
        .quads
        .iter()
        .position(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_000))
        .expect("attached event icon on MapAttachedPicture");
    let menu_pos = sc
        .quads
        .iter()
        .position(|q| q.layer == RenderLayer::UiPicture(900_000))
        .expect("modal menu on UiPicture");
    assert!(
        icon_pos < menu_pos,
        "attached map icon must render beneath UI menus"
    );

    // Missing actor hides instead of jumping to (0, 0).
    mgr.sync_attached_actor_positions_ext(|id, _| (id == -2).then_some([200, 200]));
    let sc_missing = mgr.emit_render_scene(vec![]).unwrap();
    assert!(
        !sc_missing
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_000))
    );
    assert!(
        sc_missing
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_001))
    );

    // Cross-map transfer orphans event attachments (`actor_id >= 0`) even if destination map
    // happens to have an event with the same numeric ID `4`.
    mgr.mark_map_event_attachments_orphaned();
    mgr.sync_attached_actor_positions_ext(|id, _| match id {
        4 => Some([100, 100]),
        -2 => Some([250, 250]),
        _ => None,
    });
    let sc_xfer = mgr.emit_render_scene(vec![]).unwrap();
    assert!(
        !sc_xfer
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_000))
    );
    assert!(
        sc_xfer
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_001))
    );
}

#[test]
fn cmp3x_commit5a_empty_show_removes_existing_and_move_applies_pattern() {
    let mut mgr = PictureManager::new(320, 240).unwrap();
    let lookup = |p: &str| match p {
        "Picture/btn.png" => Ok([200, 100]),
        _ => Err(format!("missing {p}")),
    };
    // Show 2-frame vertical sheet at pattern 1 (`btn.png`, div_x=1, div_y=2).
    let show_args = [0, 10, 0, 1, 2, 1, 255, 100, 100, 100, 0];
    mgr.execute(150, &show_args, &show_args, "Picture/btn.png", lookup)
        .unwrap();
    assert_eq!(mgr.pictures[&10].frames.as_ref().unwrap().current, 1);

    // `op=150` Move (`operation == 1`, `flags = 1`) updates `pattern` from `args[5] = 2`.
    let move_args = [1, 10, 0, 0, 0, 2, 255, 100, 100, 100, 0];
    mgr.execute(150, &move_args, &move_args, "", lookup)
        .unwrap();
    assert_eq!(mgr.pictures[&10].frames.as_ref().unwrap().current, 2);

    // `op=150` Show with empty path removes existing slot 10 before returning lookup error.
    let empty_args = [0, 10, 0, 1, 1, 1, 255, 100, 100, 100, 0];
    assert!(
        mgr.execute(150, &empty_args, &empty_args, "", lookup)
            .is_err()
    );
    assert!(!mgr.picture_exists(10));
}

#[test]
fn regular_picture_free_deform_move_and_subsequent_regular_move_preserve_corners() {
    let mut mgr = PictureManager::new(1280, 960).unwrap();
    let lookup = |_: &str| Ok([200, 100]);

    // 1. Show regular picture with anchor=2 (bottom-left) at (100, 300), size 200x100.
    //    Current rect corners clockwise [TL, TR, BR, BL] = [(100, 200), (300, 200), (300, 300), (100, 300)].
    let show = [0x0000_2000, 10, 0, 1, 1, 1, 255, 100, 300, 100, 0];
    mgr.execute(150, &show, &show, "car.png", lookup).unwrap();

    // 2. Relative free-deform Move (`0x0441_2201`, dur=10): shifts top edge by (+40, -20)
    //    and bottom edge by (+40, +10). Must materialize rect corners first instead of collapsing.
    let rel_deform = [
        0x0441_2201,
        10,
        10,
        0,
        0,
        -1_000_000,
        -1_000_000,
        40,
        -20, // TL delta
        -1_000_000,
        -1_000_000,
        0,
        0x0100_0000,
        0,
        0,
        0,
        0,
        0,
        0,
        40,
        -20, // TR delta
        40,
        10, // BL delta
        40,
        10, // BR delta
    ];
    mgr.execute(150, &rel_deform, &rel_deform, "", lookup)
        .unwrap();
    // Mid-tween (5/10 ticks): half-way from rect to deformed target.
    mgr.tick(5).unwrap();
    let mid = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        mid.quads[0].geometry,
        QuadGeometry::FreeCorners([
            [120.0, 190.0],
            [320.0, 190.0],
            [320.0, 305.0],
            [120.0, 305.0],
        ])
    );
    mgr.tick(5).unwrap();
    let end = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        end.quads[0].geometry,
        QuadGeometry::FreeCorners([
            [140.0, 180.0],
            [340.0, 180.0],
            [340.0, 310.0],
            [140.0, 310.0],
        ])
    );

    // 3. Regular relative Move (`0x0041_0F01`, dur=0, dx=+500, dy=-10) on an already
    //    free-deformed picture keeps free-deform active and translates all 4 corners.
    let rel_move = [
        0x0041_0F01,
        10,
        0,
        0,
        0,
        -1_000_000,
        -1_000_000,
        500,
        -10,
        -1_000_000,
        -1_000_000,
        0,
        0x0100_0000,
    ];
    mgr.execute(150, &rel_move, &rel_move, "", lookup).unwrap();
    let shifted = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        shifted.quads[0].geometry,
        QuadGeometry::FreeCorners([
            [640.0, 170.0],
            [840.0, 170.0],
            [840.0, 300.0],
            [640.0, 300.0],
        ])
    );

    // 4. Regular absolute Move (`0x0040_0F01`, dur=0, x=200, y=100) shifts centroid to (200, 100).
    //    Previous centroid = ((640+840+840+640)/4, (170+170+300+300)/4) = (740, 235) -> delta (-540, -135).
    let abs_move = [
        0x0040_0F01,
        10,
        0,
        0,
        0,
        -1_000_000,
        -1_000_000,
        200,
        100,
        -1_000_000,
        -1_000_000,
        0,
        0x0100_0000,
    ];
    mgr.execute(150, &abs_move, &abs_move, "", lookup).unwrap();
    let centered = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        centered.quads[0].geometry,
        QuadGeometry::FreeCorners([[100.0, 35.0], [300.0, 35.0], [300.0, 165.0], [100.0, 165.0],])
    );
}

#[test]
fn delete_picture_preserves_rgb_tint_during_fade_out() {
    let mut mgr = PictureManager::new(1280, 960).unwrap();
    // Black `<SQUARE>` curtain (`rgb=(0,0,0)` in WOLF 0..=200 scale -> `rgb_tint=[-255,-255,-255]`).
    let show_black = [
        48,
        999_999,
        0,
        1280,
        960,
        1,
        255,
        0,
        0,
        100,
        0,
        0,
        0x0200_0000,
        0,
        0,
        0,
        0,
        0,
    ];
    mgr.execute(
        150,
        &show_black,
        &show_black,
        "<SQUARE>",
        |_| unreachable!(),
    )
    .unwrap();
    let initial = mgr.emit_render_scene(vec![]).unwrap();
    let expected_tint = initial.quads[0].rgb_tint;
    assert!(
        expected_tint.iter().all(|&c| c <= -254),
        "black <SQUARE> must start near -255 tint, got {expected_tint:?}"
    );
    let del = [0x0001_0F02, 999_999, 10];
    mgr.execute(150, &del, &del, "", |_| unreachable!())
        .unwrap();
    mgr.tick(5).unwrap();
    let mid = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(mid.quads.len(), 1);
    assert_eq!(mid.quads[0].opacity, 127);
    assert_eq!(
        mid.quads[0].rgb_tint, expected_tint,
        "fading delete must preserve RGB tint instead of drifting toward white [0,0,0]"
    );
}

#[test]
fn line_shape_physical_thickness_and_move_interrupt_prestep() {
    // 1. `<LINE>` thickness is physical backbuffer pixels (`Game.exe` `sub_488310` `0x4909c6`):
    //    on `320x240` (native 2x draw scale even when `base_screen_scale == 1`), thickness 1 emits
    //    a 0.5-logical-px quad (= 1.0 physical px), while `640x480` (`scale = 1`) keeps 1.0 logical px.
    let mut mgr = PictureManager::new(320, 240).unwrap();
    assert_eq!(mgr.base_screen_scale(), 1);
    let line_cmd = [0x0000_0030, 10, 0, 100, 0, 1, 255, 10, 20, 100, 0];
    mgr.execute(150, &line_cmd, &line_cmd, "<LINE>", |_| unreachable!())
        .unwrap();
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene.quads.len(), 1);
    if let QuadGeometry::FreeCorners(c) = scene.quads[0].geometry {
        let thickness_y = (c[0][1] - c[3][1]).abs();
        assert!(
            (thickness_y - 0.5).abs() < 0.001,
            "320x240 <LINE> thickness=1 must be 0.5 logical px (1px physical), got {thickness_y}"
        );
    } else {
        panic!("expected FreeCorners quad for <LINE>");
    }

    let mut mgr_hd = PictureManager::new(640, 480).unwrap();
    mgr_hd
        .execute(150, &line_cmd, &line_cmd, "<LINE>", |_| unreachable!())
        .unwrap();
    let scene_hd = mgr_hd.emit_render_scene(vec![]).unwrap();
    if let QuadGeometry::FreeCorners(c) = scene_hd.quads[0].geometry {
        let thickness_y = (c[0][1] - c[3][1]).abs();
        assert!(
            (thickness_y - 1.0).abs() < 0.001,
            "640x480 1x <LINE> thickness=1 must remain 1.0 logical px, got {thickness_y}"
        );
    } else {
        panic!("expected FreeCorners quad for <LINE>");
    }

    // 2. Interrupting a picture tween on its final remaining tick (`remaining == 1`) with a
    //    0-frame relative Move `(dx=0, dy=0)` (e.g. SmokingWOLF shop `CE[85][246..250]` +
    //    `op=180 [9]` + `CE[85][488]` opacity toggle) pre-steps `remaining` via native
    //    `sub_49EC50` before sampling `current()`, landing cleanly at target `x = 0`.
    let mut mgr2 = PictureManager::new(320, 240).unwrap();
    let show = [0x0000_1000, 12002, 0, 1, 1, 1, 0, 0, 0, 100, 0];
    mgr2.execute(150, &show, &show, "cur.png", |_| Ok([12, 12]))
        .unwrap();
    // Instant shift to x = -180
    let shift = [
        0x0040_0001,
        12002,
        0,
        0,
        0,
        1,
        -1_000_000,
        -180,
        0,
        -1_000_000,
        0,
    ];
    mgr2.execute(150, &shift, &shift, "", |_| unreachable!())
        .unwrap();
    // 3 chained inertial moves to x = 0: delay=0 dur=5, delay=3 dur=5, delay=5 dur=5
    let m0 = [
        0x0040_0001,
        12002,
        5,
        0,
        0,
        1,
        -1_000_000,
        0,
        0,
        -1_000_000,
        0,
        0,
        0,
        0,
    ];
    let m3 = [
        0x0040_0001,
        12002,
        5,
        0,
        0,
        1,
        -1_000_000,
        0,
        0,
        -1_000_000,
        0,
        0,
        0,
        3,
    ];
    let m5 = [
        0x0040_0001,
        12002,
        5,
        0,
        0,
        1,
        -1_000_000,
        0,
        0,
        -1_000_000,
        0,
        0,
        0,
        5,
    ];
    mgr2.execute(150, &m0, &m0, "", |_| unreachable!()).unwrap();
    mgr2.execute(150, &m3, &m3, "", |_| unreachable!()).unwrap();
    mgr2.execute(150, &m5, &m5, "", |_| unreachable!()).unwrap();
    for _ in 0..9 {
        mgr2.tick(1).unwrap();
    }
    // Now execute 0-frame relative Move `(dx=0, dy=0, opacity=255)` on tick 9
    let rel_op = [
        0x0041_0F01,
        12002,
        0,
        0,
        0,
        -1_000_000,
        255,
        0,
        0,
        -1_000_000,
        -1_000_000,
    ];
    mgr2.execute(150, &rel_op, &rel_op, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr2.picture_position(12002),
        Ok(Some([0, 0])),
        "tick-9 relative Move (0,0) must land at target x=0 instead of freezing 1 frame short"
    );
}

#[test]
fn divided_picture_out_of_range_pattern_renders_transparent() {
    let mut mgr = PictureManager::new(1280, 960).unwrap();
    // 1x4 sprite sheet shown with pattern = 0 ("no status icon" sentinel in WOLF games).
    let show_zero = [0, 50, 0, 1, 4, 0, 255, 100, 100, 100, 0];
    mgr.execute(150, &show_zero, &show_zero, "Picture/menu_icon.png", |_| {
        Ok([104, 96])
    })
    .unwrap();
    assert_eq!(mgr.picture_pattern_cell(50), Some(0));

    // 1x4 sprite sheet shown with pattern = 5 (> total 4 cells) must also emit no quad.
    let show_oob = [0, 51, 0, 1, 4, 5, 255, 200, 100, 100, 0];
    mgr.execute(150, &show_oob, &show_oob, "Picture/menu_icon.png", |_| {
        Ok([104, 96])
    })
    .unwrap();
    assert_eq!(mgr.picture_pattern_cell(51), Some(5));

    // 1x4 sprite sheet shown with pattern = -1_000_000 defaults to cell 1 and DOES emit a quad.
    let show_default = [0, 52, 0, 1, 4, -1_000_000, 255, 300, 100, 100, 0];
    mgr.execute(
        150,
        &show_default,
        &show_default,
        "Picture/menu_icon.png",
        |_| Ok([104, 96]),
    )
    .unwrap();
    assert_eq!(mgr.picture_pattern_cell(52), Some(1));

    // Undivided (1x1) File picture with pattern = 0 ALSO hides in native GamePro.exe 3.73.
    let show_single = [0, 53, 0, 1, 1, 0, 255, 400, 100, 100, 0];
    mgr.execute(150, &show_single, &show_single, "Picture/plain.png", |_| {
        Ok([64, 64])
    })
    .unwrap();
    assert_eq!(mgr.picture_pattern_cell(53), Some(0));

    let scene = mgr.emit_render_scene(Vec::new()).unwrap();
    let layers: Vec<RenderLayer> = scene.quads.iter().map(|q| q.layer).collect();
    assert!(
        !layers.contains(&RenderLayer::for_picture_id(50)),
        "divided picture with pattern=0 must render invisible"
    );
    assert!(
        !layers.contains(&RenderLayer::for_picture_id(51)),
        "divided picture with pattern > div_x*div_y must render invisible"
    );
    assert!(
        layers.contains(&RenderLayer::for_picture_id(52)),
        "divided picture with pattern=-1_000_000 must default to cell 1 and render"
    );
    assert!(
        !layers.contains(&RenderLayer::for_picture_id(53)),
        "undivided 1x1 file picture with pattern=0 must hide like native GamePro.exe 3.73"
    );

    // Moving picture 50 to valid pattern 2 makes it visible!
    let move_cell2 = [1, 50, 0, 0, 0, 2, 255, 100, 100, 100, 0];
    mgr.execute(150, &move_cell2, &move_cell2, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(50), Some(2));
    let scene2 = mgr.emit_render_scene(Vec::new()).unwrap();
    assert!(
        scene2
            .quads
            .iter()
            .any(|q| q.layer == RenderLayer::for_picture_id(50)),
        "moving pattern to valid cell 2 must make divided picture visible"
    );
}

#[test]
fn issue_121_pattern_zero_and_negative_show_move_file_text_shape_parity() {
    let mut mgr = PictureManager::new(320, 240).unwrap();

    // 1. Divided 2x2 File picture: Show(1) -> Move(2) -> Move(0 hides!) -> Move(-1..-6 renders
    //    cell 4 bottom-right UV `[0.5..1.0, 0.5..1.0]` with raw `sel=4`) -> Move(3) -> keep.
    let show_div = [0, 10, 0, 2, 2, 1, 255, 10, 10, 100, 0];
    mgr.execute(150, &show_div, &show_div, "Picture/grid2x2.png", |_| {
        Ok([64, 64])
    })
    .unwrap();
    let mv = |pid: i32, dur: i32, pat: i32| [1, pid, dur, 0, 0, pat, 255, 10, 10, 100, 0];
    mgr.execute(150, &mv(10, 0, 2), &mv(10, 0, 2), "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(10), Some(2));

    // Move pattern = 0 hides immediately while picture still exists!
    mgr.execute(150, &mv(10, 0, 0), &mv(10, 0, 0), "", |_| unreachable!())
        .unwrap();
    assert!(mgr.picture_exists(10));
    assert_eq!(mgr.picture_pattern_cell(10), Some(0));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    // Negative patterns -1..-6 render the LAST cell (cell 4: u=[0.5,1.0], v=[0.5,1.0]) and report raw pat.
    for neg in [-1, -2, -3, -6] {
        mgr.execute(
            150,
            &mv(10, 0, neg),
            &mv(10, 0, neg),
            "",
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(mgr.picture_pattern_cell(10), Some(neg));
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc.quads.len(), 1, "pattern {neg} must render last cell");
        let uv = sc.quads[0].uv;
        assert!((uv.u_min - 0.5).abs() < 1e-5 && (uv.u_max - 1.0).abs() < 1e-5);
        assert!((uv.v_min - 0.5).abs() < 1e-5 && (uv.v_max - 1.0).abs() < 1e-5);
    }

    // Recover to cell 3 and preserve with `-1_000_000`.
    mgr.execute(150, &mv(10, 0, 3), &mv(10, 0, 3), "", |_| unreachable!())
        .unwrap();
    mgr.execute(
        150,
        &mv(10, 0, -1_000_000),
        &mv(10, 0, -1_000_000),
        "",
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(mgr.picture_pattern_cell(10), Some(3));

    // Move with duration=10 & pattern=0 hides IMMEDIATELY at t=0 (not after duration).
    mgr.execute(150, &mv(10, 10, 0), &mv(10, 10, 0), "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(10), Some(0));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    // 2. Undivided File pictures (both 1x1 and 0x0): pat=0 hides, pat=-1/-2 visible, Move pat=0 hides!
    let show_div00 = [0, 20, 0, 0, 0, 0, 255, 10, 10, 100, 0];
    mgr.execute(150, &show_div00, &show_div00, "Picture/solid.png", |_| {
        Ok([32, 32])
    })
    .unwrap();
    assert_eq!(mgr.picture_pattern_cell(20), Some(0));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    mgr.execute(150, &mv(20, 0, -1), &mv(20, 0, -1), "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(20), Some(-1));
    assert_eq!(mgr.emit_render_scene(vec![]).unwrap().quads.len(), 1);

    mgr.execute(150, &mv(20, 0, 0), &mv(20, 0, 0), "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(20), Some(0));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    // 3. Text (variant=2) & Generated Shape (variant=3) STAY VISIBLE on Show/Move pat=0!
    let show_txt = [0x20, 30, 0, 0, 0, 0, 255, 10, 10, 100, 0];
    mgr.execute(150, &show_txt, &show_txt, "HELLO", |_| Ok([40, 16]))
        .unwrap();
    let show_shape = [0x30, 31, 0, 32, 32, 0, 255, 50, 10, 100, 0];
    mgr.execute(
        150,
        &show_shape,
        &show_shape,
        "<SQUARE>",
        |_| unreachable!(),
    )
    .unwrap();
    mgr.execute(150, &mv(31, 0, 0), &mv(31, 0, 0), "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(30), Some(0));
    assert_eq!(mgr.picture_pattern_cell(31), Some(0));
    let sc_non_file = mgr.emit_render_scene(vec![]).unwrap();
    let non_file_layers: Vec<RenderLayer> = sc_non_file.quads.iter().map(|q| q.layer).collect();
    assert!(non_file_layers.contains(&RenderLayer::for_picture_id(30)));
    assert!(non_file_layers.contains(&RenderLayer::for_picture_id(31)));

    // 4. Legacy serde compatibility: PictureManager JSON without `pattern` defaults to `1`.
    let mut val = serde_json::to_value(&mgr).unwrap();
    val["pictures"]["20"]
        .as_object_mut()
        .unwrap()
        .remove("pattern");
    let restored: PictureManager = serde_json::from_value(val).unwrap();
    assert_eq!(restored.picture_pattern_cell(20), Some(1));
}

#[test]
fn issue_122_delayed_show_queue_clear_matches_native_gamepro_373() {
    let mut mgr = PictureManager::new(320, 240).unwrap();

    // 1. Delayed Show (delay=10) allocates pending slot with exists=true, dims=[0,0], min/max delay=10.
    let delayed_20 = [0, 20, 0, 1, 1, 1, 255, 10, 100, 100, 0, 0, 0, 10];
    mgr.execute(150, &delayed_20, &delayed_20, "Picture/solid.png", |_| {
        Ok([32, 32])
    })
    .unwrap();
    assert!(mgr.picture_exists(20));
    assert!(!mgr.picture_exists_active(20));
    assert_eq!(mgr.picture_dimensions(20), Some([0, 0]));
    assert_eq!(mgr.picture_min_delay_frames(20), 10);
    assert_eq!(mgr.picture_max_delay_frames(20), 10);

    // 2. Single queue-clear `[3, 20]` clears delay (`d == -1`) and cancels draw, while preserving
    //    `exists == true` until Erase (`[2, 20, 0]`) — verified on real Windows GamePro.exe 3.73.
    let qclr_20 = [3, 20];
    mgr.execute(150, &qclr_20, &qclr_20, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.picture_exists(20));
    assert_eq!(mgr.picture_min_delay_frames(20), -1);
    assert_eq!(mgr.picture_max_delay_frames(20), -1);
    for _ in 0..13 {
        mgr.tick(1).unwrap();
    }
    assert!(mgr.picture_exists(20));
    assert_eq!(mgr.picture_dimensions(20), Some([0, 0]));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    let erase_20 = [2, 20, 0];
    mgr.execute(150, &erase_20, &erase_20, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.picture_exists(20));
    assert_eq!(mgr.picture_dimensions(20), None);

    // 3. Direct Erase without queue-clear clears `exists` immediately, yet delayed Show fires at t=11.
    let delayed_21 = [0, 21, 0, 1, 1, 1, 255, 10, 100, 100, 0, 0, 0, 10];
    mgr.execute(150, &delayed_21, &delayed_21, "Picture/solid.png", |_| {
        Ok([32, 32])
    })
    .unwrap();
    let erase_21 = [2, 21, 0];
    mgr.execute(150, &erase_21, &erase_21, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.picture_exists(21));
    for _ in 0..13 {
        mgr.tick(1).unwrap();
    }
    assert!(mgr.picture_exists(21));
    assert_eq!(mgr.picture_dimensions(21), Some([32, 32]));

    // 4. Range queue-clear `[0x0100_0003, 22, 23]` cancels delay and keeps `exists == true`.
    let delayed_22 = [0, 22, 0, 1, 1, 1, 255, 10, 100, 100, 0, 0, 0, 10];
    mgr.execute(150, &delayed_22, &delayed_22, "Picture/solid.png", |_| {
        Ok([32, 32])
    })
    .unwrap();
    let qclr_range = [0x0100_0003, 22, 23];
    mgr.execute(150, &qclr_range, &qclr_range, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.picture_exists(22));
    assert_eq!(mgr.picture_min_delay_frames(22), -1);
    for _ in 0..13 {
        mgr.tick(1).unwrap();
    }
    assert!(mgr.picture_exists(22));
    assert_eq!(mgr.picture_dimensions(22), Some([0, 0]));
}
