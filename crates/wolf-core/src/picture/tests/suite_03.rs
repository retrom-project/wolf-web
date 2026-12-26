use super::*;

#[test]
fn wave12_circle_and_triangle_frame_shapes_emit_hollow_outlines_and_serde_roundtrip() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    let tri_specs = [
        (20, "<TRI-UP>FRAME", ShapeKind::TriUpFrame),
        (21, "<TRI-UP><FRAME>", ShapeKind::TriUpFrame),
        (22, "<TRI-DOWN>FRAME", ShapeKind::TriDownFrame),
        (23, "<TRI-DOWN><FRAME>", ShapeKind::TriDownFrame),
        (24, "<TRI-LEFT>FRAME", ShapeKind::TriLeftFrame),
        (25, "<TRI-LEFT><FRAME>", ShapeKind::TriLeftFrame),
        (26, "<TRI-RIGHT>FRAME", ShapeKind::TriRightFrame),
        (27, "<TRI-RIGHT><FRAME>", ShapeKind::TriRightFrame),
    ];
    spawn_wave12_frame_shapes(&mut mgr, &tri_specs);
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    assert_circle_ring_quads(&scene, 10, [200.0, 150.0], 10.0, 9.0, Some(15));
    assert_circle_ring_quads(&scene, 12, [210.0, 160.0], 10.0, 9.0, None);
    assert_circle_ring_quads(&scene, 11, [300.0, 200.0], 20.0, 19.0, None);
    assert_triangle_frame_edges(&scene, &tri_specs);
    assert_tiny_frames_and_serde_roundtrip(&mut mgr, &tri_specs);
}

fn spawn_wave12_frame_shapes(mgr: &mut PictureManager, tri_specs: &[(i32, &str, ShapeKind)]) {
    // 1. `<CIRCLE>FRAME` (e.g. expanding circular click ripple 20x20 -> 40x40, opacity=15,
    //    anchor=1 Center via `0x1030` = bits 12..15) and `<CIRCLE><FRAME>` must parse to
    //    `ShapeKind::CircleFrame` and emit 32 hollow ring quads.
    let circle_frame = [0x1030, 10, 0, 20, 20, 1, 15, 200, 150, 100, 0];
    mgr.execute(
        150,
        &circle_frame,
        &circle_frame,
        "<CIRCLE>FRAME",
        |_| unreachable!(),
    )
    .unwrap();
    let circle_frame_alt = [0x1030, 11, 0, 40, 40, 1, 200, 300, 200, 100, 450];
    mgr.execute(
        150,
        &circle_frame_alt,
        &circle_frame_alt,
        "<CIRCLE><FRAME>",
        |_| unreachable!(),
    )
    .unwrap();
    // Also verify Top-Left anchor (`0x30`) places the ring around `(x + w/2, y + h/2)`.
    let circle_frame_tl = [0x30, 12, 0, 20, 20, 1, 15, 200, 150, 100, 0];
    mgr.execute(
        150,
        &circle_frame_tl,
        &circle_frame_tl,
        "<CIRCLE>FRAME",
        |_| unreachable!(),
    )
    .unwrap();

    // 2. `<TRI-*>FRAME` and `<TRI-*><FRAME>` must emit 3 hollow mitered edge quads.
    for &(pid, tag, expected_kind) in tri_specs {
        let args = [0x30, pid, 0, 40, 40, 1, 180, 100, 100, 100, 0];
        mgr.execute(150, &args, &args, tag, |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.pictures.get(&pid).map(|e| &e.source),
            Some(&PictureSource::Shape {
                kind: expected_kind,
                width: 40,
                height: 40,
                thickness: 1,
                signed_delta: None,
            })
        );
    }
}

fn assert_circle_ring_quads(
    scene: &crate::render_scene::RenderScene,
    pid: i32,
    center: [f32; 2],
    outer_r: f32,
    inner_r: f32,
    check_opacity: Option<u8>,
) {
    let ring: Vec<&DrawQuad> = scene
        .quads
        .iter()
        .filter(|q| q.layer == RenderLayer::MapPicture(pid))
        .collect();
    assert_eq!(
        ring.len(),
        32,
        "expected 32 hollow ring quads for pic {pid}"
    );
    for q in &ring {
        if let Some(expected_opacity) = check_opacity {
            assert_eq!(q.texture, TextureRef::SolidWhite);
            assert_eq!(q.opacity, expected_opacity);
            assert_eq!(q.blend, BlendMode::Normal);
            assert_eq!(q.rotation, 0.0);
        }
        let QuadGeometry::FreeCorners([o0, o1, i1, i0]) = q.geometry else {
            panic!("expected FreeCorners ring segment for pic {pid}");
        };
        for [px, py] in [o0, o1] {
            let r = ((px - center[0]).powi(2) + (py - center[1]).powi(2)).sqrt();
            assert!((r - outer_r).abs() < 1e-3, "pic {pid} outer radius={r}");
        }
        for [px, py] in [i0, i1] {
            let r = ((px - center[0]).powi(2) + (py - center[1]).powi(2)).sqrt();
            assert!((r - inner_r).abs() < 1e-3, "pic {pid} inner radius={r}");
        }
    }
}

