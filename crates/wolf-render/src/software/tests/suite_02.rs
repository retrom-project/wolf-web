use super::*;

#[test]
fn wave10_map_floor_picture_layer_minus1_and_map_zoom_zero_no_dot() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "bg.png",
        SoftwareTexture::solid(6, 6, [10, 20, 180, 255]).unwrap(),
    );
    store.insert_image(
        "floor.png",
        SoftwareTexture::solid(6, 6, [80, 60, 40, 255]).unwrap(),
    );
    store.insert_image(
        "chara_pic.png",
        SoftwareTexture::solid(4, 4, [240, 50, 200, 255]).unwrap(),
    );
    store.insert_image(
        "desk.png",
        SoftwareTexture::solid(2, 2, [40, 220, 60, 255]).unwrap(),
    );

    // 1. Misao HD `prologue3.mps` 4-layer order:
    //    BackgroundPicture(-100_000) < MapTilePriority0 < MapFloorPicture(-2) < MapInterleaved (Priority-1 desk)
    let mk_quad = |layer: RenderLayer, path: &str, x: f32, y: f32, w: f32, h: f32| DrawQuad {
        layer,
        texture: TextureRef::ImagePath(path.into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    };
    let mut scene = RenderScene::new(6, 6);
    scene.quads = vec![
        mk_quad(
            RenderLayer::for_picture_id(-100_000),
            "bg.png",
            0.0,
            0.0,
            6.0,
            6.0,
        ),
        mk_quad(
            RenderLayer::MapTilePriority0,
            "floor.png",
            0.0,
            0.0,
            6.0,
            6.0,
        ),
        mk_quad(
            RenderLayer::for_picture_id(-2),
            "chara_pic.png",
            1.0,
            1.0,
            4.0,
            4.0,
        ),
        mk_quad(
            RenderLayer::MapInterleaved {
                depth_y: 32,
                sub_order: 100,
            },
            "desk.png",
            2.0,
            2.0,
            2.0,
            2.0,
        ),
    ];
    scene.sort_quads();
    for with_map_xform in [false, true] {
        if with_map_xform {
            scene.screen_shake = [0.0, 0.0];
            scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
                center: [3.0, 3.0],
                scale_percent: 100.0,
            });
        }
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        // Outer border (0,0): opaque priority-0 floor covers BackgroundPicture(-100_000)
        assert_eq!(frame.pixel(0, 0), [80, 60, 40, 255]);
        // Character region (1,1): MapFloorPicture(-2) renders ON TOP of priority-0 floor!
        assert_eq!(frame.pixel(1, 1), [240, 50, 200, 255]);
        // Desk region (2,2): Priority-1 desk renders ON TOP of MapFloorPicture(-2)!
        assert_eq!(frame.pixel(2, 2), [40, 220, 60, 255]);
    }

    // 2. Drago Noka `CE#405[280]` `scene_zoom` == 0%:
    //    Map tiles/actors vanish completely (zero stray 1px dot at zoom center!), while
    //    Layer -2 `BackgroundPicture(-100_010)` backdrop stays completely intact.
    let mut zero_scene = RenderScene::new(6, 6);
    zero_scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [3.0, 3.0],
        scale_percent: 0.0,
    });
    zero_scene.quads = vec![
        mk_quad(
            RenderLayer::for_picture_id(-100_010),
            "bg.png",
            0.0,
            0.0,
            6.0,
            6.0,
        ),
        mk_quad(
            RenderLayer::MapTilePriority0,
            "floor.png",
            0.0,
            0.0,
            6.0,
            6.0,
        ),
    ];
    zero_scene.sort_quads();
    let zero_frame = SoftwareRenderer::new()
        .render_scene(&zero_scene, &store)
        .unwrap();
    for y in 0..6 {
        for x in 0..6 {
            assert_eq!(
                zero_frame.pixel(x, y),
                [10, 20, 180, 255],
                "expected pure backdrop at ({x},{y}) with 0% map zoom (no stray center dot)"
            );
        }
    }
}

