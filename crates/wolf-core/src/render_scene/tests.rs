use super::*;

#[test]
fn gradient_spec_uses_native_digit_times_29_mapping() {
    let grad = GradientSpec::parse("<GRADY-000-725>", 1280, 720).unwrap();
    assert_eq!(grad.axis, GradientAxis::Vertical);
    assert_eq!(grad.start_rgb, [0, 0, 0]);
    assert_eq!(grad.end_rgb, [203, 58, 145]);
    assert_eq!(grad.sample_rgb(0, 0), [0, 0, 0]);
    assert_eq!(grad.sample_rgb(0, 360), [101, 29, 72]);
    assert_eq!(grad.sample_rgb(0, 719), [202, 57, 144]);

    let nine = GradientSpec::parse("<GRADX-999-555>", 10, 2).unwrap();
    assert_eq!(nine.start_rgb, [255, 255, 255]);
    assert_eq!(nine.end_rgb, [145, 145, 145]);

    assert!(GradientSpec::parse("<GRADZ-000-000>", 10, 10).is_err());
    assert!(GradientSpec::parse("<GRADY-00a-000>", 10, 10).is_err());
    let empty = GradientSpec::parse("<GRADY-000-000>", 0, 10).unwrap();
    assert!(empty.is_empty());
    assert_eq!((empty.width, empty.height), (0, 10));
    let neg = GradientSpec::parse("<GRADX-999-333>", -5, 218).unwrap();
    assert!(neg.is_empty());
    let huge = GradientSpec::parse("<GRADX-123-789>", 10_000, 5_000).unwrap();
    assert!(!huge.is_empty());
    assert_eq!((huge.width, huge.height), (10_000, 5_000));
}

#[test]
fn tr_ink_offset_matches_ida_verified_boundary_and_midpoint_values() {
    let full_old = TransitionState::compute_ink_offset(255);
    assert_eq!(TransitionState::evaluate_mask_alpha(0, full_old), 1.0);
    assert_eq!(TransitionState::evaluate_mask_alpha(255, full_old), 1.0);

    let full_new = TransitionState::compute_ink_offset(0);
    assert_eq!(TransitionState::evaluate_mask_alpha(0, full_new), 0.0);
    assert_eq!(TransitionState::evaluate_mask_alpha(255, full_new), 0.0);

    // draw_timer = 2, duration = 4 -> opacity = 127
    let mid = TransitionState::from_timers(
        TransitionKind::Mask {
            texture: TextureRef::ImagePath("SystemGraphic/tr_ink.png".into()),
        },
        TextureRef::ScreenCapture { capture_id: 1 },
        2,
        4,
        false,
    );
    assert_eq!(mid.opacity, 127);
    assert_eq!(TransitionState::evaluate_mask_alpha(0, mid.ink_offset), 0.0);
    let a_mid = TransitionState::evaluate_mask_alpha(128, mid.ink_offset);
    assert_eq!((255.0 * a_mid).round() as u8, 124);
    assert_eq!((255.0 * (1.0 - a_mid)).round() as u8, 131);
    assert_eq!(
        TransitionState::evaluate_mask_alpha(255, mid.ink_offset),
        1.0
    );
}

#[test]
fn render_scene_json_round_trip() {
    let mut scene = RenderScene::new(1280, 720);
    scene.screen_tone = [-64, 0, 32, 0];
    scene.screen_shake = [4.0, -2.0];
    scene.scene_zoom = Some(SceneZoom {
        center: [640.0, 360.0],
        scale_percent: 150.0,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(10),
        texture: TextureRef::ImagePath("Picture/bg.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 10.0,
            y: 20.0,
            width: 320.0,
            height: 240.0,
        },
        rotation: DrawQuad::wolf_tenths_to_radians(900),
        opacity: 200,
        rgb_tint: [50, -30, 0],
        blend: BlendMode::Add,
        masked: true,
    });
    let json = serde_json::to_string(&scene).unwrap();
    let restored: RenderScene = serde_json::from_str(&json).unwrap();
    assert_eq!(scene, restored);
}