fn assert_triangle_frame_edges(
    scene: &crate::render_scene::RenderScene,
    tri_specs: &[(i32, &str, ShapeKind)],
) {
    for &(pid, _, _) in tri_specs {
        let edges: Vec<&DrawQuad> = scene
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::MapPicture(pid))
            .collect();
        assert_eq!(edges.len(), 3, "expected 3 hollow edge quads for pic {pid}");
        for q in &edges {
            assert_eq!(q.texture, TextureRef::SolidWhite);
            assert_eq!(q.opacity, 180);
            let QuadGeometry::FreeCorners([o0, o1, i1, i0]) = q.geometry else {
                panic!("expected FreeCorners edge quad for pic {pid}");
            };
            // Outer edge and inner edge must be parallel at perpendicular distance ~1.0px.
            let ex = f64::from(o1[0] - o0[0]);
            let ey = f64::from(o1[1] - o0[1]);
            let elen = ex.hypot(ey);
            assert!(elen > 10.0);
            for pt in [i0, i1] {
                let cross = (ex * f64::from(pt[1] - o0[1]) - ey * f64::from(pt[0] - o0[0])).abs();
                let perp = cross / elen;
                assert!(
                    (perp - 1.0).abs() < 1e-3,
                    "pic {pid}: expected 1.0px perpendicular stroke thickness, got {perp}"
                );
            }
        }
    }
}

fn assert_tiny_frames_and_serde_roundtrip(
    mgr: &mut PictureManager,
    tri_specs: &[(i32, &str, ShapeKind)],
) {
    // Verify tiny 2x2 `<CIRCLE>FRAME` and `<TRI-UP>FRAME` collapse safely without NaN/inversion.
    let tiny_circle = [0x30, 30, 0, 2, 2, 1, 255, 50, 50, 100, 0];
    mgr.execute(
        150,
        &tiny_circle,
        &tiny_circle,
        "<CIRCLE>FRAME",
        |_| unreachable!(),
    )
    .unwrap();
    let tiny_tri = [0x30, 31, 0, 2, 2, 1, 255, 60, 50, 100, 0];
    mgr.execute(
        150,
        &tiny_tri,
        &tiny_tri,
        "<TRI-UP>FRAME",
        |_| unreachable!(),
    )
    .unwrap();
    let tiny_scene = mgr.emit_render_scene(vec![]).unwrap();
    for q in tiny_scene
        .quads
        .iter()
        .filter(|q| matches!(q.layer, RenderLayer::MapPicture(30 | 31)))
    {
        if let QuadGeometry::FreeCorners(pts) = q.geometry {
            for [px, py] in pts {
                assert!(px.is_finite() && py.is_finite());
            }
        }
    }

    // #316 serde round-trip for all new ShapeKind variants + existing variants.
    let json = serde_json::to_string(mgr).unwrap();
    let restored: PictureManager = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.picture_count(), mgr.picture_count());
    assert_eq!(
        restored.pictures.get(&10).map(|e| &e.source),
        Some(&PictureSource::Shape {
            kind: ShapeKind::CircleFrame,
            width: 20,
            height: 20,
            thickness: 1,
            signed_delta: None,
        })
    );
    for &(pid, _, expected_kind) in tri_specs {
        assert_eq!(
            restored.pictures.get(&pid).map(|e| &e.source),
            Some(&PictureSource::Shape {
                kind: expected_kind,
                width: 40,
                height: 40,
                thickness: 1,
                signed_delta: None,
            })
        );
    }
    // Existing pre-Wave-12 ShapeKind JSON variants deserialize cleanly unchanged.
    for legacy in [
        "\"Square\"",
        "\"SquareFrame\"",
        "\"Circle\"",
        "\"TriUp\"",
        "\"Line\"",
    ] {
        let _: ShapeKind = serde_json::from_str(legacy).unwrap();
    }
}

#[test]
fn wave13_dynamic_text_per_run_shadows_and_cfg14_integer_snap_with_legacy_serde() {
    use crate::host::FixedTextMetrics;
    use crate::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

    let mut metrics = FixedTextMetrics::default();
    let palette = [[255, 255, 255], [220, 40, 60], [30, 80, 200]];

    // 1. DynamicText with `\sh+\cS[1]Hi\sh-No` and Sys[21]=0 emits colored shadow ONLY on "Hi".
    let layout = layout_rich_text_lenient(
        r"\f[16]\sh+\cS[1]Hi\sh-No",
        LayoutOptions::default(),
        &mut metrics,
    )
    .unwrap();
    let mut reveal = TextReveal::from_layout_styled_with_shadow(&layout, 1_000_000, &palette, 0, 0);
    reveal.reveal_all();
    assert_eq!(reveal.run_shadows.len(), 2);

    let mut mgr = PictureManager::new(640, 480).unwrap();
    // Centered odd-scale (50%) at (100, 50) yields fractional quad_x/quad_y when unsnapped.
    let args = [0x1020, 40, 0, 1, 1, 1, 255, 100, 50, 50, 0];
    mgr.execute_text(&args, &args, r"\f[16]\sh+\cS[1]Hi\sh-No", reveal)
        .unwrap();

    let scene_unsnapped = mgr.emit_render_scene(vec![]).unwrap();
    let ov = scene_unsnapped
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 40)
        .unwrap();
    // 1 shadow run ("Hi" in palette[1]) + 2 foreground runs ("Hi", "No")
    assert_eq!(ov.runs.len(), 3);
    assert!(matches!(
        &ov.runs[0].kind,
        crate::render_scene::DynamicTextRunKind::Text {
            text,
            color_rgb: [220, 40, 60],
            outline_width: 0,
            ..
        } if text == "Hi"
    ));

    // 2. Enabling `set_snap_text_coords(true)` (`cfg[14] >= 1`) snaps DynamicText rect & quad origin
    //    to exact integer pixels when rotation == 0.
    assert!(!mgr.snap_text_coords());
    mgr.set_snap_text_coords(true);
    assert!(mgr.snap_text_coords());
    let scene_snapped = mgr.emit_render_scene(vec![]).unwrap();
    let ov_snapped = scene_snapped
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 40)
        .unwrap();
    assert_eq!(ov_snapped.rect[0], ov_snapped.rect[0].round());
    assert_eq!(ov_snapped.rect[1], ov_snapped.rect[1].round());
    let quad_snapped = scene_snapped
        .quads
        .iter()
        .find(|q| matches!(q.texture, TextureRef::DynamicText { picture_id: 40, .. }))
        .unwrap();
    if let QuadGeometry::Rect { x, y, .. } = quad_snapped.geometry {
        assert_eq!(x, x.round());
        assert_eq!(y, y.round());
    } else {
        panic!("expected Rect geometry for DynamicText quad");
    }

    // 3. #316 serde round-trip preserves `snap_text_coords` & `run_shadows`; legacy JSON missing
    //    both fields deserializes cleanly with `snap_text_coords == false` and empty `run_shadows`.
    let json = serde_json::to_string(&mgr).unwrap();
    let restored: PictureManager = serde_json::from_str(&json).unwrap();
    assert!(restored.snap_text_coords());
    let legacy_json = json
        .replace(",\"snap_text_coords\":true", "")
        .replace("\"snap_text_coords\":true,", "");
    let legacy_restored: PictureManager = serde_json::from_str(&legacy_json).unwrap();
    assert!(!legacy_restored.snap_text_coords());
}