#[test]
fn issue_106_map_zoom_out_letterboxes_to_zoomed_viewport_rect() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "grass.png",
        SoftwareTexture::solid(4, 4, [50, 190, 60, 255]).unwrap(),
    );
    store.insert_image(
        "ui.png",
        SoftwareTexture::solid(2, 2, [220, 40, 40, 255]).unwrap(),
    );

    let mk_quad = |layer: RenderLayer, path: &str, x: f32, y: f32, w: f32, h: f32| DrawQuad {
        layer,
        texture: TextureRef::ImagePath(path.into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    };

    // 8x8 viewport with 50% zoom centered at (4, 4):
    // Zoomed map viewport rect is `[2..6, 2..6]`. Even if map quads extend beyond `[0..8, 0..8]`,
    // everything outside `[2..6, 2..6]` must be letterboxed to black clear_color, while UI
    // pictures outside `[2..6, 2..6]` remain unclipped (`#106`).
    for with_map_hsb in [false, true] {
        let mut scene = RenderScene::new(8, 8);
        scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
            center: [4.0, 4.0],
            scale_percent: 50.0,
        });
        if with_map_hsb {
            scene.map_hsb_filter = [0.0, 0.0, 10.0];
        }
        scene.quads = vec![
            mk_quad(
                RenderLayer::MapTilePriority0,
                "grass.png",
                -4.0,
                0.0,
                4.0,
                8.0,
            ),
            mk_quad(
                RenderLayer::MapTilePriority0,
                "grass.png",
                0.0,
                0.0,
                8.0,
                8.0,
            ),
            mk_quad(
                RenderLayer::MapTilePriority0,
                "grass.png",
                8.0,
                0.0,
                4.0,
                8.0,
            ),
            // Unzoomed UI picture in the top-left border `(0..2, 0..2)` must NOT be clipped.
            mk_quad(RenderLayer::for_picture_id(1), "ui.png", 0.0, 0.0, 2.0, 2.0),
        ];
        scene.sort_quads();
        let frame = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        // Inside zoomed viewport `[2..6, 2..6]`: green grass renders cleanly.
        assert!(
            frame.pixel(4, 4)[1] > 150 && frame.pixel(4, 4)[2] < 100,
            "inner map tile must render inside zoomed viewport (with_map_hsb={with_map_hsb}), got {:?}",
            frame.pixel(4, 4)
        );
        // Left & right & bottom letterbox borders outside `[2..6, 2..6]` stay pure black!
        assert_eq!(
            frame.pixel(0, 4),
            [0, 0, 0, 255],
            "left border must be black letterbox (with_map_hsb={with_map_hsb})"
        );
        assert_eq!(
            frame.pixel(7, 4),
            [0, 0, 0, 255],
            "right border must be black letterbox (with_map_hsb={with_map_hsb})"
        );
        assert_eq!(
            frame.pixel(4, 0),
            [0, 0, 0, 255],
            "top border must be black letterbox (with_map_hsb={with_map_hsb})"
        );
        assert_eq!(
            frame.pixel(4, 7),
            [0, 0, 0, 255],
            "bottom border must be black letterbox (with_map_hsb={with_map_hsb})"
        );
        // UI picture in top-left corner is unaffected by map zoom clipping.
        assert_eq!(frame.pixel(0, 0), [220, 40, 40, 255]);
    }
}

