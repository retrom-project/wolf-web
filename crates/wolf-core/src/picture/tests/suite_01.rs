use super::*;

#[test]
fn create_fade_move_and_erase_emit_expected_quads_and_tombstones() {
    let mut mgr = PictureManager::new(320, 240).unwrap();
    let create = [0, 100, 20, 1, 1, 1, 255, 10, 20, 100, 0];
    mgr.execute(150, &create, &create, "Picture/a.png", |_| Ok([40, 30]))
        .unwrap();
    // Opacity starts at 0 on duration=20 create
    let scene0 = mgr.emit_render_scene(vec![]).unwrap();
    assert!(scene0.quads.is_empty());

    mgr.tick(10).unwrap();
    let scene10 = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene10.quads.len(), 1);
    assert_eq!(scene10.quads[0].opacity, 128);

    mgr.tick(10).unwrap();
    let scene20 = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene20.quads[0].opacity, 255);

    // Erase over 20 ticks
    let erase = [2, 100, 20];
    mgr.execute(150, &erase, &erase, "", |_| unreachable!())
        .unwrap();
    mgr.tick(10).unwrap();
    assert_eq!(mgr.picture_count(), 1);
    assert_eq!(mgr.emit_render_scene(vec![]).unwrap().quads[0].opacity, 127);

    mgr.tick(10).unwrap();
    assert_eq!(mgr.picture_count(), 0);
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
}

#[test]
fn triangle_swing_matches_native_truncation_sequence() {
    let mut mgr = PictureManager::new(16, 16).unwrap();
    let create = [0, 10, 0, 1, 1, 1, 255, 6, 6, 100, 0];
    mgr.execute(150, &create, &create, "p.png", |_| Ok([1, 1]))
        .unwrap();
    let swing = [48, 3, 10, 10, 2, -2, 2, 0];
    mgr.execute(290, &swing, &swing, "", |_| unreachable!())
        .unwrap();
    let expected = [
        [6, 6],
        [5, 7],
        [4, 8],
        [4, 8],
        [5, 7],
        [6, 6],
        [6, 6],
        [7, 5],
        [8, 4],
        [8, 4],
        [7, 5],
        [6, 6],
        [6, 6],
    ];
    for (i, pos) in expected.into_iter().enumerate() {
        if i != 0 {
            mgr.tick(1).unwrap();
        }
        assert_eq!(
            mgr.picture_effect_position(10).unwrap(),
            Some(pos),
            "tick {i}"
        );
    }
}

#[test]
fn delayed_create_move_and_queue_clear_follow_predecrement_semantics() {
    let mut mgr = PictureManager::new(20, 20).unwrap();
    let create = [
        4096,
        100,
        0,
        1,
        1,
        1,
        255,
        5,
        5,
        100,
        0,
        0,
        0x0200_0000,
        2,
        0,
        100,
        100,
        100,
    ];
    let movement = [
        0x10001,
        100,
        0,
        0,
        0,
        1,
        255,
        2,
        -2,
        100,
        0,
        0,
        0x0200_0000,
        2,
        0,
        100,
        100,
        100,
    ];
    mgr.execute(150, &create, &create, "p.png", |_| Ok([2, 2]))
        .unwrap();
    mgr.execute(150, &movement, &movement, "", |_| unreachable!())
        .unwrap();
    mgr.tick(2).unwrap();
    assert!(mgr.picture_exists(100));
    assert_eq!(mgr.picture_dimensions(100), Some([0, 0]));
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

    // Delay reaches 0 on tick 2, fires on tick 3
    mgr.tick(1).unwrap();
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene.quads.len(), 1);
    // Center (5+2, 5-2) = (7, 3) minus origin (1, 1) -> (6, 2)
    assert_eq!(
        scene.quads[0].geometry,
        QuadGeometry::Rect {
            x: 6.0,
            y: 2.0,
            width: 2.0,
            height: 2.0,
        }
    );
}

#[test]
fn horizontal_strip_and_nine_slice_and_gradient_emit_pure_quads() {
    let mut mgr = PictureManager::new(1280, 720).unwrap();

    // 3-column strip selecting cell 2 (1-based)
    let strip = [0, 1, 0, 3, 1, 2, 255, 0, 0, 100, 0];
    mgr.execute(150, &strip, &strip, "strip.png", |_| Ok([30, 10]))
        .unwrap();
    assert_eq!(mgr.picture_dimensions(1), Some([10, 10]));

    // 9-slice window (7x5 from 3x3 skin)
    let window = [48, 2, 0, 7, 5, 1, 255, 10, 20, 100, 0];
    mgr.execute(150, &window, &window, "win.png", |_| Ok([3, 3]))
        .unwrap();

    // Gradient multiply layer
    let grad = [816, 3, 0, 1280, 720, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &grad, &grad, "<GRADY-555-555>", |_| unreachable!())
        .unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    // 1 strip quad + 9 window quads + 1 gradient quad = 11 quads
    assert_eq!(scene.quads.len(), 11);
    assert!((scene.quads[0].uv.u_min - 1.0 / 3.0).abs() < 1e-6);
    assert!((scene.quads[0].uv.u_max - 2.0 / 3.0).abs() < 1e-6);
    assert_eq!(scene.quads[10].blend, BlendMode::Multiply);
    assert!(matches!(scene.quads[10].texture, TextureRef::Gradient(_)));

    // Animate strip 1..=3 every 2 ticks
    let anim = [144, 2, 1, 1, 1, 3, 0, 0];
    mgr.execute(290, &anim, &anim, "", |_| unreachable!())
        .unwrap();
    assert!((mgr.emit_render_scene(vec![]).unwrap().quads[0].uv.u_min - 0.0).abs() < 1e-6);
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert!((mgr.emit_render_scene(vec![]).unwrap().quads[0].uv.u_min - 1.0 / 3.0).abs() < 1e-6);
}