#[test]
fn wave13b_picture_124_free_corners_rgb_tone_metadata_and_sys123_sharp() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    assert_wave13b_free_deform_and_rgb_move(&mut mgr);
    assert_wave13b_standard_ranged_and_sharp_serde(&mut mgr);
}

fn assert_wave13b_free_deform_and_rgb_move(mgr: &mut PictureManager) {
    mgr.set_camera_offset([30, 15]);

    // 1. Free-deform + map-relative + RGB tint picture (`flags`: op=0, map_rel=0x0200_0000,
    //    free_deform=0x0400_0000; `args[12]=0x0200_0000` enables RGB args[15..=17]).
    //    Wire corners: TL=(10,20), TR=(110,25), BL=(15,80), BR=(120,90).
    //    RGB tint: R=50, G=100, B=180.
    let mut free_args = [0_i32; 25];
    free_args[0] = 0x0600_0000; // op=0, map_relative | free_deform
    free_args[1] = 5;
    free_args[2] = 0; // duration
    free_args[3] = 4; // div_x
    free_args[4] = 2; // div_y
    free_args[5] = 1; // init cell
    free_args[6] = 255;
    free_args[7] = 10; // TL x
    free_args[8] = 20; // TL y
    free_args[9] = 100;
    free_args[10] = 0;
    free_args[12] = 0x0200_0000; // has_rgb_tint
    free_args[15] = 50; // R
    free_args[16] = 100; // G
    free_args[17] = 180; // B
    free_args[19] = 110; // TR x
    free_args[20] = 25; // TR y
    free_args[21] = 15; // BL x
    free_args[22] = 80; // BL y
    free_args[23] = 120; // BR x
    free_args[24] = 90; // BR y

    mgr.set_next_picture_sharp(true);
    assert!(mgr.next_picture_sharp());
    mgr.execute(150, &free_args, &free_args, "Picture/quad.png", |_| {
        Ok([128, 64])
    })
    .unwrap();
    // One-shot Sys[123] sharp flag consumed and cleared on creation.
    assert!(!mgr.next_picture_sharp());
    assert_eq!(mgr.picture_sharp(5), Some(true));

    // Verify exact WOLF wire order `[TL=0, TR=1, BL=2, BR=3]` (`124 0x4000` sel 13..=20),
    // with map-relative camera offset properly round-tripped back to screen coordinates!
    assert_eq!(mgr.picture_free_corner(5, 0), Some([10, 20])); // sel 13/14 = TL
    assert_eq!(mgr.picture_free_corner(5, 1), Some([110, 25])); // sel 15/16 = TR
    assert_eq!(mgr.picture_free_corner(5, 2), Some([15, 80])); // sel 17/18 = BL
    assert_eq!(mgr.picture_free_corner(5, 3), Some([120, 90])); // sel 19/20 = BR
    assert_eq!(mgr.picture_free_corner(5, 4), None);

    // Moving camera shifts map-relative free-deform corner queries by `-delta_cam`.
    mgr.set_camera_offset([40, 20]);
    assert_eq!(mgr.picture_free_corner(5, 1), Some([100, 20]));
    assert_eq!(mgr.picture_free_corner(5, 3), Some([110, 85]));

    // Verify RGB color tone `27/28/29` (`0..=200`), divisions `25/26`, map_rel `31`, rem `32`.
    assert_eq!(mgr.picture_color_rgb(5), Some([50, 100, 180]));
    assert_eq!(mgr.picture_divisions(5), Some([4, 2]));
    assert_eq!(mgr.picture_map_relative(5), Some(true));
    assert_eq!(mgr.picture_remaining_frames(5), Some(0));
    assert_eq!(mgr.picture_draw_priority(5), Some(0));

    // 2. Move RGB tint over 4 frames (50,100,180 -> 150,0,200) and check midpoint interpolation + remaining frames.
    let mut move_args = [0_i32; 18];
    move_args[0] = 1; // op=1 move
    move_args[1] = 5;
    move_args[2] = 4; // duration
    move_args[6] = -1_000_000;
    move_args[7] = -1_000_000;
    move_args[8] = -1_000_000;
    move_args[9] = -1_000_000;
    move_args[10] = -1_000_000;
    move_args[12] = 0x0200_0000;
    move_args[15] = 150;
    move_args[16] = 0;
    move_args[17] = 200;
    mgr.execute(150, &move_args, &move_args, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_remaining_frames(5), Some(4));
    mgr.tick(2).unwrap();
    assert_eq!(mgr.picture_remaining_frames(5), Some(2));
    assert_eq!(mgr.picture_color_rgb(5), Some([100, 50, 190]));
    // Native WOLF (`GamePro.exe` `sub_697570`): a regular Move with unchanged X/Y preserves
    // free-deform corners instead of discarding them.
    assert_eq!(mgr.picture_free_corner(5, 0), Some([0, 15]));
    mgr.tick(2).unwrap();
    assert_eq!(mgr.picture_color_rgb(5), Some([150, 0, 200]));
}