#[test]
fn issue24_gradient_texture_rasterizes_as_bounded_1d_strip_without_oom() {
    let huge = GradientSpec::parse("<GRADX-900-009>", 50_000, 480).unwrap();
    let tex = SoftwareTexture::from_gradient(&huge).unwrap();
    assert_eq!(tex.width, 4096);
    assert_eq!(tex.height, 1);
    assert_eq!(tex.rgba[0..4], [255, 0, 0, 255]);
    assert!(tex.rgba[tex.rgba.len() - 4] <= 2 && tex.rgba[tex.rgba.len() - 2] >= 253);

    let vert = GradientSpec::parse("<GRADY-090-990>", 640, 120).unwrap();
    let vtex = SoftwareTexture::from_gradient(&vert).unwrap();
    assert_eq!(vtex.width, 1);
    assert_eq!(vtex.height, 120);
    assert_eq!(vtex.rgba[0..4], [0, 255, 0, 255]);
    let end_rgb = vert.sample_rgb(0, 119);
    assert_eq!(
        vtex.rgba[vtex.rgba.len() - 4..],
        [end_rgb[0], end_rgb[1], end_rgb[2], 255]
    );

    let empty = GradientSpec::parse("<GRADX-999-000>", 0, 32).unwrap();
    let etex = SoftwareTexture::from_gradient(&empty).unwrap();
    assert_eq!((etex.width, etex.height), (1, 1));
    assert_eq!(etex.rgba, vec![0, 0, 0, 0]);
}