#[test]
fn screen_tone_flash_and_transition_state_emitted_cleanly() {
    let mut mgr = PictureManager::new(64, 64).unwrap();
    // Tone 151 to 0% RGB over duration 1 (inclusive -> 2 ticks)
    mgr.execute(151, &[0, 1], &[0, 1], "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![]).unwrap().screen_tone,
        [0, 0, 0, 0]
    );
    mgr.tick(1).unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![]).unwrap().screen_tone,
        [-128, -128, -128, 0]
    );

    // Configure mask transition (160/161/162)
    mgr.execute(
        160,
        &[2, 0x10000, 4],
        &[2, 0x10000, 4],
        "tr_ink.png",
        |_| Ok([64, 64]),
    )
    .unwrap();
    mgr.execute(161, &[], &[], "", |_| unreachable!()).unwrap();
    mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();
    assert!(mgr.vm_blocked());
    assert_eq!(mgr.take_pending_captures().len(), 1);
    mgr.tick(1).unwrap(); // timer=3, draw_timer=2 -> opacity=127
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let tr = scene.transition.unwrap();
    assert_eq!(tr.opacity, 127);
    assert!(matches!(tr.kind, TransitionKind::Mask { .. }));

    mgr.tick(3).unwrap();
    assert!(mgr.transition_active());
    mgr.complete_transition_frame();
    assert!(!mgr.transition_active());
    assert!(!mgr.vm_blocked());
}

#[test]
fn manager_state_json_round_trip() {
    let mut mgr = PictureManager::new(320, 240).unwrap();
    let create = [0, 5, 0, 1, 1, 1, 255, 10, 20, 100, 0];
    mgr.execute(150, &create, &create, "Picture/hero.png", |_| Ok([64, 64]))
        .unwrap();
    let json = serde_json::to_string(&mgr).unwrap();
    let restored: PictureManager = serde_json::from_str(&json).unwrap();
    assert_eq!(mgr, restored);
}

#[test]
fn divided_2d_sheet_shapes_free_corners_dynamic_text_and_extended_124_getters() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    assert_divided_2d_sheet_and_anim(&mut mgr);
    assert_procedural_shapes_and_nine_slice(&mut mgr);
    assert_free_deform_and_sentinel_move(&mut mgr);
    assert_dynamic_text_reveal_and_revision(&mut mgr);
}

fn assert_divided_2d_sheet_and_anim(mgr: &mut PictureManager) {
    // 1. 2D 3x2 divided sheet selecting cell 5 (row=1, col=1) + 290 anim with non-zero args[6]
    let sheet = [0, 1, 0, 3, 2, 5, 200, 10, 20, 150, 0];
    mgr.execute(150, &sheet, &sheet, "sheet.png", |_| Ok([90, 40]))
        .unwrap();
    assert_eq!(mgr.picture_dimensions(1), Some([30, 20]));
    assert_eq!(mgr.picture_scaled_dimensions(1), Some([45, 30]));
    assert_eq!(mgr.picture_opacity(1), Some(200));
    assert_eq!(mgr.picture_scale(1), Some([150, 150]));
    assert_eq!(mgr.picture_pattern_cell(1), Some(5));
    assert_eq!(mgr.picture_text_finished(1), -1);
    assert_eq!(mgr.picture_text_finished(999), -1);
    let s0 = mgr.emit_render_scene(vec![]).unwrap();
    assert!((s0.quads[0].uv.u_min - 1.0 / 3.0).abs() < 1e-6);
    assert!((s0.quads[0].uv.v_min - 0.5).abs() < 1e-6);
    assert!((s0.quads[0].uv.v_max - 1.0).abs() < 1e-6);

    // 290 pattern anim across 2D cells 1..=6 with non-zero args[6]=1 (loop count / repeat arg)
    let anim_2d = [0x90, 1, 1, 1, 1, 6, 1, 0];
    mgr.execute(290, &anim_2d, &anim_2d, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_pattern_cell(1), Some(1));
    for _ in 0..3 {
        mgr.tick(1).unwrap();
    }
    assert_eq!(mgr.picture_pattern_cell(1), Some(4)); // row=1, col=0
}