fn assert_wave13b_standard_ranged_and_sharp_serde(mgr: &mut PictureManager) {
    // 3. Non-free-deform standard picture: neutral RGB `[100, 100, 100]`, sharp=false, corners=None.
    let std_args = [0, 6, 0, 1, 1, 1, 255, 20, 30, 100, 0];
    mgr.execute(150, &std_args, &std_args, "Picture/plain.png", |_| {
        Ok([32, 32])
    })
    .unwrap();
    assert_eq!(mgr.picture_sharp(6), Some(false));
    assert_eq!(mgr.picture_color_rgb(6), Some([100, 100, 100]));
    assert_eq!(mgr.picture_free_corner(6, 0), None);
    assert_eq!(mgr.picture_divisions(6), Some([1, 1]));
    assert_eq!(mgr.picture_map_relative(6), Some(false));

    // Absent picture returns None for all getters.
    assert_eq!(mgr.picture_free_corner(999, 0), None);
    assert_eq!(mgr.picture_color_rgb(999), None);
    assert_eq!(mgr.picture_sharp(999), None);

    // 4. Ranged `150` show applies pending `next_picture_sharp` to every created ID, then clears it.
    mgr.set_next_picture_sharp(true);
    let mut range_args = [0_i32; 15];
    range_args[0] = 0x0100_0000; // op=0 | range
    range_args[1] = 20;
    range_args[3] = 1;
    range_args[4] = 1;
    range_args[5] = 1;
    range_args[6] = 255;
    range_args[9] = 100;
    range_args[14] = 22;
    mgr.execute(150, &range_args, &range_args, "Picture/r.png", |_| {
        Ok([16, 16])
    })
    .unwrap();
    assert!(!mgr.next_picture_sharp());
    assert_eq!(mgr.picture_sharp(20), Some(true));
    assert_eq!(mgr.picture_sharp(21), Some(true));
    assert_eq!(mgr.picture_sharp(22), Some(true));

    // 5. #316 serde round-trip preserves `sharp` and `next_picture_sharp` (legacy JSON defaults to false).
    mgr.set_next_picture_sharp(true);
    let json = serde_json::to_string(mgr).unwrap();
    let restored: PictureManager = serde_json::from_str(&json).unwrap();
    assert!(restored.next_picture_sharp());
    assert_eq!(restored.picture_sharp(5), Some(true));
    assert_eq!(restored.picture_sharp(6), Some(false));
    let legacy_json = json
        .replace(",\"sharp\":true", "")
        .replace(",\"sharp\":false", "")
        .replace(",\"next_picture_sharp\":true", "");
    let legacy: PictureManager = serde_json::from_str(&legacy_json).unwrap();
    assert!(!legacy.next_picture_sharp());
    assert_eq!(legacy.picture_sharp(5), Some(false));
}