#[test]
fn phase2_level_and_invert_filters_preserve_alpha_and_compose_with_hsb_blur() {
    use crate::filter::{
        apply_invert_rgb_f32, apply_invert_rgba_slice, apply_level_rgb_f32, apply_level_rgba_slice,
    };

    // 1. Unit math: Level correction `clamp(after_min + (after_max - after_min) * clamp((in - min) / max(max - min, 1e-6), 0, 1), 0, 1)`
    let neutral = apply_level_rgb_f32([0.25, 0.5, 0.75], [0, 255, 0, 255]);
    assert!((neutral[0] - 0.25).abs() < 1e-5);
    assert!((neutral[1] - 0.5).abs() < 1e-5);
    assert!((neutral[2] - 0.75).abs() < 1e-5);

    let stretched = apply_level_rgb_f32([0.2, 0.5, 0.8], [51, 204, 0, 255]);
    assert!(stretched[0] < 1e-4, "below min clamps to after_min=0");
    assert!((stretched[1] - 0.5).abs() < 1e-3, "midpoint stays 0.5");
    assert!(
        (stretched[2] - 1.0).abs() < 1e-4,
        "above max clamps to after_max=1"
    );

    let inverted_lvl = apply_level_rgb_f32([0.0, 0.5, 1.0], [0, 255, 255, 0]);
    assert!((inverted_lvl[0] - 1.0).abs() < 1e-5);
    assert!((inverted_lvl[1] - 0.5).abs() < 1e-5);
    assert!(inverted_lvl[2].abs() < 1e-5);

    // 2. Unit math: Color invert preserves alpha and is involutive.
    let inv = apply_invert_rgb_f32([0.2, 0.5, 0.9]);
    assert!((inv[0] - 0.8).abs() < 1e-5);
    assert!((inv[1] - 0.5).abs() < 1e-5);
    assert!((inv[2] - 0.1).abs() < 1e-5);
    let mut rgba = vec![50, 100, 200, 128, 10, 20, 30, 0];
    apply_invert_rgba_slice(&mut rgba);
    assert_eq!(rgba, vec![205, 155, 55, 128, 10, 20, 30, 0]);
    apply_invert_rgba_slice(&mut rgba);
    assert_eq!(rgba, vec![50, 100, 200, 128, 10, 20, 30, 0]);

    let mut lvl_rgba = vec![51, 128, 204, 200, 100, 100, 100, 0];
    apply_level_rgba_slice(&mut lvl_rgba, [51, 204, 0, 255]);
    assert_eq!(lvl_rgba[0], 0);
    assert!((i16::from(lvl_rgba[1]) - 128).abs() <= 2);
    assert_eq!(lvl_rgba[2], 255);
    assert_eq!(lvl_rgba[3], 200, "alpha must be preserved by level filter");
    assert_eq!(
        &lvl_rgba[4..8],
        &[100, 100, 100, 0],
        "alpha=0 pixels skipped"
    );

    // 3. End-to-end SoftwareRenderer: level + invert + blur compose in HSB -> Level -> Invert -> Blur order.
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "pic.png",
        SoftwareTexture::solid(4, 4, [51, 128, 204, 255]).unwrap(),
    );
    let mk_quad = |id: i32, x: f32| DrawQuad {
        layer: RenderLayer::UiPicture(id),
        texture: TextureRef::ImagePath("pic.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    };
    let mut scene = RenderScene::new(12, 4);
    scene.quads = vec![mk_quad(1, 0.0), mk_quad(2, 4.0), mk_quad(3, 8.0)];
    // Pic 1: invert only -> [204, 127, 51, 255]
    scene.picture_invert.insert(1);
    // Pic 2: level [51, 204, 0, 255] -> [0, ~128, 255, 255]
    scene.picture_level.insert(2, [51, 204, 0, 255]);
    // Pic 3: level [51, 204, 0, 255] THEN invert -> [255, ~127, 0, 255] (+ blur 2 on solid stays identical)
    scene.picture_level.insert(3, [51, 204, 0, 255]);
    scene.picture_invert.insert(3);
    scene.picture_filters.insert(
        3,
        wolf_core::render_scene::QuadFilter {
            hsb: [0.0, 0.0, 0.0],
            blur_radius: 2,
        },
    );
    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!(frame.pixel(1, 1), [204, 127, 51, 255]);
    assert_eq!(frame.pixel(5, 1)[0], 0);
    assert!((i16::from(frame.pixel(5, 1)[1]) - 128).abs() <= 2);
    assert_eq!(frame.pixel(5, 1)[2], 255);
    assert_eq!(frame.pixel(5, 1)[3], 255);
    assert_eq!(frame.pixel(9, 1)[0], 255);
    assert!((i16::from(frame.pixel(9, 1)[1]) - 127).abs() <= 2);
    assert_eq!(frame.pixel(9, 1)[2], 0);
    assert_eq!(frame.pixel(9, 1)[3], 255);
}

#[test]
fn phase2_map_capture_and_dynamic_rgba_upload_and_eviction() {
    use wolf_core::render_scene::DynamicRgbaImage;

    let mut store = SoftwareTextureStore::new();
    let map_tex = SoftwareTexture::solid(4, 4, [30, 140, 220, 255]).unwrap();
    store.insert_map_capture(9, map_tex);
    assert!(
        store
            .resolve(&TextureRef::MapCapture { capture_id: 9 })
            .is_ok()
    );

    let mut scene = RenderScene::new(8, 4);
    scene.dynamic_images.insert(
        101,
        DynamicRgbaImage {
            width: 2,
            height: 2,
            rgba: [[240u8, 80, 20, 255]; 4].into_iter().flatten().collect(),
        },
    );
    scene.dynamic_images.insert(
        102,
        DynamicRgbaImage {
            width: 1,
            height: 1,
            rgba: vec![10, 250, 90, 255],
        },
    );
    store.sync_dynamic_images(&scene.dynamic_images).unwrap();
    assert!(
        store
            .resolve(&TextureRef::DynamicRgba { image_id: 101 })
            .is_ok()
    );
    assert!(
        store
            .resolve(&TextureRef::DynamicRgba { image_id: 102 })
            .is_ok()
    );

    scene.quads = vec![
        DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::MapCapture { capture_id: 9 },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        },
        DrawQuad {
            layer: RenderLayer::UiPicture(2),
            texture: TextureRef::DynamicRgba { image_id: 101 },
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 4.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        },
    ];
    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!(frame.pixel(1, 1), [30, 140, 220, 255]);
    assert_eq!(frame.pixel(5, 1), [240, 80, 20, 255]);

    // Evict stale ID 102 when no longer present in `scene.dynamic_images`.
    scene.dynamic_images.remove(&102);
    store.sync_dynamic_images(&scene.dynamic_images).unwrap();
    assert!(
        store
            .resolve(&TextureRef::DynamicRgba { image_id: 101 })
            .is_ok()
    );
    assert!(
        store
            .resolve(&TextureRef::DynamicRgba { image_id: 102 })
            .is_err()
    );
}