#[test]
fn nine_slice_spec_accepts_animated_tiny_and_oversized_dimensions() {
    let tiny = NineSliceSpec::new("SystemFile/Window.png", [48, 48], 8, 0).unwrap();
    assert_eq!(tiny.corner_size(), [16, 16]);
    assert_eq!([tiny.width, tiny.height], [8, 1]);

    let huge = NineSliceSpec::new("SystemFile/Window.png", [48, 48], 8000, 8000).unwrap();
    assert_eq!([huge.width, huge.height], [8000, 8000]);

    // Non-3-divisible skins (e.g. `640x360`, `40x40`, `2x2`) are valid per native WOLF integer `dim / 3`
    let hd = NineSliceSpec::new("Effect/Eff_hiiro.png", [640, 360], 640, 360).unwrap();
    assert_eq!(hd.corner_size(), [213, 120]);
    assert!((hd.u_steps()[1] - 213.0 / 640.0).abs() < 1e-6);
    assert!((hd.u_steps()[2] - 427.0 / 640.0).abs() < 1e-6);
    assert!((hd.v_steps()[1] - 1.0 / 3.0).abs() < 1e-6);

    let small = NineSliceSpec::new("tiny.png", [2, 2], 64, 64).unwrap();
    assert_eq!(small.corner_size(), [0, 0]);
    assert_eq!(small.u_steps(), [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(small.v_steps(), [0.0, 0.0, 1.0, 1.0]);

    // Zero-sized skins are still rejected
    assert!(NineSliceSpec::new("empty.png", [0, 48], 64, 64).is_err());
    assert!(NineSliceSpec::new("empty.png", [48, 0], 64, 64).is_err());
}

#[test]
fn screen_tone_only_affects_map_and_negative_background_pictures() {
    assert!(RenderLayer::MapParallax.affected_by_screen_tone());
    assert!(RenderLayer::MapParallax.is_map_pass());
    assert!(RenderLayer::MapParallax < RenderLayer::BackgroundPicture(i32::MIN));
    assert!(RenderLayer::BackgroundPicture(-100_000).affected_by_screen_tone());
    assert!(!RenderLayer::BackgroundPicture(-100_000).is_map_pass());
    assert!(RenderLayer::BackgroundPicture(-300_000).affected_by_screen_tone());
    assert!(RenderLayer::MapTilePriority0.affected_by_screen_tone());
    assert!(RenderLayer::MapFloorPicture(-2).affected_by_screen_tone());
    assert!(!RenderLayer::MapFloorPicture(-2).is_map_pass());
    assert!(
        RenderLayer::MapActorBelow {
            depth_y: 32,
            sub_order: 0
        }
        .affected_by_screen_tone()
    );
    assert!(
        RenderLayer::MapInterleaved {
            depth_y: 32,
            sub_order: 0
        }
        .affected_by_screen_tone()
    );
    assert!(
        RenderLayer::MapActorAbove {
            depth_y: 32,
            sub_order: 0
        }
        .affected_by_screen_tone()
    );
    assert!(RenderLayer::MapTilePriority2.affected_by_screen_tone());
    assert!(RenderLayer::MapFog.affected_by_screen_tone());
    assert!(RenderLayer::MapFog.is_map_pass());
    // Positive-ID pictures (`0..99_999` and `>= 100_000`) are drawn above map screen tone.
    assert!(!RenderLayer::MapPicture(0).affected_by_screen_tone());
    assert!(!RenderLayer::MapPicture(1).affected_by_screen_tone());
    assert!(!RenderLayer::MapPicture(99_999).affected_by_screen_tone());
    assert!(!RenderLayer::UiPicture(100_000).affected_by_screen_tone());
    assert!(!RenderLayer::ScreenOverlay(0).affected_by_screen_tone());
}

#[test]
fn picture_id_layer_mapping_and_quad_sort_order() {
    // Exact 4-layer picture mapping & full painter's order (`GamePro.exe` `0x47a590`, `0x4c10d0..0x4c12c3`)
    assert_eq!(
        RenderLayer::for_picture_id(-100_000),
        RenderLayer::BackgroundPicture(-100_000)
    );
    assert_eq!(
        RenderLayer::for_picture_id(-99_999),
        RenderLayer::MapFloorPicture(-99_999)
    );
    assert_eq!(
        RenderLayer::for_picture_id(-2),
        RenderLayer::MapFloorPicture(-2)
    );
    assert_eq!(
        RenderLayer::for_picture_id(-1),
        RenderLayer::MapFloorPicture(-1)
    );
    assert_eq!(RenderLayer::for_picture_id(0), RenderLayer::MapPicture(0));
    assert_eq!(
        RenderLayer::for_picture_id(99_999),
        RenderLayer::MapPicture(99_999)
    );
    assert_eq!(
        RenderLayer::for_picture_id(100_000),
        RenderLayer::UiPicture(100_000)
    );
    assert_eq!(RenderLayer::MapFloorPicture(-2).picture_id(), Some(-2));

    let ordered = [
        RenderLayer::MapParallax,
        RenderLayer::BackgroundPicture(-100_000),
        RenderLayer::MapTilePriority0,
        RenderLayer::MapFloorPicture(-2),
        RenderLayer::MapActorBelow {
            depth_y: 32,
            sub_order: 0,
        },
        RenderLayer::MapInterleaved {
            depth_y: 32,
            sub_order: 0,
        },
        RenderLayer::MapActorAbove {
            depth_y: 32,
            sub_order: 0,
        },
        RenderLayer::MapTilePriority2,
        RenderLayer::MapFog,
        RenderLayer::MapPicture(0),
        RenderLayer::UiPicture(100_000),
        RenderLayer::ScreenOverlay(0),
    ];
    for pair in ordered.windows(2) {
        assert!(pair[0] < pair[1], "expected {:?} < {:?}", pair[0], pair[1]);
    }

    // Verify `sort_quads` preserves exact `MapTilePriority2 < MapFog < MapPicture` order even
    // when non-empty `picture_priorities` takes the custom tuple-key branch.
    let mut scene = RenderScene::new(320, 240);
    scene.picture_priorities.insert(0, -10);
    for layer in [
        RenderLayer::MapPicture(0),
        RenderLayer::MapFog,
        RenderLayer::MapTilePriority2,
        RenderLayer::MapParallax,
    ] {
        scene.quads.push(DrawQuad {
            layer,
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
    }
    scene.sort_quads();
    let sorted_layers: Vec<_> = scene.quads.iter().map(|q| q.layer).collect();
    assert_eq!(
        sorted_layers,
        vec![
            RenderLayer::MapParallax,
            RenderLayer::MapTilePriority2,
            RenderLayer::MapFog,
            RenderLayer::MapPicture(0),
        ]
    );
}

#[test]
fn render_scale_recommendations_backing_dimensions_and_legacy_serde() {
    assert_eq!(RenderScene::recommended_render_scale([320, 240]), 2);
    assert_eq!(RenderScene::recommended_render_scale([480, 360]), 2);
    assert_eq!(RenderScene::recommended_render_scale([640, 360]), 1);
    assert_eq!(RenderScene::recommended_render_scale([640, 480]), 1);
    assert_eq!(RenderScene::recommended_render_scale([1280, 720]), 1);

    let mut scene = RenderScene::new(320, 240);
    assert_eq!(scene.render_scale, 1);
    assert_eq!(scene.backing_dimensions(), [320, 240]);

    scene.render_scale = 2;
    assert_eq!(scene.effective_render_scale(), 2);
    assert_eq!(scene.backing_dimensions(), [640, 480]);

    scene.render_scale = 0;
    assert_eq!(scene.effective_render_scale(), 1);
    scene.render_scale = 9;
    assert_eq!(scene.effective_render_scale(), 4);

    // `#316` legacy RenderScene JSON without `render_scale` or `cursor_visible` defaults cleanly
    let mut val = serde_json::to_value(RenderScene::new(320, 240)).unwrap();
    val.as_object_mut().unwrap().remove("render_scale");
    val.as_object_mut().unwrap().remove("cursor_visible");
    let legacy: RenderScene = serde_json::from_value(val).unwrap();
    assert_eq!(legacy.render_scale, 1);
    assert!(legacy.cursor_visible);
    assert_eq!(legacy.backing_dimensions(), [320, 240]);
}

#[test]
fn issue24_gradient_spec_clamps_dimensions_and_detects_empty() {
    let zero_w = GradientSpec::parse("<GRADX-999-000>", 0, 24).expect("zero width parses");
    assert_eq!((zero_w.width, zero_w.height), (0, 24));
    assert!(zero_w.is_empty());

    let neg_h =
        GradientSpec::parse("<GRADY-900-009>", 64, -10).expect("negative height clamps to 0");
    assert_eq!((neg_h.width, neg_h.height), (64, 0));
    assert!(neg_h.is_empty());

    let huge = GradientSpec::parse("<GRADX-123-456>", 99_999_999, 48).expect("huge width clamps");
    assert_eq!(huge.width, 16_777_216);
    assert_eq!(huge.height, 48);
    assert!(!huge.is_empty());
}

#[test]
fn collect_capture_ids_covers_requests_quads_masks_and_transitions() {
    let mut scene = RenderScene::new(320, 240);
    scene.capture_requests.push(CaptureRequest {
        capture_id: 1,
        viewport: [320, 240],
        map_only: false,
    });
    scene.capture_requests.push(CaptureRequest {
        capture_id: 2,
        viewport: [320, 240],
        map_only: true,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapFloorPicture(-5),
        texture: TextureRef::MapCapture { capture_id: 2 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 320.0,
            height: 240.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 320.0,
            height: 240.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, -255, -255],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: TextureRef::ScreenCapture { capture_id: 3 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 160.0,
            height: 120.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.screen_mask_ops.push(ScreenMaskOp::AndImage {
        texture: TextureRef::ScreenCapture { capture_id: 4 },
        x: 0,
        y: 0,
        centered: false,
    });
    scene.transition = Some(TransitionState {
        kind: TransitionKind::Fade,
        captured: TextureRef::ScreenCapture { capture_id: 5 },
        progress: 0.5,
        opacity: 128,
        ink_offset: 0.0,
        black_backdrop: false,
    });

    assert_eq!(scene.collect_screen_capture_ids(), vec![1, 3, 5, 4]);
    assert_eq!(scene.collect_map_capture_ids(), vec![2]);

    let without_self = scene.map_only_clone_without_capture(2);
    assert!(without_self.capture_requests.is_empty());
    assert_eq!(without_self.quads.len(), 1);
    assert_eq!(without_self.quads[0].layer, RenderLayer::MapTilePriority0);
}