#[test]
fn video_picture_lifecycle_commands_limit_and_save_restore() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    let show = |id: i32, delay: i32| {
        let mut a = [0_i32; 14];
        a[1] = id;
        a[3] = 1;
        a[4] = 1;
        a[5] = 1;
        a[6] = 255;
        a[9] = 100;
        a[13] = delay;
        a
    };

    // 1. Immediate show emits Open with native `_loop.` detection.
    let a1 = show(1, 0);
    mgr.execute(150, &a1, &a1, "Movie/title_loop.mp4", |_| Ok([640, 360]))
        .unwrap();
    assert_eq!(
        mgr.sync_video_commands(),
        vec![VideoCommand::Open {
            picture_id: 1,
            path: "Movie/title_loop.mp4".into(),
            looping: true,
        }]
    );
    // Second sync with no changes emits nothing.
    assert!(mgr.sync_video_commands().is_empty());

    // 2. Host frame updates bump frame_index and update dimensions.
    assert_eq!(mgr.update_video_frame(1, [800, 450]), Some(1));
    assert_eq!(mgr.picture_dimensions(1), Some([800, 450]));

    // 3. Delayed show (`delay = 2`) does NOT emit Open until visible.
    let a2 = show(2, 2);
    mgr.execute(150, &a2, &a2, "Movie/op.mp4", |_| Ok([320, 240]))
        .unwrap();
    assert!(mgr.sync_video_commands().is_empty());
    mgr.tick(1).unwrap();
    assert!(mgr.sync_video_commands().is_empty());
    mgr.tick(1).unwrap();
    assert!(mgr.sync_video_commands().is_empty());
    mgr.tick(1).unwrap();
    assert_eq!(
        mgr.sync_video_commands(),
        vec![VideoCommand::Open {
            picture_id: 2,
            path: "Movie/op.mp4".into(),
            looping: false,
        }]
    );

    // 4. Overwriting picture 1 with a new video emits Close then Open.
    let a1_new = show(1, 0);
    mgr.execute(150, &a1_new, &a1_new, "Movie/title_loop.mp4", |_| {
        Ok([640, 360])
    })
    .unwrap();
    assert_eq!(
        mgr.sync_video_commands(),
        vec![
            VideoCommand::Close { picture_id: 1 },
            VideoCommand::Open {
                picture_id: 1,
                path: "Movie/title_loop.mp4".into(),
                looping: true,
            },
        ]
    );

    // 5. Save snapshot + restore closes pre-restore decoders and reopens restored videos.
    let snapshot_json = serde_json::to_string(&mgr).unwrap();
    let del2 = [2, 2, 0];
    mgr.execute(150, &del2, &del2, "", |_| Ok([1, 1])).unwrap();
    assert_eq!(
        mgr.sync_video_commands(),
        vec![VideoCommand::Close { picture_id: 2 }]
    );

    let mut restored: PictureManager = serde_json::from_str(&snapshot_json).unwrap();
    restored.ensure_monotonic_revisions(&mgr);
    assert_eq!(
        restored.sync_video_commands(),
        vec![
            VideoCommand::Close { picture_id: 1 },
            VideoCommand::Open {
                picture_id: 1,
                path: "Movie/title_loop.mp4".into(),
                looping: true,
            },
            VideoCommand::Open {
                picture_id: 2,
                path: "Movie/op.mp4".into(),
                looping: false,
            },
        ]
    );

    // 6. Enforces MAX_ACTIVE_VIDEOS (8) limit.
    for id in 3..=8 {
        let a = show(id, 0);
        restored
            .execute(150, &a, &a, "Movie/clip.mp4", |_| Ok([320, 240]))
            .unwrap();
    }
    let a9 = show(9, 0);
    assert!(matches!(
        restored.execute(150, &a9, &a9, "Movie/clip.mp4", |_| Ok([320, 240])),
        Err(PictureError::LimitExceeded(_))
    ));

    // 7. `close_all_videos` drains all active host decoders.
    let _ = restored.sync_video_commands();
    let closed = restored.close_all_videos();
    assert_eq!(closed.len(), 8);
    assert!(restored.close_all_videos().is_empty());
}

#[test]
fn issues33_34_cut_prefix_screenshot_and_parameterized_line_rendering() {
    let mut mgr = PictureManager::new(960, 720).unwrap();

    // #33: `<CUT/X0-960/Y0-720><SCREENSHOT>` and `<CUT/X10-50/Y20-80>Picture/bg.png`
    let show_ss = [0x00, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(
        150,
        &show_ss,
        &show_ss,
        "<CUT/X0-960/Y0-720><SCREENSHOT>",
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(mgr.picture_dimensions(10), Some([960, 720]));
    assert_eq!(mgr.take_pending_captures().len(), 1);

    let show_cut = [0x00, 11, 0, 1, 1, 1, 255, 100, 50, 100, 0];
    mgr.execute(
        150,
        &show_cut,
        &show_cut,
        "<CUT/X10-50/Y20-80>Picture/bg.png",
        |path| {
            assert_eq!(path, "Picture/bg.png");
            Ok([200, 100])
        },
    )
    .unwrap();
    assert_eq!(mgr.picture_dimensions(11), Some([40, 60]));

    // #34: `<LINE-2>` with `w=380, h=0` (RIMWING CE#91[1318]) and negative delta
    let line_h = [0x30, 12, 0, 380, 0, 1, 255, 10, 20, 100, 0];
    mgr.execute(150, &line_h, &line_h, "<LINE-2>", |_| unreachable!())
        .unwrap();
    let line_neg = [0x30, 13, 0, -40, -30, 1, 255, 100, 100, 100, 0];
    mgr.execute(150, &line_neg, &line_neg, "<LINE-4>", |_| unreachable!())
        .unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let cut_q = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(11))
        .expect("cropped image quad");
    assert!((cut_q.uv.u_min - 0.05).abs() < 1e-5);
    assert!((cut_q.uv.u_max - 0.25).abs() < 1e-5);
    assert!((cut_q.uv.v_min - 0.20).abs() < 1e-5);
    assert!((cut_q.uv.v_max - 0.80).abs() < 1e-5);

    let line_q = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(12))
        .expect("line-2 quad");
    match line_q.geometry {
        QuadGeometry::FreeCorners(pts) => {
            let min_x = pts.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
            let max_x = pts.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max);
            let min_y = pts.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
            let max_y = pts.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max);
            assert!((min_x - 10.0).abs() < 1e-3 && (max_x - 390.0).abs() < 1e-3);
            assert!((max_y - min_y - 2.0).abs() < 1e-3);
        }
        other => panic!("expected FreeCorners for <LINE-2>, got {other:?}"),
    }
}