#[test]
fn phase2_smooth_scaling_and_map_smooth_zoom_bilinear_vs_nearest() {
    let mut store = SoftwareTextureStore::new();
    // 2x1 checkerboard: left pixel black, right pixel white.
    let checker = SoftwareTexture::new(2, 1, vec![0, 0, 0, 255, 255, 255, 255, 255]).unwrap();
    store.insert_image("checker.png", checker);

    // 1. Picture quad upscaled 4x: `smooth_scaling = false` is crisp nearest, `true` produces smooth gray ramp.
    let mut pic_scene = RenderScene::new(8, 2);
    pic_scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ImagePath("checker.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let crisp = SoftwareRenderer::new()
        .render_scene(&pic_scene, &store)
        .unwrap();
    assert!(
        (0..8).all(|x| matches!(crisp.pixel(x, 0)[0], 0 | 255)),
        "default smooth_scaling=false must stay crisp nearest"
    );

    pic_scene.smooth_scaling = true;
    let smooth = SoftwareRenderer::new()
        .render_scene(&pic_scene, &store)
        .unwrap();
    assert!(
        (0..8).any(|x| {
            let r = smooth.pixel(x, 0)[0];
            r > 0 && r < 255
        }),
        "smooth_scaling=true must bilinearly interpolate upscaled picture pixels"
    );

    // 2. Map quad under 200% `scene_zoom`: `map_smooth_zoom = true` interpolates only while zoomed.
    let mut map_scene = RenderScene::new(8, 2);
    map_scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [2.0, 1.0],
        scale_percent: 200.0,
    });
    map_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("checker.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let map_crisp = SoftwareRenderer::new()
        .render_scene(&map_scene, &store)
        .unwrap();
    assert!(
        (0..8).all(|x| matches!(map_crisp.pixel(x, 0)[0], 0 | 255)),
        "map_smooth_zoom=false must keep zoomed map tiles crisp nearest"
    );
    map_scene.map_smooth_zoom = true;
    let map_smooth = SoftwareRenderer::new()
        .render_scene(&map_scene, &store)
        .unwrap();
    assert!(
        (0..8).any(|x| {
            let r = map_smooth.pixel(x, 0)[0];
            r > 0 && r < 255
        }),
        "map_smooth_zoom=true with active zoom must bilinearly interpolate zoomed map tiles"
    );
    // Without zoom (100%), even `map_smooth_zoom = true` remains crisp nearest.
    map_scene.scene_zoom = None;
    let map_unzoomed = SoftwareRenderer::new()
        .render_scene(&map_scene, &store)
        .unwrap();
    assert!(
        (0..4).all(|x| matches!(map_unzoomed.pixel(x, 0)[0], 0 | 255)),
        "unzoomed map tiles stay crisp nearest even when map_smooth_zoom=true"
    );
}