fn assert_procedural_shapes_and_nine_slice(mgr: &mut PictureManager) {
    // 2. Procedural shapes (<SQUARE>, <SQUARE><FRAME>, <CIRCLE>, <TRI-UP>, <LINE>) + negative ID
    let shape_sq = [0x30, -5, 0, 40, 20, 1, 255, 10, 10, 100, 0];
    mgr.execute(150, &shape_sq, &shape_sq, "<SQUARE> ", |_| unreachable!())
        .unwrap();
    let shape_frame = [0x30, 2, 0, 40, 20, 1, 255, 50, 10, 100, 0];
    mgr.execute(
        150,
        &shape_frame,
        &shape_frame,
        "<SQUARE><FRAME>",
        |_| unreachable!(),
    )
    .unwrap();
    let shape_tri = [0x30, 3, 0, 30, 30, 1, 255, 100, 10, 100, 0];
    mgr.execute(150, &shape_tri, &shape_tri, "<TRI-UP>", |_| unreachable!())
        .unwrap();
    let shape_circle = [0x30, 4, 0, 24, 24, 1, 255, 140, 10, 100, 0];
    mgr.execute(
        150,
        &shape_circle,
        &shape_circle,
        "<CIRCLE>",
        |_| unreachable!(),
    )
    .unwrap();
    let shape_line = [0x30, 5, 0, 30, 10, 1, 255, 180, 10, 100, 0];
    mgr.execute(150, &shape_line, &shape_line, "<LINE>", |_| unreachable!())
        .unwrap();
    assert!(mgr.picture_exists(-5));
    let s1 = mgr.emit_render_scene(vec![]).unwrap();
    assert!(
        s1.quads
            .iter()
            .any(|q| matches!(q.texture, TextureRef::SolidWhite))
    );
    assert!(
        s1.quads
            .iter()
            .any(|q| matches!(q.geometry, QuadGeometry::FreeCorners(_)))
    );

    // 3. Variant 4 (windowString) 9-slice window
    let win4 = [0x40, 6, 0, 24, 24, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &win4, &win4, "win.png", |_| Ok([9, 9]))
        .unwrap();
    assert_eq!(mgr.picture_dimensions(6), Some([24, 24]));
}

fn assert_free_deform_and_sentinel_move(mgr: &mut PictureManager) {
    // 4. 25-arg free 4-corner deform (0x0400_0000) + raw[12] RGB tint gating & -1_000_000 sentinel
    // WOLF order: TL=(10,20), TR=(110,25), BL=(15,90), BR=(120,95)
    // Expected QuadGeometry::FreeCorners clockwise: [TL, TR, BR, BL]
    let mut free_args = [0i32; 25];
    free_args[0] = 0x0400_0000;
    free_args[1] = 7;
    free_args[3] = 1;
    free_args[4] = 1;
    free_args[5] = 1;
    free_args[6] = 255;
    free_args[7] = 10;
    free_args[8] = 20;
    free_args[9] = 100;
    free_args[12] = 0x0100_0000; // RGB tint bit 0x0200_0000 NOT set -> args[15..=17]=0 ignored!
    free_args[19] = 110;
    free_args[20] = 25;
    free_args[21] = 15;
    free_args[22] = 90;
    free_args[23] = 120;
    free_args[24] = 95;
    mgr.execute(150, &free_args, &free_args, "quad.png", |_| Ok([64, 64]))
        .unwrap();
    let s2 = mgr.emit_render_scene(vec![]).unwrap();
    let free_quad = s2
        .quads
        .iter()
        .find(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "quad.png"))
        .unwrap();
    assert_eq!(free_quad.rgb_tint, [0, 0, 0]);
    assert_eq!(
        free_quad.geometry,
        QuadGeometry::FreeCorners([[10.0, 20.0], [110.0, 25.0], [120.0, 95.0], [15.0, 90.0],])
    );

    // Preserve sentinel -1_000_000 on move keeps existing opacity & rotation
    let mut mv = [0i32; 18];
    mv[0] = 1; // op = move
    mv[1] = 1; // pic 1 (opacity 200)
    mv[2] = 4; // duration 4
    mv[6] = -1_000_000;
    mv[7] = 40;
    mv[8] = 50;
    mv[9] = -1_000_000;
    mv[10] = -1_000_000; // rotation preserved
    mv[12] = 0x0200_0000;
    mv[15] = -1_000_000;
    mv[16] = -1_000_000;
    mv[17] = -1_000_000;
    mgr.execute(150, &mv, &mv, "", |_| unreachable!()).unwrap();
    assert_eq!(mgr.picture_remaining_ticks(1), Some(4));
    mgr.tick(4).unwrap();
    assert_eq!(mgr.picture_opacity(1), Some(200));
}