#[test]
fn wolf35_composite_shape_high_scale_actor_attach_and_124_picture_queries() {
    let mut mgr = PictureManager::new(800, 600).unwrap();
    // #40: composite `<SQUARE>FRAME<GRADX-000-999>` parses cleanly as SquareFrame
    let sq_frame = [0x30, 1, 0, 200, 100, 1, 255, 10, 20, 100, 0];
    mgr.execute(
        150,
        &sq_frame,
        &sq_frame,
        "<SQUARE>FRAME<GRADX-000-999>",
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(mgr.picture_dimensions(1), Some([200, 100]));

    // #32: 1x1 black curtain stretched 80,000% x 60,000% -> 800x600 (never clamped to 100x100)
    let curtain = [
        0x0030_0000,
        2,
        0,
        1,
        1,
        1,
        255,
        0,
        0,
        80_000,
        0,
        0,
        0,
        0,
        0,
        100,
        100,
        100,
        60_000,
    ];
    mgr.execute(150, &curtain, &curtain, "Picture/black1x1.png", |_| {
        Ok([1, 1])
    })
    .unwrap();
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let curtain_q = scene
        .quads
        .iter()
        .find(|q| q.layer == RenderLayer::MapPicture(2))
        .expect("curtain quad");
    match curtain_q.geometry {
        QuadGeometry::Rect { width, height, .. } => {
            assert!(
                (width - 800.0).abs() < 0.01,
                "expected 800px width, got {width}"
            );
            assert!(
                (height - 600.0).abs() < 0.01,
                "expected 600px height, got {height}"
            );
        }
        other => panic!("expected Rect curtain quad, got {other:?}"),
    }
    assert_eq!(
        mgr.picture_filename_for_query(2),
        Some("Picture/black1x1.png")
    );

    // #32: `290[chara] 0x341` attaches picture 2 to actor `-2` with offset and syncs
    mgr.execute_actor_picture_attach(-2, 2, 1);
    mgr.sync_attached_actor_positions(|id| (id == -2).then_some([150, 260]));
    assert_eq!(mgr.picture_position(2).unwrap(), Some([150, 260]));

    // `124:0x4000` selectors 24 (anchor) & 33 (elapsed frames)
    assert_eq!(mgr.picture_anchor_code(2), Some(0));
    assert_eq!(mgr.picture_elapsed_frames(2), Some(0));
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(mgr.picture_elapsed_frames(2), Some(2));
}

#[test]
fn phase2_124_0x4000_queries_and_frontmost_picture_at() {
    let mut mgr = PictureManager::new(640, 480).unwrap();

    // 1. All 7 WOLF anchor codes (`sel 24`): 0=>0, 1=>11, 2=>2, 3=>20, 4=>22, 5=>10, 6=>12
    let expected_anchors = [(0, 0), (1, 11), (2, 2), (3, 20), (4, 22), (5, 10), (6, 12)];
    for (idx, (raw_anchor, expected)) in expected_anchors.into_iter().enumerate() {
        let pid = 10 + idx as i32;
        let flags = raw_anchor << 12;
        let args = [flags, pid, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &args, &args, "a.png", |_| Ok([32, 32]))
            .unwrap();
        assert_eq!(mgr.picture_anchor_code(pid), Some(expected));
    }

    // 2. Active existence (`sel 25`), blend mode (`sel 30`), move duration (`sel 32`), remaining (`sel 33`)
    // Create pic 100 with Sub blend (`2 << 8 = 0x200`) and duration 10
    let show100 = [0x200, 100, 10, 1, 1, 1, 255, 50, 50, 100, 0];
    mgr.execute(150, &show100, &show100, "b.png", |_| Ok([40, 40]))
        .unwrap();
    assert!(mgr.picture_exists_active(100));
    assert!(!mgr.picture_exists_active(999));
    assert_eq!(mgr.picture_blend_mode(100), Some(2));
    assert_eq!(mgr.picture_move_duration(100), Some(10));
    assert_eq!(mgr.picture_remaining_frames(100), Some(10));
    mgr.tick(3).unwrap();
    assert_eq!(mgr.picture_remaining_frames(100), Some(7));

    // 3. Delayed create stub is NOT active (`picture_exists_active == false`) until delay expires,
    //    and `min`/`max` delay frames (`sel 34`/`35`) inspect queued delays >= 1.
    let delayed_show = [0, 200, 0, 1, 1, 1, 255, 50, 50, 100, 0, 0, 0, 5];
    mgr.execute(150, &delayed_show, &delayed_show, "c.png", |_| Ok([40, 40]))
        .unwrap();
    assert!(!mgr.picture_exists_active(200));
    let fx_d3 = [0x20, 0, 100, 100, 5, 0, 0, 3];
    let fx_d8 = [0x20, 0, 90, 110, 10, 0, 0, 8];
    mgr.execute(290, &fx_d3, &fx_d3, "", |_| unreachable!())
        .unwrap();
    mgr.execute(290, &fx_d8, &fx_d8, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_min_delay_frames(100), 3);
    assert_eq!(mgr.picture_max_delay_frames(100), 8);
    assert_eq!(mgr.picture_min_delay_frames(10), -1);
    assert_eq!(mgr.picture_max_delay_frames(10), -1);

    // 4. prev_picture_id (`sel 36`) & next_picture_id (`sel 37`) over sorted picture table
    //    (IDA §2.4.2: fallback returns `id` itself; includes pending entries in table!)
    assert_eq!(mgr.prev_picture_id(10), 10);
    assert_eq!(mgr.next_picture_id(16), 100);
    assert_eq!(mgr.prev_picture_id(100), 16);
    assert_eq!(mgr.next_picture_id(100), 200);
    assert_eq!(mgr.next_picture_id(200), 200);

    // 5. frontmost_picture_at (`0x2000 sel 156/157`): priority vs ID & `-2_000_000_000` fallback
    let show101 = [0, 101, 0, 1, 1, 1, 255, 50, 50, 100, 0];
    mgr.execute(150, &show101, &show101, "d.png", |_| Ok([40, 40]))
        .unwrap();
    // Boost pic 100 draw_priority = 5 above pic 101 (priority 0)
    let prio = [0x1c0, 0, 100, 100, 5, 0, 0];
    mgr.execute(290, &prio, &prio, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.frontmost_picture_at(60.0, 60.0, true), 100); // sel 156: highest (priority, id)
    assert_eq!(mgr.frontmost_picture_at(60.0, 60.0, false), 101); // sel 157: highest id
    assert_eq!(mgr.frontmost_picture_at(500.0, 400.0, true), -2_000_000_000);
    assert_eq!(
        mgr.frontmost_picture_at(500.0, 400.0, false),
        -2_000_000_000
    );
}

#[test]
fn odd_dimension_fractional_anchor_floor_and_hit_test_match_native() {
    let rect = |[x, y, width, height]: [f32; 4]| QuadGeometry::Rect {
        x,
        y,
        width,
        height,
    };
    let mut mgr = PictureManager::new(640, 480).unwrap();

    // 1. Odd-dimension Center anchor (`anchor=1`, 141x59 at (320, 452), scale 100%):
    //    Native `sub_48FE00` computes `floor(320.0 - 70.5) = 249` and `floor(452.0 - 29.5) = 422`,
    //    with right/bottom `floor(390.5) = 390` (width 141) and `floor(481.5) = 481` (height 59).
    let show_center = [1 << 12, 10, 0, 1, 1, 1, 255, 320, 452, 100, 0];
    mgr.execute(
        150,
        &show_center,
        &show_center,
        "bt_backwindow1.png",
        |_| Ok([141, 59]),
    )
    .unwrap();
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene.quads[0].geometry, rect([249.0, 422.0, 141.0, 59.0]));

    // Hit-test boundaries must match the exact floored native rect `[249..390, 422..481)`.
    assert_eq!(mgr.frontmost_picture_at(248.9, 450.0, true), -2_000_000_000);
    assert_eq!(mgr.frontmost_picture_at(249.0, 422.0, true), 10);
    assert_eq!(mgr.frontmost_picture_at(389.9, 480.9, true), 10);
    assert_eq!(mgr.frontmost_picture_at(390.0, 450.0, true), -2_000_000_000);
    assert_eq!(mgr.frontmost_picture_at(320.0, 481.0, true), -2_000_000_000);

    // 2. Fractionally scaled odd picture (101x51 @ 50% -> 50.5x25.5, anchor=1 at (100, 100)):
    //    x0=floor(74.75)=74, x1=floor(125.25)=125 -> width 51;
    //    y0=floor(87.25)=87, y1=floor(112.75)=112 -> height 25.
    let show_scaled = [1 << 12, 11, 0, 1, 1, 1, 255, 100, 100, 50, 0];
    mgr.execute(150, &show_scaled, &show_scaled, "scaled.png", |_| {
        Ok([101, 51])
    })
    .unwrap();

    // 3. Negative screen coordinates must floor (not truncate toward zero), matching native +10000 bias:
    //    floor(-10.0 - 70.5) = -81, floor(-10.0 - 29.5) = -40.
    let show_neg = [1 << 12, 12, 0, 1, 1, 1, 255, -10, -10, 100, 0];
    mgr.execute(150, &show_neg, &show_neg, "neg.png", |_| Ok([141, 59]))
        .unwrap();

    // 4. Extended middle anchors (5=TopCenter, 6=BottomCenter, 7=MiddleLeft, 8=MiddleRight) with odd dims.
    for (idx, (anchor, expected)) in [
        (5u32, [249.0f32, 100.0, 141.0, 59.0]),
        (6u32, [249.0, 41.0, 141.0, 59.0]),
        (7u32, [320.0, 70.0, 141.0, 59.0]),
        (8u32, [179.0, 70.0, 141.0, 59.0]),
    ]
    .into_iter()
    .enumerate()
    {
        let id = 20 + idx as i32;
        let show = [(anchor << 12) as i32, id, 0, 1, 1, 1, 255, 320, 100, 100, 0];
        mgr.execute(150, &show, &show, "mid.png", |_| Ok([141, 59]))
            .unwrap();
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        let quad = sc
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::for_picture_id(id))
            .unwrap();
        assert_eq!(quad.geometry, rect(expected), "anchor={anchor}");
    }

    // 5. Rotated odd-dimension centered picture has zero +0.5px center bias:
    //    pos=(320, 452), dims=(141, 59), rot=900 tenths -> rect centered at exact (320.0, 452.0).
    let show_rot = [1 << 12, 30, 0, 1, 1, 1, 255, 320, 452, 100, 900];
    mgr.execute(150, &show_rot, &show_rot, "rot.png", |_| Ok([141, 59]))
        .unwrap();

    let sc = mgr.emit_render_scene(vec![]).unwrap();
    let find_rect = |id: i32| {
        sc.quads
            .iter()
            .find(|q| q.layer == RenderLayer::for_picture_id(id))
            .unwrap()
            .geometry
    };
    assert_eq!(find_rect(11), rect([74.0, 87.0, 51.0, 25.0]));
    assert_eq!(find_rect(12), rect([-81.0, -40.0, 141.0, 59.0]));
    assert_eq!(find_rect(30), rect([249.5, 422.5, 141.0, 59.0]));
}