#[test]
fn ordered_conversion_filter_stack_blur_then_level_differs_from_level_then_blur() {
    // 16x16 sharp vertical step: left half (x < 8) = [40, 40, 40, 255], right half = [220, 220, 220, 255].
    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for _y in 0..16 {
        for x in 0..16 {
            let v = if x < 8 { 40u8 } else { 220u8 };
            rgba.extend_from_slice(&[v, v, v, 255]);
        }
    }
    let tex = SoftwareTexture::new(16, 16, rgba).unwrap();
    let mut store = SoftwareTextureStore::new();
    store.insert_image("step.png", tex.clone());

    let mut mgr_a = PictureManager::new(16, 16).unwrap();
    let mut mgr_b = PictureManager::new(16, 16).unwrap();
    let create = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr_a
        .execute(150, &create, &create, "step.png", |_| Ok([16, 16]))
        .unwrap();
    mgr_b
        .execute(150, &create, &create, "step.png", |_| Ok([16, 16]))
        .unwrap();

    let blur = [0x170, 0, 1, 1, 4, 0, 0];
    // Level [min=100, max=160, after_min=0, after_max=255]: hard contrast threshold.
    let level = [0x1a0, 255, 1, 1, 100, 160, 0];

    // Order A: Blur(4) THEN Level -> smooth blur gets thresholded into a steep contrast ramp.
    mgr_a
        .execute(290, &blur, &blur, "", |_| unreachable!())
        .unwrap();
    mgr_a
        .execute(290, &level, &level, "", |_| unreachable!())
        .unwrap();

    // Order B: Level THEN Blur(4) -> hard 0/255 step gets blurred into a soft wide gradient.
    mgr_b
        .execute(290, &level, &level, "", |_| unreachable!())
        .unwrap();
    mgr_b
        .execute(290, &blur, &blur, "", |_| unreachable!())
        .unwrap();

    let scene_a = mgr_a.emit_render_scene(vec![]).unwrap();
    let scene_b = mgr_b.emit_render_scene(vec![]).unwrap();
    let surf_a = SoftwareRenderer::new()
        .render_scene(&scene_a, &store)
        .unwrap();
    let surf_b = SoftwareRenderer::new()
        .render_scene(&scene_b, &store)
        .unwrap();

    // Both must match `filter::apply_conversion_filters_rgba_region` pixel-for-pixel.
    let (_, _, ref_a) = apply_conversion_filters_rgba_region(
        16,
        16,
        &tex.rgba,
        [0, 0, 16, 16],
        scene_a.picture_conversion_ops(1).as_ref(),
    );
    let (_, _, ref_b) = apply_conversion_filters_rgba_region(
        16,
        16,
        &tex.rgba,
        [0, 0, 16, 16],
        scene_b.picture_conversion_ops(1).as_ref(),
    );
    assert_eq!(surf_a.rgba, ref_a);
    assert_eq!(surf_b.rgba, ref_b);

    // Near the seam (x=5..6 on dark side, x=9..10 on bright side):
    // Blur->Level pushes values below 100 all the way to 0 (and above 160 to 255),
    // whereas Level->Blur leaves intermediate grey halo pixels!
    assert!(
        surf_a.pixel(5, 8)[0] < surf_b.pixel(5, 8)[0],
        "Blur->Level must be darker at x=5 ({}) than Level->Blur ({})",
        surf_a.pixel(5, 8)[0],
        surf_b.pixel(5, 8)[0]
    );
    assert!(
        surf_a.pixel(10, 8)[0] > surf_b.pixel(10, 8)[0],
        "Blur->Level must be brighter at x=10 ({}) than Level->Blur ({})",
        surf_a.pixel(10, 8)[0],
        surf_b.pixel(10, 8)[0]
    );

    // Double `0x180` Invert cancels cleanly back to identity, and `0x1B0` clears filters.
    let inv = [0x180, 0, 1, 1, 0, 0, 0];
    let mut mgr_c = PictureManager::new(16, 16).unwrap();
    mgr_c
        .execute(150, &create, &create, "step.png", |_| Ok([16, 16]))
        .unwrap();
    mgr_c
        .execute(290, &inv, &inv, "", |_| unreachable!())
        .unwrap();
    mgr_c
        .execute(290, &inv, &inv, "", |_| unreachable!())
        .unwrap();
    let surf_c = SoftwareRenderer::new()
        .render_scene(&mgr_c.emit_render_scene(vec![]).unwrap(), &store)
        .unwrap();
    assert_eq!(
        surf_c.rgba, tex.rgba,
        "double Invert must yield exact source pixels"
    );
}