fn assert_dynamic_text_reveal_and_revision(mgr: &mut PictureManager) {
    use crate::host::FixedTextMetrics;
    use crate::rich_text::{LayoutOptions, layout_rich_text_lenient};

    // 5. Variant 2 dynamic text picture emits DynamicTextOverlay into RenderScene
    let mut metrics = FixedTextMetrics::default();
    let layout = layout_rich_text_lenient(
        r"\c[2]\EHello",
        LayoutOptions {
            default_font_size: 16,
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let mut reveal = TextReveal::from_layout(&layout, 30);
    reveal.tick(2); // "He"
    let txt_args = [0x20, 8, 0, 1, 1, 1, 255, 32, 48, 100, 0];
    mgr.execute_text(&txt_args, &txt_args, r"\c[2]\EHello", reveal)
        .unwrap();
    assert_eq!(mgr.picture_text_finished(8), 0);
    let s3 = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(s3.text_overlays.len(), 1);
    assert_eq!(s3.text_overlays[0].picture_id, 8);
    assert_eq!(s3.text_overlays[0].text, "He");
    for _ in 0..6 {
        mgr.tick(1).unwrap();
    }
    assert_eq!(mgr.picture_text_finished(8), 1);
    let s4 = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(s4.text_overlays[0].text, "Hello");
    let first_rev = match &s4
        .quads
        .iter()
        .find(|q| matches!(q.texture, TextureRef::DynamicText { picture_id: 8, .. }))
        .unwrap()
        .texture
    {
        TextureRef::DynamicText { revision, .. } => *revision,
        _ => unreachable!(),
    };

    // Delete picture 8 and recreate a new DynamicText at the SAME picture_id 8:
    // revision must be strictly greater than first_rev (no stale renderer cache collision!).
    let del8 = [2, 8, 0];
    mgr.execute(150, &del8, &del8, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.picture_exists(8));
    let layout2 = layout_rich_text_lenient(
        "World",
        LayoutOptions {
            default_font_size: 16,
            progressive: true,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let mut reveal2 = TextReveal::from_layout(&layout2, 30);
    reveal2.reveal_all();
    mgr.execute_text(&txt_args, &txt_args, "World", reveal2)
        .unwrap();
    let s5 = mgr.emit_render_scene(vec![]).unwrap();
    let recreated_rev = match &s5
        .quads
        .iter()
        .find(|q| matches!(q.texture, TextureRef::DynamicText { picture_id: 8, .. }))
        .unwrap()
        .texture
    {
        TextureRef::DynamicText { revision, .. } => *revision,
        _ => unreachable!(),
    };
    assert!(
        recreated_rev > first_rev,
        "recreated DynamicText revision {recreated_rev} must exceed previous {first_rev}"
    );
    assert_eq!(s5.text_overlays[0].text, "World");
}

#[test]
fn milestone3_290_extended_effects_and_styled_text_overlay() {
    use crate::host::ProportionalTextMetrics;
    use crate::render_scene::DynamicTextRunKind;
    use crate::rich_text::{LayoutOptions, layout_rich_text_lenient};

    let mut mgr = PictureManager::new(640, 480).unwrap();
    let create = [0, 10, 0, 1, 1, 1, 255, 100, 100, 100, 0];
    mgr.execute(150, &create, &create, "card.png", |_| Ok([64, 64]))
        .unwrap();

    // 290 0x60 auto-color-flash + zero reset
    let fx60 = [0x60, 100, 10, 10, 50, 50, 50];
    mgr.execute(290, &fx60, &fx60, "", |_| unreachable!())
        .unwrap();
    let fx60_reset = [0x60, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx60_reset, &fx60_reset, "", |_| unreachable!())
        .unwrap();

    // 290 0x0D0 additive rotation effect (IDA `0x98B5F0`: separate additive rotation tween;
    // `0x100` is Move Picture ID, NOT auto-rotate!)
    let fx0d0 = [0x0D0, 2, 10, 10, 30, 0, 0];
    mgr.execute(290, &fx0d0, &fx0d0, "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(mgr.picture_rotation(10), Some(30));

    // 290 0x160 HSB grayscale + lightness dimming (-255, -100) + 0x170 blur + 0x180 invert + 0x1A0 Level + 0x1B0 conversion reset
    let fx160 = [0x160, 0, 10, 10, 240, -255, -100]; // unwrapped absolute H=240
    mgr.execute(290, &fx160, &fx160, "", |_| unreachable!())
        .unwrap();
    let fx170 = [0x170, 0, 10, 10, 5, 0, 0];
    mgr.execute(290, &fx170, &fx170, "", |_| unreachable!())
        .unwrap();
    let fx180 = [0x180, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx180, &fx180, "", |_| unreachable!())
        .unwrap();
    // IDA `0x98C0B0`: 0x1A0 Level uses `[Min=args[4], Max=args[5], AfterMin=args[6], AfterMax=args[1]]`
    let fx1a0 = [0x1a0, 200, 10, 10, 10, 220, 20];
    mgr.execute(290, &fx1a0, &fx1a0, "", |_| unreachable!())
        .unwrap();
    let filtered = mgr.emit_render_scene(vec![]).unwrap();
    let qf = filtered.quad_filter(&filtered.quads[0]).unwrap();
    assert_eq!(qf.hsb, [240.0, -255.0, -100.0]);
    assert_eq!(qf.blur_radius, 5);
    assert!(filtered.quad_invert(&filtered.quads[0]));
    assert_eq!(
        filtered.quad_level(&filtered.quads[0]),
        Some([10, 220, 20, 200])
    );
    assert_eq!(
        filtered.quad_conversion_ops(&filtered.quads[0]).as_ref(),
        &[
            ConversionFilterOp::HsbAbsolute {
                hue_deg: 240,
                sat_delta: -255,
                bright_delta: -100,
            },
            ConversionFilterOp::GaussianBlur { radius: 5 },
            ConversionFilterOp::Invert,
            ConversionFilterOp::Level {
                min: 10,
                max: 220,
                after_min: 20,
                after_max: 200,
            },
        ]
    );

    // 0x1B0 resets ONLY conversion filters (HSB, blur, invert, level) and preserves 0x0D0 rotation effect!
    let fx1b0 = [0x1b0, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx1b0, &fx1b0, "", |_| unreachable!())
        .unwrap();
    let restored = mgr.emit_render_scene(vec![]).unwrap();
    assert!(restored.quad_filter(&restored.quads[0]).is_none());
    assert!(!restored.quad_invert(&restored.quads[0]));
    assert!(restored.quad_level(&restored.quads[0]).is_none());
    assert!(restored.quad_conversion_ops(&restored.quads[0]).is_empty());
    assert_eq!(mgr.picture_rotation(10), Some(30));

    // 0x190 stops ALL non-conversion picture effects (resetting 0x0D0 rotation effect to 0)
    let fx190 = [0x190, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx190, &fx190, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_rotation(10), Some(0));

    // Styled DynamicText picture carries structured runs & padded canvas matching DrawQuad
    let mut metrics = ProportionalTextMetrics;
    let palette = [[255, 255, 255], [255, 50, 50]];
    let layout = layout_rich_text_lenient(
        r"\c[1]\E\f[24]ver1.59",
        LayoutOptions {
            default_font_size: 18,
            progressive: false,
            ..Default::default()
        },
        &mut metrics,
    )
    .unwrap();
    let mut reveal = TextReveal::from_layout_styled(&layout, 1_000_000, &palette, 0);
    reveal.reveal_all();
    let txt_args = [0x20, 20, 0, 1, 1, 1, 255, 400, 400, 100, 0];
    mgr.execute_text(&txt_args, &txt_args, r"\c[1]\E\f[24]ver1.59", reveal)
        .unwrap();
    let sc = mgr.emit_render_scene(vec![]).unwrap();
    let ov = sc
        .text_overlays
        .iter()
        .find(|o| o.picture_id == 20)
        .unwrap();
    assert_eq!(ov.text, "ver1.59");
    assert_eq!(ov.font_size, 24);
    assert!(ov.canvas_size[0] >= layout.width + 4);
    assert!(ov.canvas_size[1] >= layout.height + 4);
    assert_eq!(ov.rect[2] as u32, ov.canvas_size[0]);
    assert_eq!(ov.rect[3] as u32, ov.canvas_size[1]);
    assert_eq!(ov.runs.len(), 1);
    assert!(matches!(
        &ov.runs[0].kind,
        DynamicTextRunKind::Text {
            text,
            font_size: 24,
            color_rgb: [255, 50, 50],
            outline_width: 1,
            ..
        } if text == "ver1.59"
    ));
}

#[test]
fn oversized_square_shape_uses_solid_white_without_bitmap_pixel_budget_error() {
    let mut mgr = PictureManager::new(1280, 720).unwrap();
    // `flags = 0x30` (variant 3: generated window / shape), `10_000 x 10_000` = 100M pixels (> 16M)
    let args = [0x30, 1, 0, 10_000, 10_000, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &args, &args, "<SQUARE>", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_dimensions(1), Some([10_000, 10_000]));
    let scene = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene.quads.len(), 1);
    assert_eq!(scene.quads[0].texture, TextureRef::SolidWhite);
    assert!(matches!(
        scene.quads[0].geometry,
        QuadGeometry::Rect { width, height, .. }
            if (width - 10_000.0).abs() < 0.01 && (height - 10_000.0).abs() < 0.01
    ));

    // Animated opening 9-slice window smaller than `2 * corner` collapses to 4 corner quads
    // cleanly without negative widths or panics.
    let win_args = [0x30, 2, 0, 12, 10, 1, 255, 50, 60, 100, 0];
    mgr.execute(150, &win_args, &win_args, "Window.png", |_| Ok([48, 48]))
        .unwrap();
    let sc2 = mgr.emit_render_scene(vec![]).unwrap();
    let win_quads: Vec<_> = sc2
        .quads
        .iter()
        .filter(|q| q.texture == TextureRef::ImagePath("Window.png".into()))
        .collect();
    assert_eq!(win_quads.len(), 4);
    assert!(win_quads.iter().all(|q| matches!(
        q.geometry,
        QuadGeometry::Rect { width, height, .. } if width > 0.0 && height > 0.0
    )));

    // 290 Character effects (`0x321`/`0x331`/`0x51`), Map effects (`0x102`/`0xa2`),
    // and extended screen mask modes (`0x73`/`0x83`) accepted cleanly.
    for args in [
        [0x321, 0, -2, 0, 0, 0, 0],
        [0x331, 0, -2, 0, 1, 0, 0],
        [0x51, 0, -2, 0, 16, 0, 0],
        [0x102, 0, 0, 0, -50, 20, -50],
        [0xa2, 0, 0, 0, 0, 0, 0],
        [0x73, 0, 10, 10, 0, 0, 0],
        [0x83, 0, 0, 9999, 0, 0, 0],
    ] {
        mgr.execute(290, &args, &args, "CharaChip/aki.png", |_| unreachable!())
            .unwrap();
    }

    // 150 Move (`operation == 1`) on absent or already-deleted/tombstoned picture is a safe no-op
    let create_p1 = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    let delete_p1 = [2, 1, 0];
    let move_p1 = [1, 1, 10, 0, 0, 1, 128, 10, 20, 100, 0];
    let move_absent = [1, 999, 10, 0, 0, 1, 128, 10, 20, 100, 0];
    mgr.execute(150, &create_p1, &create_p1, "p.png", |_| Ok([16, 16]))
        .unwrap();
    mgr.execute(150, &delete_p1, &delete_p1, "", |_| unreachable!())
        .unwrap();
    // Before `tick()` collects tombstone, `entry.deleted()` is true — move must be a clean no-op!
    assert_eq!(
        mgr.execute(150, &move_p1, &move_p1, "", |_| unreachable!())
            .unwrap(),
        MediaOutcome::Applied
    );
    assert_eq!(
        mgr.execute(150, &move_absent, &move_absent, "", |_| unreachable!())
            .unwrap(),
        MediaOutcome::Applied
    );

    // Picture pointer hit-test (`124 0x4000` selector 8): centered anchor & transparent hitbox
    let create_hitbox = [0x1000, 50, 0, 1, 1, 1, 0, 100, 200, 100, 0]; // center anchor, opacity 0!
    mgr.execute(150, &create_hitbox, &create_hitbox, "btn.png", |_| {
        Ok([40, 20])
    })
    .unwrap();
    assert!(mgr.picture_contains_point(50, [100.0, 200.0]));
    assert!(mgr.picture_contains_point(50, [81.0, 191.0]));
    assert!(!mgr.picture_contains_point(50, [79.0, 200.0]));
    assert!(!mgr.picture_contains_point(79, [100.0, 200.0]));

    // 150 out-of-range opacity/scale/rotation clamp cleanly instead of aborting VM (Drago Noka)
    let clamped = [0, 51, 0, 1, 1, 1, 310, 10, 20, 2500, 72_900];
    mgr.execute(150, &clamped, &clamped, "zoom.png", |_| Ok([64, 64]))
        .unwrap();
    assert_eq!(mgr.picture_opacity(51), Some(255));
    assert_eq!(mgr.picture_scale(51), Some([2500, 2500]));
    assert_eq!(mgr.picture_rotation(51), Some(900));
    let neg_op = [
        1, 51, 0, 0, 0, 1, -40, -1_000_000, -1_000_000, -1_000_000, -1_000_000,
    ];
    mgr.execute(150, &neg_op, &neg_op, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.picture_opacity(51), Some(0));
    assert_eq!(mgr.picture_scale(51), Some([2500, 2500])); // sentinel preserved!
    assert_eq!(mgr.picture_rotation(51), Some(900)); // sentinel preserved!
}

#[test]
fn cat0_and_cat2_290_full_coverage_hsb_blur_reset_and_map_zoom_zero() {
    let mut mgr = PictureManager::new(640, 480).unwrap();
    assert_cat0_picture_filters_and_resets(&mut mgr);
    assert_cat2_map_zoom_zero_and_tweens(&mut mgr);
    assert_cat2_map_screen_hsb_blur_and_reset(&mut mgr);
    assert_pic_hlock_legacy_serde_and_screen_mask(&mut mgr);
}

fn assert_cat0_picture_filters_and_resets(mgr: &mut PictureManager) {
    // Divided 3x2 sheet picture 10
    let create = [0, 10, 0, 3, 2, 1, 255, 100, 100, 100, 0];
    mgr.execute(150, &create, &create, "sheet.png", |_| Ok([96, 64]))
        .unwrap();

    // Start pattern loop (0x90), swing (0x30), additive rotation (0x0D0 over 4 ticks), offset (0x20),
    // scale (0xc0), opacity (0xe0), and instant conversion filters: HSB (0x160), blur (0x170), Level (0x1a0).
    // IDA `sub_98C0B0`: `0x150`/`0x160`/`0x170`/`0x180`/`0x1A0`/`0x1B0` are instant (`dur` ignored).
    for args in [
        [0x90, 1, 10, 10, 1, 6, 0],
        [0x30, 2, 10, 10, 8, 0, 10],
        [0xd0, 4, 10, 10, 40, 0, 0],
        [0x20, 0, 10, 10, 12, -4, 0],
        [0xc0, 0, 10, 10, 150, 150, 0],
        [0xe0, 0, 10, 10, -20, 0, 0],
        [0x160, 4, 10, 10, 210, -255, -100],
        [0x170, 0, 10, 10, 25, 0, 0],      // clamps to 16
        [0x1a0, 200, 10, 10, 16, 240, 32], // Level: [Min=16, Max=240, AfterMin=32, AfterMax=200]
    ] {
        mgr.execute(290, &args, &args, "", |_| unreachable!())
            .unwrap();
    }
    // Conversion filters are instant (visible before ticking); 0x0D0 tweens over 4 ticks:
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    let mid = mgr.emit_render_scene(vec![]).unwrap();
    let qf_mid = mid.quad_filter(&mid.quads[0]).unwrap();
    assert_eq!(qf_mid.hsb, [210.0, -255.0, -100.0]);
    assert_eq!(qf_mid.blur_radius, 16);
    assert_eq!(mid.quad_level(&mid.quads[0]), Some([16, 240, 32, 200]));
    assert_eq!(mgr.picture_rotation(10), Some(20));

    // Finish 0x0D0 rotation tween
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(mgr.picture_rotation(10), Some(40));
    assert!(mgr.picture_pattern_cell(10).unwrap() > 1);

    // 0x1b0 clears ONLY conversion filters (hsb, blur, level), keeping pattern anim/swing/0x0D0!
    let cell_before = mgr.picture_pattern_cell(10).unwrap();
    let fx1b0 = [0x1b0, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx1b0, &fx1b0, "", |_| unreachable!())
        .unwrap();
    let after_1b0 = mgr.emit_render_scene(vec![]).unwrap();
    assert!(after_1b0.quad_filter(&after_1b0.quads[0]).is_none());
    assert!(after_1b0.quad_level(&after_1b0.quads[0]).is_none());
    mgr.tick(1).unwrap();
    assert_ne!(mgr.picture_pattern_cell(10).unwrap(), cell_before);
    assert_eq!(mgr.picture_rotation(10), Some(40));

    // 0x190 stops ALL non-conversion picture effects (pattern anim, swing, offset, scale, opacity, 0x0D0)
    let fx190 = [0x190, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx190, &fx190, "", |_| unreachable!())
        .unwrap();
    let cell_stopped = mgr.picture_pattern_cell(10).unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(mgr.picture_pattern_cell(10).unwrap(), cell_stopped);
    assert_eq!(mgr.picture_rotation(10), Some(0));
    assert_eq!(mgr.picture_effect_position(10).unwrap(), Some([100, 100]));
    assert_eq!(mgr.picture_opacity(10), Some(255));
}

fn assert_cat2_map_zoom_zero_and_tweens(mgr: &mut PictureManager) {
    // Cat 2 Map 0x02 zoom == 0 shrinks map cleanly to 0% (no rewrite to 100%);
    // same-tick `0` followed by `100` (`CE#89[293..294]`) resets cleanly to neutral (`None`).
    let zoom_in = [0x02, 0, 0, 0, 320, 240, 200];
    mgr.execute(290, &zoom_in, &zoom_in, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![]).unwrap().scene_zoom,
        Some(SceneZoom {
            center: [320.0, 240.0],
            scale_percent: 200.0
        })
    );
    let zoom_zero = [0x02, 0, 0, 0, 320, 240, 0];
    mgr.execute(290, &zoom_zero, &zoom_zero, "", |_| unreachable!())
        .unwrap();
    assert_eq!(
        mgr.emit_render_scene(vec![]).unwrap().scene_zoom,
        Some(SceneZoom {
            center: [320.0, 240.0],
            scale_percent: 0.0
        })
    );
    let zoom_reset = [0x02, 0, 0, 0, 320, 240, 100];
    mgr.execute(290, &zoom_reset, &zoom_reset, "", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr.emit_render_scene(vec![]).unwrap().scene_zoom, None);

    // Tweened `100% -> 0%` shrink (`Drago Noka` `CE#405[280]`) and `0% -> 100%` grow (`CE#405[422..423]`)
    let shrink = [0x02, 4, 0, 0, 640, 360, 0];
    mgr.execute(290, &shrink, &shrink, "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    let mid_zoom = mgr.emit_render_scene(vec![]).unwrap().scene_zoom.unwrap();
    assert!((mid_zoom.scale_percent - 50.0).abs() < 0.01);
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    let end_zoom = mgr.emit_render_scene(vec![]).unwrap().scene_zoom.unwrap();
    assert_eq!(end_zoom.scale_percent, 0.0);
    let grow = [0x02, 4, 0, 0, 640, 360, 100];
    mgr.execute(290, &grow, &grow, "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    let grow_mid = mgr.emit_render_scene(vec![]).unwrap().scene_zoom.unwrap();
    assert!((grow_mid.scale_percent - 50.0).abs() < 0.01);
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    assert_eq!(mgr.emit_render_scene(vec![]).unwrap().scene_zoom, None);
}

fn assert_cat2_map_screen_hsb_blur_and_reset(mgr: &mut PictureManager) {
    // Cat 2 Map 0xB2 (map relative HSB), 0xC2 (map hue-lock), 0xD2 (map blur),
    // 0x102 (screen relative HSB), 0x112 (screen hue-lock), 0x122 (screen blur), and 0xA2 (instant reset)
    let map_hsb = [0xB2, 0, 0, 0, -50, 20, -50];
    mgr.execute(290, &map_hsb, &map_hsb, "", |_| unreachable!())
        .unwrap();
    let map_blur = [0xD2, 0, 0, 0, 6, 0, 0];
    mgr.execute(290, &map_blur, &map_blur, "", |_| unreachable!())
        .unwrap();
    let screen_hsb = [0x112, 4, 0, 0, 0, 50, 100];
    mgr.execute(290, &screen_hsb, &screen_hsb, "", |_| unreachable!())
        .unwrap();
    let screen_blur = [0x122, 4, 0, 0, 8, 0, 0];
    mgr.execute(290, &screen_blur, &screen_blur, "", |_| unreachable!())
        .unwrap();
    mgr.tick(1).unwrap();
    mgr.tick(1).unwrap();
    let sc_hsb = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(sc_hsb.map_hsb_filter, [-50.0, 20.0, -50.0]);
    assert!(!sc_hsb.map_hsb_hue_lock);
    assert_eq!(sc_hsb.map_blur_radius, 6);
    assert!(sc_hsb.screen_hsb_hue_lock);
    assert!((sc_hsb.screen_hsb_filter[1] - 25.0).abs() < 1e-4);
    assert!((sc_hsb.screen_hsb_filter[2] - 50.0).abs() < 1e-4);
    assert_eq!(sc_hsb.screen_blur_radius, 4);

    // 0xC2 map HueLock at (0,0,0) stays active (colorizes map red); 0x102 screen Relative overwrites HueLock!
    let map_hlock_zero = [0xC2, 0, 0, 0, 0, 0, 0];
    mgr.execute(
        290,
        &map_hlock_zero,
        &map_hlock_zero,
        "",
        |_| unreachable!(),
    )
    .unwrap();
    let screen_rel_zero = [0x102, 0, 0, 0, 0, 0, 0];
    mgr.execute(
        290,
        &screen_rel_zero,
        &screen_rel_zero,
        "",
        |_| unreachable!(),
    )
    .unwrap();
    let sc_modes = mgr.emit_render_scene(vec![]).unwrap();
    assert!(sc_modes.has_map_hsb_filter() && sc_modes.map_hsb_hue_lock);
    assert!(!sc_modes.has_screen_hsb_filter() && !sc_modes.screen_hsb_hue_lock);

    // 0xA2 ignores duration and instantly resets ALL map & screen HSB + blur!
    let reset_a2 = [0xA2, 30, 0, 0, 0, 0, 0];
    mgr.execute(290, &reset_a2, &reset_a2, "", |_| unreachable!())
        .unwrap();
    let sc_reset = mgr.emit_render_scene(vec![]).unwrap();
    assert_eq!(sc_reset.map_hsb_filter, [0.0, 0.0, 0.0]);
    assert!(!sc_reset.map_hsb_hue_lock);
    assert_eq!(sc_reset.map_blur_radius, 0);
    assert_eq!(sc_reset.screen_hsb_filter, [0.0, 0.0, 0.0]);
    assert!(!sc_reset.screen_hsb_hue_lock);
    assert_eq!(sc_reset.screen_blur_radius, 0);
}

fn assert_pic_hlock_legacy_serde_and_screen_mask(mgr: &mut PictureManager) {
    // Picture 0x160 (HueType=1) at (0,0,0) is active; 0x150 (HueType=0) at (0,0,0) deactivates;
    // 0x1B0 clears HueType=1 as well.
    let pic_hlock = [0x160, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &pic_hlock, &pic_hlock, "", |_| unreachable!())
        .unwrap();
    let sc_pic_hl = mgr.emit_render_scene(vec![]).unwrap();
    assert!(sc_pic_hl.quad_hsb_hue_lock(&sc_pic_hl.quads[0]));
    assert!(sc_pic_hl.quad_filter(&sc_pic_hl.quads[0]).is_some());
    let fx1b0_again = [0x1b0, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &fx1b0_again, &fx1b0_again, "", |_| unreachable!())
        .unwrap();
    let sc_pic_cleared = mgr.emit_render_scene(vec![]).unwrap();
    assert!(!sc_pic_cleared.quad_hsb_hue_lock(&sc_pic_cleared.quads[0]));
    assert!(
        sc_pic_cleared
            .quad_filter(&sc_pic_cleared.quads[0])
            .is_none()
    );

    // Checkpoint compatibility (`#316`): PictureManager JSON without hue_lock / map_blur_filter / screen_blur_filter
    let mut mgr_val = serde_json::to_value(&*mgr).unwrap();
    let obj = mgr_val.as_object_mut().unwrap();
    obj.remove("map_blur_filter");
    obj.remove("screen_blur_filter");
    obj.get_mut("map_hsb_filter")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("hue_lock");
    obj.get_mut("screen_hsb_filter")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("hue_lock");
    let legacy_mgr: PictureManager = serde_json::from_value(mgr_val).unwrap();
    let legacy_sc = legacy_mgr.emit_render_scene(vec![]).unwrap();
    assert!(!legacy_sc.map_hsb_hue_lock && !legacy_sc.screen_hsb_hue_lock);
    assert_eq!(legacy_sc.map_blur_radius, 0);
    assert_eq!(legacy_sc.screen_blur_radius, 0);

    // Cat 3 ScreenMask 0x73/0x83 must NOT toggle picture.masked (only 0x13/0x23 toggle pictures)
    let mask_73 = [0x73, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &mask_73, &mask_73, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.emit_render_scene(vec![]).unwrap().quads[0].masked);
    let mask_13 = [0x13, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &mask_13, &mask_13, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads[0].masked);
    let mask_83 = [0x83, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &mask_83, &mask_83, "", |_| unreachable!())
        .unwrap();
    assert!(mgr.emit_render_scene(vec![]).unwrap().quads[0].masked); // unaffected by 0x83!
    let mask_23 = [0x23, 0, 10, 10, 0, 0, 0];
    mgr.execute(290, &mask_23, &mask_23, "", |_| unreachable!())
        .unwrap();
    assert!(!mgr.emit_render_scene(vec![]).unwrap().quads[0].masked);
}

#[test]
fn screenshot_respects_base_screen_scale_for_hd_2x_50_percent_draws() {
    // Default 1x viewport: <SCREENSHOT> at 100% covers full 640x360.
    let mut mgr1x = PictureManager::new(640, 360).unwrap();
    assert_eq!(mgr1x.base_screen_scale(), 1);
    let ss100 = [0, 100, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr1x
        .execute(150, &ss100, &ss100, "<SCREENSHOT>", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr1x.picture_dimensions(100), Some([640, 360]));
    let scene1x = mgr1x.emit_render_scene(vec![]).unwrap();
    assert_eq!(
        scene1x.quads[0].geometry,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 360.0,
        }
    );

    // HD 2x base_screen_scale (e.g. WOLF 3.17 640x360 [2倍] = 1280x720):
    // <SCREENSHOT> created at 50% covers full 640x360 logical viewport 1:1.
    let mut mgr2x = PictureManager::new(640, 360).unwrap();
    mgr2x.set_base_screen_scale(2);
    assert_eq!(mgr2x.base_screen_scale(), 2);
    let ss50 = [0, 91_000, 0, 1, 1, 1, 255, 0, 0, 50, 0];
    mgr2x
        .execute(150, &ss50, &ss50, "<SCREENSHOT>", |_| unreachable!())
        .unwrap();
    assert_eq!(mgr2x.picture_dimensions(91_000), Some([1280, 720]));
    let darken = [
        4_267_777, 91_000, 0, 0, 0, -1_000_000, -1_000_000, 0, 0, -1_000_000, -1_000_000, 0,
        33_554_432, 0, 0, 30, 30, 30,
    ];
    mgr2x
        .execute(150, &darken, &darken, "", |_| unreachable!())
        .unwrap();
    let blur = [0x170, 0, 91_000, 91_000, 5, 0, 0];
    mgr2x
        .execute(290, &blur, &blur, "", |_| unreachable!())
        .unwrap();

    let scene2x = mgr2x.emit_render_scene(vec![]).unwrap();
    assert_eq!(scene2x.quads.len(), 1);
    assert_eq!(
        scene2x.quads[0].geometry,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 360.0,
        }
    );
    assert_eq!(scene2x.quads[0].rgb_tint, [-178, -178, -178]);
    assert_eq!(
        scene2x.quad_filter(&scene2x.quads[0]).unwrap().blur_radius,
        5
    );
}