#[test]
fn verifier_199_undivided_pattern_native_export_roundtrip_and_move_anim_oob_consistency() {
    use crate::picture::{NativeImagePicRestore, NativePicCommon};

    let mut mgr = PictureManager::new(320, 240).unwrap();

    // 1. Undivided File pictures with pattern=0 (hidden) and pattern=-2 (visible) must roundtrip
    //    through `export_native_pictures` -> `restore_native_image_picture` preserving pattern & visibility.
    let show_zero = [0, 40, 0, 1, 1, 0, 255, 10, 10, 100, 0];
    let show_neg = [0, 41, 0, 1, 1, -2, 255, 50, 10, 100, 0];
    mgr.execute(150, &show_zero, &show_zero, "Picture/solid.png", |_| {
        Ok([32, 32])
    })
    .unwrap();
    mgr.execute(150, &show_neg, &show_neg, "Picture/solid.png", |_| {
        Ok([32, 32])
    })
    .unwrap();

    let exported =
        mgr.export_native_pictures(&|s| s.as_bytes().to_vec(), &|s| s.as_bytes().to_vec(), true);
    let nat_40 = exported.iter().find(|p| p.id == 40).unwrap();
    let nat_41 = exported.iter().find(|p| p.id == 41).unwrap();
    assert_eq!(nat_40.pattern, 0);
    assert_eq!(nat_41.pattern, -2);

    let mut restored = PictureManager::new(320, 240).unwrap();
    for nat in [nat_40, nat_41] {
        restored.restore_native_image_picture(NativeImagePicRestore {
            id: nat.id,
            path: String::from_utf8(nat.content.raw.clone()).unwrap(),
            sheet_size: [32, 32],
            crop: None,
            div: [1, 1],
            pattern: nat.pattern,
            common: NativePicCommon {
                anchor: 0,
                blend: BlendMode::Normal,
                pos: [10, 10],
                scale: [100, 100],
                rotation: 0,
                opacity: 255,
                color: [100, 100, 100],
                masked: false,
                map_relative: false,
            },
        });
    }
    assert_eq!(restored.picture_pattern_cell(40), Some(0));
    assert_eq!(restored.picture_pattern_cell(41), Some(-2));
    let sc_restored = restored.emit_render_scene(vec![]).unwrap();
    let layers: Vec<RenderLayer> = sc_restored.quads.iter().map(|q| q.layer).collect();
    assert!(
        !layers.contains(&RenderLayer::for_picture_id(40)),
        "exported/re-imported undivided pattern=0 must stay hidden"
    );
    assert!(
        layers.contains(&RenderLayer::for_picture_id(41)),
        "exported/re-imported undivided pattern=-2 must stay visible"
    );

    // 2. Active `op=290` loop (`0x90`) & ping-pong (`0xA0`) animations interrupted by `Move(pat=0)`
    //    must keep cycling cleanly inside `first..=last` (never diverging `0 -> -1 -> -2`!), and
    //    fall back to hidden `base = 0` once `0x190` stops the animation (verified on GamePro.exe 3.73).
    for (anim_mode, dur) in [(0x90, 2), (0xA0, 1)] {
        let mut amgr = PictureManager::new(320, 240).unwrap();
        let show = [0, 10, 0, 2, 2, 1, 255, 10, 10, 100, 0];
        amgr.execute(150, &show, &show, "Picture/grid2x2.png", |_| Ok([64, 64]))
            .unwrap();
        let anim = [anim_mode, dur, 10, 10, 1, 3, 0];
        amgr.execute(290, &anim, &anim, "", |_| unreachable!())
            .unwrap();
        amgr.tick(1).unwrap();
        amgr.tick(1).unwrap();
        amgr.tick(1).unwrap();
        let mv0 = [1, 10, 0, 0, 0, 0, 255, 10, 10, 100, 0];
        amgr.execute(150, &mv0, &mv0, "", |_| unreachable!())
            .unwrap();
        for _ in 0..8 {
            amgr.tick(1).unwrap();
            let cell = amgr.picture_pattern_cell(10).unwrap();
            assert!(
                (1..=3).contains(&cell),
                "mode 0x{anim_mode:x} cell {cell} must stay within 1..=3 while animating"
            );
            assert_eq!(amgr.emit_render_scene(vec![]).unwrap().quads.len(), 1);
        }
        // Stop animation (`0x190`): falls back to `frames.base == 0` -> hidden!
        let stop = [0x190, 0, 10, 10, 0, 0, 0];
        amgr.execute(290, &stop, &stop, "", |_| unreachable!())
            .unwrap();
        assert_eq!(amgr.picture_pattern_cell(10), Some(0));
        assert!(amgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
    }

    // 3. `Move(pat > total)` matches `Show(pat > total)`: stores raw `5`, renders transparent,
    //    and stays consistent with `entry.pattern` / `export_native_pictures`.
    let mut omgr = PictureManager::new(320, 240).unwrap();
    let show = [0, 10, 0, 2, 2, 1, 255, 10, 10, 100, 0];
    omgr.execute(150, &show, &show, "Picture/grid2x2.png", |_| Ok([64, 64]))
        .unwrap();
    let mv5 = [1, 10, 0, 0, 0, 5, 255, 10, 10, 100, 0];
    omgr.execute(150, &mv5, &mv5, "", |_| unreachable!())
        .unwrap();
    assert_eq!(omgr.picture_pattern_cell(10), Some(5));
    assert!(omgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
    let exp_oob =
        omgr.export_native_pictures(&|s| s.as_bytes().to_vec(), &|s| s.as_bytes().to_vec(), true);
    assert_eq!(exp_oob[0].pattern, 5);
}