#[test]
fn cmp3x_p0_video_texture_lookup_falls_back_to_active_frame_index() {
    let mut store = SoftwareTextureStore::new();
    let rgba: Vec<u8> = [20u8, 40, 80, 255].repeat(16);
    let frame97 = SoftwareTexture::new(4, 4, rgba.clone()).unwrap();
    store.insert(
        TextureRef::Video {
            picture_id: 11001,
            frame_index: 97,
        },
        frame97,
    );
    // Stale scene referencing frame 96 after frame 97 replaced it must fall back cleanly
    // to the active video frame instead of throwing `MissingTexture`.
    let mut scene = RenderScene::new(4, 4);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(11001),
        texture: TextureRef::Video {
            picture_id: 11001,
            frame_index: 96,
        },
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        blend: BlendMode::Normal,
        rgb_tint: [0, 0, 0],
        masked: false,
    });
    let out = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!(out.rgba, rgba);
}

#[test]
fn cmp3x_commit5b_shared_endpoint_rounding_no_crack_one_to_one_and_blur_cache() {
    let mut store = SoftwareTextureStore::new();
    // 1. Shared-endpoint integer rounding eliminates 1px cracks between adjacent fractional zoomed tiles.
    let white_tile = SoftwareTexture::new(16, 16, [240u8, 240, 240, 255].repeat(256)).unwrap();
    store.insert(TextureRef::ImagePath("tile.png".into()), white_tile);
    let mut seam_scene = RenderScene::new(60, 30);
    seam_scene.clear_color = [0.0, 0.0, 0.0, 1.0];
    for i in 0..2 {
        let x = 0.4 + (i as f32) * 24.4;
        seam_scene.quads.push(DrawQuad {
            layer: RenderLayer::MapTilePriority0,
            texture: TextureRef::ImagePath("tile.png".into()),
            geometry: QuadGeometry::Rect {
                x,
                y: 0.4,
                width: 24.4,
                height: 24.4,
            },
            uv: UvRect::FULL,
            rotation: 0.0,
            opacity: 255,
            blend: BlendMode::Normal,
            rgb_tint: [0, 0, 0],
            masked: false,
        });
    }
    let renderer = SoftwareRenderer::new();
    let seam_surf = renderer.render_scene(&seam_scene, &store).unwrap();
    for px in 1..49u32 {
        assert_eq!(
            seam_surf.pixel(px, 12),
            [240, 240, 240, 255],
            "zoomed tile seam cracked at x={px}"
        );
    }

    // 2. Bounded LRU GaussianBlur cache hits across frames and invalidates on pixel change.
    let mut split_rgba = vec![0u8; 16 * 8 * 4];
    for y in 0..8 {
        for x in 0..16 {
            let off = (y * 16 + x) * 4;
            let v = if x < 8 { 20 } else { 235 };
            split_rgba[off..off + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    store.insert(
        TextureRef::ScreenCapture { capture_id: 1 },
        SoftwareTexture::new(16, 8, split_rgba).unwrap(),
    );
    let mut blur_scene = RenderScene::new(16, 8);
    blur_scene.picture_filters.insert(
        10,
        wolf_core::render_scene::QuadFilter {
            hsb: [0.0, 0.0, 0.0],
            blur_radius: 5,
        },
    );
    blur_scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(10),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 8.0,
        },
        uv: UvRect::FULL,
        rotation: 0.0,
        opacity: 255,
        blend: BlendMode::Normal,
        rgb_tint: [0, 0, 0],
        masked: false,
    });
    let f1 = renderer.render_scene(&blur_scene, &store).unwrap();
    let f2 = renderer.render_scene(&blur_scene, &store).unwrap();
    assert_eq!(f1.rgba, f2.rgba);
    assert_eq!(renderer.baked_filter_cache_stats(), (1, 1, 1));
    // Mutate ScreenCapture pixels -> fingerprint changes -> cache miss & fresh blur!
    store.insert(
        TextureRef::ScreenCapture { capture_id: 1 },
        SoftwareTexture::new(16, 8, [100u8, 120, 140, 255].repeat(128)).unwrap(),
    );
    let f3 = renderer.render_scene(&blur_scene, &store).unwrap();
    assert_ne!(f3.rgba, f2.rgba);
    assert_eq!(renderer.baked_filter_cache_stats(), (1, 2, 2));
}
