use super::*;

#[test]
fn additive_and_multiply_two_pass_tint_matches_wolf_rs_exact_vectors() {
    // From wolf-rs native_media tests:
    // dst = [100,100,100], src = [50,50,50], color transition +20/-20/0 => tint = [+51, -51, 0]
    // Expected: Add -> [160, 140, 150], Multiply -> [30, 16, 20]
    for (blend_code, expected) in [(1u32, [160u8, 140, 150]), (3u32, [30u8, 16, 20])] {
        let mut mgr = PictureManager::new(2, 2).unwrap();
        let mut store = SoftwareTextureStore::new();
        store.insert_image(
            "bg.png",
            SoftwareTexture::solid(1, 1, [100, 100, 100, 255]).unwrap(),
        );
        store.insert_image(
            "fg.png",
            SoftwareTexture::solid(1, 1, [50, 50, 50, 255]).unwrap(),
        );

        let bg = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &bg, &bg, "bg.png", |_| Ok([1, 1]))
            .unwrap();
        let fg = [(blend_code << 8) as i32, 2, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &fg, &fg, "fg.png", |_| Ok([1, 1]))
            .unwrap();
        let color = [16, 0, 2, 2, 20, -20, 0, 0];
        mgr.execute(290, &color, &color, "", |_| unreachable!())
            .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let surface = SoftwareRenderer::new()
            .render_scene(&scene, &store)
            .unwrap();
        assert_eq!(&surface.pixel(0, 0)[..3], &expected);
    }
}

#[test]
fn gradient_multiply_and_add_layers_match_common14_reference() {
    let mut mgr = PictureManager::new(1280, 720).unwrap();
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "bg.png",
        SoftwareTexture::solid(1280, 720, [200, 100, 50, 255]).unwrap(),
    );

    let bg = [0, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &bg, &bg, "bg.png", |_| Ok([1280, 720]))
        .unwrap();
    let mul_grad = [816, 999_998, 0, 1280, 720, 1, 255, 0, 0, 100, 0];
    mgr.execute(
        150,
        &mul_grad,
        &mul_grad,
        "<GRADY-555-555>",
        |_| unreachable!(),
    )
    .unwrap();
    let add_grad = [304, 999_999, 0, 1280, 720, 1, 255, 0, 0, 100, 0];
    mgr.execute(
        150,
        &add_grad,
        &add_grad,
        "<GRADY-000-725>",
        |_| unreachable!(),
    )
    .unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let surface = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!(surface.pixel(0, 0), [114, 57, 28, 255]);
    assert_eq!(surface.pixel(0, 360), [215, 86, 100, 255]);
    assert_eq!(surface.pixel(0, 719), [255, 114, 172, 255]);
}

#[test]
fn nine_slice_window_renders_exact_corners_and_center() {
    let mut pixels = Vec::new();
    for row in 0..3u8 {
        for col in 0..3u8 {
            pixels.extend_from_slice(&[10 + row * 30 + col * 10, 0, 0, 255]);
        }
    }
    let mut store = SoftwareTextureStore::new();
    store.insert_image("win.png", SoftwareTexture::new(3, 3, pixels).unwrap());

    let mut mgr = PictureManager::new(20, 20).unwrap();
    let win = [48, 16000, 0, 7, 5, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &win, &win, "win.png", |_| Ok([3, 3]))
        .unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!(
        [
            frame.pixel(0, 0)[0],
            frame.pixel(6, 0)[0],
            frame.pixel(0, 4)[0],
            frame.pixel(6, 4)[0],
            frame.pixel(3, 2)[0],
        ],
        [10, 30, 70, 90, 50]
    );
}

#[test]
fn rotation_and_negative_scale_mirroring_match_wolf_rs() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "rect.png",
        SoftwareTexture::solid(4, 2, [255, 0, 0, 255]).unwrap(),
    );
    store.insert_image(
        "asym.png",
        SoftwareTexture::new(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255]).unwrap(),
    );

    let mut mgr = PictureManager::new(12, 12).unwrap();
    let rot = [0x1000, 1, 0, 1, 1, 1, 255, 6, 6, 100, 900];
    mgr.execute(150, &rot, &rot, "rect.png", |_| Ok([4, 2]))
        .unwrap();
    let frame = SoftwareRenderer::new()
        .render_scene(&mgr.emit_render_scene(vec![]).unwrap(), &store)
        .unwrap();
    let mut pts = Vec::new();
    for y in 0..12 {
        for x in 0..12 {
            if frame.pixel(x, y)[0] != 0 {
                pts.push((x, y));
            }
        }
    }
    assert_eq!(pts.len(), 8);
    assert_eq!(pts.iter().map(|p| p.0).min(), Some(5));
    assert_eq!(pts.iter().map(|p| p.0).max(), Some(6));
    assert_eq!(pts.iter().map(|p| p.1).min(), Some(4));
    assert_eq!(pts.iter().map(|p| p.1).max(), Some(7));

    let mut mgr2 = PictureManager::new(12, 12).unwrap();
    let mirror = [
        0x301000,
        1,
        0,
        1,
        1,
        1,
        255,
        6,
        6,
        -100,
        0,
        0,
        0x0200_0000,
        0,
        0,
        100,
        100,
        100,
        100,
    ];
    mgr2.execute(150, &mirror, &mirror, "asym.png", |_| Ok([2, 1]))
        .unwrap();
    let frame2 = SoftwareRenderer::new()
        .render_scene(&mgr2.emit_render_scene(vec![]).unwrap(), &store)
        .unwrap();
    assert_eq!(frame2.pixel(6, 6), [255, 0, 0, 255]);
    assert_eq!(frame2.pixel(5, 6), [0, 255, 0, 255]);
}

#[test]
fn screen_mask_tone_flash_and_tr_ink_transition_match_wolf_rs() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "red.png",
        SoftwareTexture::solid(3, 1, [255, 0, 0, 255]).unwrap(),
    );
    store.insert_image(
        "blue.png",
        SoftwareTexture::solid(3, 1, [0, 0, 255, 255]).unwrap(),
    );
    store.insert_image(
        "tr_ink.png",
        SoftwareTexture::new(
            3,
            1,
            vec![0, 255, 200, 255, 128, 0, 255, 255, 255, 100, 0, 255],
        )
        .unwrap(),
    );

    let mut mgr = PictureManager::new(3, 1).unwrap();
    let pic = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
    mgr.execute(150, &pic, &pic, "red.png", |_| Ok([3, 1]))
        .unwrap();
    let before = SoftwareRenderer::new()
        .render_scene(&mgr.emit_render_scene(vec![]).unwrap(), &store)
        .unwrap();
    mgr.execute(
        160,
        &[2, 0x10000, 4],
        &[2, 0x10000, 4],
        "tr_ink.png",
        |_| Ok([3, 1]),
    )
    .unwrap();
    mgr.execute(161, &[], &[], "", |_| unreachable!()).unwrap();
    for cap in mgr.take_pending_captures() {
        store.insert_capture(cap.capture_id, before.to_texture());
    }
    mgr.execute(150, &pic, &pic, "blue.png", |_| Ok([3, 1]))
        .unwrap();
    mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();

    mgr.tick(1).unwrap();
    let mid = SoftwareRenderer::new()
        .render_scene(&mgr.emit_render_scene(vec![]).unwrap(), &store)
        .unwrap();
    assert_eq!(
        mid.rgba,
        vec![0, 0, 255, 255, 124, 0, 131, 255, 255, 0, 0, 255]
    );

    // Screen tone (-128) & flash exact math
    let mut s = SoftwareSurface::new(1, 1, [100, 150, 200, 255]).unwrap();
    apply_screen_tone(&mut s, [-128, -128, -128, 0]);
    assert_eq!(s.rgba, vec![50, 75, 100, 255]);

    let mut f = SoftwareSurface::new(1, 1, [100, 150, 200, 255]).unwrap();
    apply_screen_flash(
        &mut f,
        ScreenFlash {
            rgb: [255, 255, 255],
            alpha: 127,
        },
    );
    assert_eq!(f.rgba, vec![177, 202, 227, 255]);
}

#[test]
fn free_corners_quad_rasterizes_arbitrary_polygon() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "white.png",
        SoftwareTexture::solid(2, 2, [200, 100, 50, 255]).unwrap(),
    );
    let mut scene = RenderScene::new(8, 8);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(1),
        texture: TextureRef::ImagePath("white.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::FreeCorners([[1.0, 1.0], [6.0, 1.0], [7.0, 6.0], [2.0, 6.0]]),
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!(frame.pixel(4, 3), [200, 100, 50, 255]);
    assert_eq!(frame.pixel(0, 0), [0, 0, 0, 255]);
}

#[test]
fn map_layer_renders_over_background_under_scene_zoom_and_screen_shake() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "bg.png",
        SoftwareTexture::solid(8, 8, [0, 0, 200, 255]).unwrap(),
    );
    store.insert_image(
        "tile.png",
        SoftwareTexture::solid(2, 2, [200, 40, 20, 255]).unwrap(),
    );
    store.insert_image(
        "actor.png",
        SoftwareTexture::solid(2, 2, [40, 200, 40, 128]).unwrap(),
    );

    let mut scene = RenderScene::new(8, 8);
    scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [0.0, 0.0],
        scale_percent: 200.0,
    });
    scene.screen_shake = [1.0, 0.0];
    // Background picture behind map layer
    scene.quads.push(DrawQuad {
        layer: RenderLayer::BackgroundPicture(-300_001),
        texture: TextureRef::ImagePath("bg.png".into()),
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
    // Opaque map tile at (0..2, 0..2) -> zoomed 2x + shake +1 X => (1..5, 0..4)
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("tile.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Translucent actor at (2..4, 0..2) over empty map space -> zoomed 2x + shake +1 X => (5..8, 0..4)
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapInterleaved {
            depth_y: 2,
            sub_order: 0,
        },
        texture: TextureRef::ImagePath("actor.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 2.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });

    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    // Exposed left edge (x=0) shows BackgroundPicture untouched
    assert_eq!(frame.pixel(0, 0), [0, 0, 200, 255]);
    // Zoomed & shaken opaque map tile is visible at (1..5, 0..4)
    assert_eq!(frame.pixel(1, 0), [200, 40, 20, 255]);
    assert_eq!(frame.pixel(4, 3), [200, 40, 20, 255]);
    // Empty map area below tile lets BackgroundPicture show through
    assert_eq!(frame.pixel(2, 5), [0, 0, 200, 255]);
    // Translucent actor blends over BackgroundPicture (50% green + 50% blue)
    let blended = frame.pixel(5, 0);
    assert_eq!(blended, [20, 100, 120, 255]);
}

#[test]
fn hsb_grayscale_hue_rotation_blur_map_and_screen_hsb_and_masked_actors() {
    use wolf_core::render_scene::QuadFilter;

    let mut store = SoftwareTextureStore::new();
    // Vivid red portrait
    store.insert_image(
        "red.png",
        SoftwareTexture::solid(8, 8, [240, 60, 60, 255]).unwrap(),
    );
    // Pure primary red
    store.insert_image(
        "pure_red.png",
        SoftwareTexture::solid(4, 4, [255, 0, 0, 255]).unwrap(),
    );
    // Pure neutral gray
    store.insert_image(
        "gray.png",
        SoftwareTexture::solid(4, 4, [128, 128, 128, 255]).unwrap(),
    );
    // Sharp vertical edge (left 8px black, right 8px white) for Gaussian blur
    let mut edge_rgba = vec![0u8; 16 * 16 * 4];
    for y in 0..16 {
        for x in 0..16 {
            let at = (y * 16 + x) * 4;
            let v = if x >= 8 { 255 } else { 0 };
            edge_rgba[at..at + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    store.insert_image("edge.png", SoftwareTexture::new(16, 16, edge_rgba).unwrap());

    // 1. Per-picture HSB: S=-255, L=-100 -> true darkened grayscale (r == g == b < 150)
    let mut s1 = RenderScene::new(8, 8);
    s1.picture_filters.insert(
        1,
        QuadFilter {
            hsb: [0.0, -255.0, -100.0],
            blur_radius: 0,
        },
    );
    s1.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(1),
        texture: TextureRef::ImagePath("red.png".into()),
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
    let f1 = SoftwareRenderer::new().render_scene(&s1, &store).unwrap();
    let px = f1.pixel(4, 4);
    assert_eq!(px[0], px[1]);
    assert_eq!(px[1], px[2]);
    assert!(
        px[0] > 50 && px[0] < 130,
        "expected darkened grayscale, got {px:?}"
    );

    // 2. Hue shift +120° maps pure red [255,0,0] -> pure green [0,255,0];
    //    S=+255 leaves neutral gray [128,128,128] strictly neutral!
    let mut s2 = RenderScene::new(8, 4);
    s2.picture_filters.insert(
        1,
        QuadFilter {
            hsb: [120.0, 0.0, 0.0],
            blur_radius: 0,
        },
    );
    s2.picture_filters.insert(
        2,
        QuadFilter {
            hsb: [0.0, 255.0, 0.0],
            blur_radius: 0,
        },
    );
    s2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(1),
        texture: TextureRef::ImagePath("pure_red.png".into()),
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
    });
    s2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(2),
        texture: TextureRef::ImagePath("gray.png".into()),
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
    });
    let f2 = SoftwareRenderer::new().render_scene(&s2, &store).unwrap();
    assert_eq!(f2.pixel(1, 1), [0, 255, 0, 255]);
    assert_eq!(f2.pixel(5, 1), [128, 128, 128, 255]);

    // 3. Gaussian blur (amount = 5) softens sharp step edge symmetrically across x=7|8
    let mut s3 = RenderScene::new(16, 16);
    s3.picture_filters.insert(
        10,
        QuadFilter {
            hsb: [0.0, 0.0, 0.0],
            blur_radius: 5,
        },
    );
    s3.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(10),
        texture: TextureRef::ImagePath("edge.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let f3 = SoftwareRenderer::new().render_scene(&s3, &store).unwrap();
    let left_edge = f3.pixel(7, 8)[0];
    let right_edge = f3.pixel(8, 8)[0];
    assert!(
        left_edge > 20 && left_edge < 140,
        "left edge should soften: {left_edge}"
    );
    assert!(
        right_edge > 115 && right_edge < 235,
        "right edge should soften: {right_edge}"
    );
    assert!(f3.pixel(0, 8)[0] < left_edge);
    assert!(f3.pixel(15, 8)[0] > right_edge);

    // 4. map_hsb_filter desaturates ONLY map pass (not UiPicture), while masked map actor is still clipped!
    let mut s4 = RenderScene::new(12, 4);
    s4.map_hsb_filter = [0.0, -255.0, 0.0];
    s4.screen_mask_ops = vec![ScreenMaskOp::Fill];
    // Unmasked map tile (x=0..4) -> becomes grayscale [150, 150, 150]
    s4.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("red.png".into()),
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
    });
    // Masked map actor (x=4..8) -> clipped by ScreenMaskOp::Fill even under map_hsb_filter!
    s4.quads.push(DrawQuad {
        layer: RenderLayer::MapInterleaved {
            depth_y: 4,
            sub_order: 0,
        },
        texture: TextureRef::ImagePath("pure_red.png".into()),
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
        masked: true,
    });
    // UI picture (x=8..12) -> untouched vivid red!
    s4.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: TextureRef::ImagePath("red.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 8.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let f4 = SoftwareRenderer::new().render_scene(&s4, &store).unwrap();
    let map_px = f4.pixel(1, 1);
    assert_eq!([map_px[0], map_px[1], map_px[2]], [150, 150, 150]);
    assert_eq!(f4.pixel(5, 1), [0, 0, 0, 255]); // masked actor clipped!
    assert_eq!(f4.pixel(9, 1), [240, 60, 60, 255]); // UI untouched by map_hsb_filter!

    // 5. screen_hsb_filter transforms the ENTIRE final output (including UI picture!)
    s4.screen_hsb_filter = [0.0, -255.0, 0.0];
    let f5 = SoftwareRenderer::new().render_scene(&s4, &store).unwrap();
    let ui_px = f5.pixel(9, 1);
    assert_eq!([ui_px[0], ui_px[1], ui_px[2]], [150, 150, 150]);
}

#[test]
fn screenshot_2x_50_percent_darken_and_gaussian_blur_covers_full_viewport() {
    // High-contrast 32x16 captured scene: left half dark [20, 20, 40], right half bright [240, 200, 160].
    let mut cap_rgba = vec![0u8; 32 * 16 * 4];
    for y in 0..16 {
        for x in 0..32 {
            let idx = (y * 32 + x) * 4;
            let px = if x < 16 {
                [20, 20, 40, 255]
            } else {
                [240, 200, 160, 255]
            };
            cap_rgba[idx..idx + 4].copy_from_slice(&px);
        }
    }
    let mut store = SoftwareTextureStore::new();
    let mut mgr = PictureManager::new(32, 16).unwrap();
    mgr.set_base_screen_scale(2);
    let ss50 = [0, 91_000, 0, 1, 1, 1, 255, 0, 0, 50, 0];
    mgr.execute(150, &ss50, &ss50, "<SCREENSHOT>", |_| unreachable!())
        .unwrap();
    for cap in mgr.take_pending_captures() {
        store.insert_capture(
            cap.capture_id,
            SoftwareTexture::new(32, 16, cap_rgba.clone()).unwrap(),
        );
    }
    let darken = [
        4_267_777, 91_000, 0, 0, 0, -1_000_000, -1_000_000, 0, 0, -1_000_000, -1_000_000, 0,
        33_554_432, 0, 0, 30, 30, 30,
    ];
    mgr.execute(150, &darken, &darken, "", |_| unreachable!())
        .unwrap();
    let blur = [0x170, 0, 91_000, 91_000, 5, 0, 0];
    mgr.execute(290, &blur, &blur, "", |_| unreachable!())
        .unwrap();

    let scene = mgr.emit_render_scene(vec![]).unwrap();
    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();

    // Bottom-right quadrant (x=30, y=14) MUST be covered (not black/unrendered from 1/4 scaling!)
    // and darkened to ~30% of [240, 200, 160] => ~[72, 60, 48].
    let br = frame.pixel(30, 14);
    assert!(
        br[0] >= 55 && br[0] <= 85,
        "BR should be darkened screenshot: {br:?}"
    );
    assert!(
        br[1] >= 45 && br[1] <= 75,
        "BR green should be darkened: {br:?}"
    );
    // Across the step edge at x=15..16, Gaussian blur must create a smooth gradient.
    let far_left = frame.pixel(1, 8)[0];
    let edge_left = frame.pixel(15, 8)[0];
    let edge_right = frame.pixel(16, 8)[0];
    let far_right = frame.pixel(30, 8)[0];
    assert!(
        far_left < edge_left && edge_left < edge_right && edge_right < far_right,
        "expected smooth blurred gradient across step edge, got {far_left} < {edge_left} < {edge_right} < {far_right}"
    );
}

#[test]
fn dxlib_hsb_hue_lock_colorize_bright_first_sat_5x_and_map_screen_blur() {
    let mut store = SoftwareTextureStore::new();
    // Blue-purple hallway floor pixel [60, 55, 95] (like Misao HD 4F corridor) + neutral gray [90, 90, 90]
    store.insert_image(
        "corridor.png",
        SoftwareTexture::solid(8, 8, [60, 55, 95, 255]).unwrap(),
    );
    store.insert_image(
        "gray.png",
        SoftwareTexture::solid(8, 8, [90, 90, 90, 255]).unwrap(),
    );
    // Sharp vertical black|white split for map & screen blur tests
    let mut split = vec![0u8; 16 * 8 * 4];
    for y in 0..8 {
        for x in 0..16 {
            let v = if x >= 8 { 255 } else { 0 };
            let at = (y * 16 + x) * 4;
            split[at..at + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    store.insert_image("split.png", SoftwareTexture::new(16, 8, split).unwrap());

    // 1. Misao HD Crimson Eye (`0x112 [0, 50, 0]` HueType=1): locks blue-purple [60,55,95] to
    //    0° crimson red with 1.98x saturation boost, while neutral gray [90,90,90] stays neutral!
    let mut s_crimson = RenderScene::new(16, 8);
    s_crimson.screen_hsb_filter = [0.0, 50.0, 0.0];
    s_crimson.screen_hsb_hue_lock = true;
    s_crimson.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("corridor.png".into()),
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
    s_crimson.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ImagePath("gray.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 8.0,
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
    let f_crimson = SoftwareRenderer::new()
        .render_scene(&s_crimson, &store)
        .unwrap();
    let red_px = f_crimson.pixel(4, 4);
    assert!(
        red_px[0] > 105 && red_px[1] < 50 && red_px[2] < 50 && red_px[1] == red_px[2],
        "HueType=1 [0, 50, 0] must colorize blue-purple floor into deep crimson red, got {red_px:?}"
    );
    assert_eq!(
        f_crimson.pixel(12, 4),
        [90, 90, 90, 255],
        "pure neutral gray stays neutral"
    );

    // 2. HueType=1 active EVEN at (0, 0, 0) on map-only (`0xC2`), leaving UI untouched!
    let mut s_map_lock = RenderScene::new(16, 8);
    s_map_lock.map_hsb_filter = [0.0, 0.0, 0.0];
    s_map_lock.map_hsb_hue_lock = true;
    s_map_lock.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("corridor.png".into()),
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
    s_map_lock.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_000),
        texture: TextureRef::ImagePath("corridor.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 8.0,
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
    let f_map_lock = SoftwareRenderer::new()
        .render_scene(&s_map_lock, &store)
        .unwrap();
    let map_red = f_map_lock.pixel(4, 4);
    assert_eq!([map_red[0], map_red[1], map_red[2]], [95, 55, 55]); // Hue locked to 0°!
    assert_eq!(f_map_lock.pixel(12, 4), [60, 55, 95, 255]); // UI untouched!

    // 3. HueType=1 [-150, 20, -100] (210° blue-cyan darkened) & [0, 0, 100] (red+white flash)
    let cyan = crate::filter::apply_hsb_rgb_u8_mode([200, 80, 60], [-150.0, 20.0, -100.0], true);
    assert!(
        cyan[2] > cyan[1] && cyan[1] > cyan[0],
        "expected darkened 210° blue-cyan, got {cyan:?}"
    );
    let flash = crate::filter::apply_hsb_rgb_u8_mode([60, 55, 95], [0.0, 0.0, 100.0], true);
    assert!(
        flash[0] > 150 && flash[1] > 125 && flash[0] > flash[1] && flash[1] == flash[2],
        "expected lifted red+white flash, got {flash:?}"
    );

    // 4. Map Blur (`0xD2`) blurs ONLY map pass, leaving crisp UI untouched; Screen Blur (`0x122`) blurs UI too!
    let mut s_blur = RenderScene::new(16, 8);
    s_blur.map_blur_radius = 5;
    s_blur.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("split.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    s_blur.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_000),
        texture: TextureRef::ImagePath("split.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 4.0,
            width: 16.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let f_map_blur = SoftwareRenderer::new()
        .render_scene(&s_blur, &store)
        .unwrap();
    assert!(f_map_blur.pixel(7, 2)[0] > 20, "map pass must be blurred");
    assert_eq!(
        f_map_blur.pixel(7, 6)[0],
        0,
        "UI pass must stay crisp under map_blur_radius"
    );
    assert_eq!(
        f_map_blur.pixel(8, 6)[0],
        255,
        "UI pass must stay crisp under map_blur_radius"
    );

    s_blur.map_blur_radius = 0;
    s_blur.screen_blur_radius = 5;
    let f_screen_blur = SoftwareRenderer::new()
        .render_scene(&s_blur, &store)
        .unwrap();
    assert!(
        f_screen_blur.pixel(7, 6)[0] > 20,
        "screen_blur_radius must blur UI pass too"
    );
}

#[test]
fn hidpi_render_scale_2x_preserves_high_res_portrait_and_scales_mask_and_blur() {
    let mut store = SoftwareTextureStore::new();
    // High-res 4x4 checkerboard portrait drawn into a 2x2 logical rect -> 1:1 on 2x backing!
    let mut hi_res = Vec::with_capacity(4 * 4 * 4);
    for y in 0..4u8 {
        for x in 0..4u8 {
            let c = if (x + y) % 2 == 0 { 240 } else { 40 };
            hi_res.extend_from_slice(&[c, 20, 20, 255]);
        }
    }
    store.insert_image(
        "portrait_2x.png",
        SoftwareTexture::new(4, 4, hi_res).unwrap(),
    );
    // 2x2 logical blue mask covering logical [4..6, 0..2] -> physical [8..12, 0..4]
    store.insert_image(
        "mask.png",
        SoftwareTexture::solid(2, 2, [0, 0, 255, 255]).unwrap(),
    );

    let mut scene = RenderScene::new(8, 6);
    scene.render_scale = 2;
    assert_eq!(scene.backing_dimensions(), [16, 12]);
    scene.screen_mask_ops = vec![
        ScreenMaskOp::Clear,
        ScreenMaskOp::OrImage {
            texture: TextureRef::ImagePath("mask.png".into()),
            x: 4,
            y: 0,
            centered: false,
        },
    ];
    // Unmasked 2x2 logical high-res portrait at [0, 0] -> physical [0..4, 0..4]
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ImagePath("portrait_2x.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 2.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Masked white quad over logical [4..8, 0..2] -> physical [8..12] clipped, [12..16] drawn!
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(2),
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 4.0,
            y: 0.0,
            width: 4.0,
            height: 2.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: true,
    });

    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    assert_eq!((frame.width, frame.height), (16, 12));
    // Every individual pixel of the 4x4 high-res portrait survives 1:1 on the 2x backing surface!
    assert_eq!(frame.pixel(0, 0)[0], 240);
    assert_eq!(frame.pixel(1, 0)[0], 40);
    assert_eq!(frame.pixel(0, 1)[0], 40);
    assert_eq!(frame.pixel(1, 1)[0], 240);
    // Scaled ScreenMask clips physical [8..12, 0..4] and leaves [12..16, 0..4] white!
    assert_eq!(frame.pixel(9, 1), [0, 0, 0, 255]);
    assert_eq!(frame.pixel(11, 3), [0, 0, 0, 255]);
    assert_eq!(frame.pixel(12, 1), [255, 255, 255, 255]);
}

#[test]
fn map_parallax_renders_behind_background_picture_and_map_under_zoom_and_tone() {
    let mut store = SoftwareTextureStore::new();
    store.insert_image(
        "parallax.png",
        SoftwareTexture::solid(4, 4, [20, 120, 220, 255]).unwrap(),
    );
    store.insert_image(
        "bg.png",
        SoftwareTexture::solid(2, 4, [200, 30, 30, 255]).unwrap(),
    );
    store.insert_image(
        "tile.png",
        SoftwareTexture::solid(1, 1, [30, 200, 40, 255]).unwrap(),
    );

    let mut scene = RenderScene::new(4, 4);
    scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
        center: [0.0, 0.0],
        scale_percent: 200.0,
    });
    scene.screen_tone = [-20, 0, 0, 0];
    // Parallax fills viewport (affected by map zoom + tone), behind BackgroundPicture & MapTile
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapParallax,
        texture: TextureRef::ImagePath("parallax.png".into()),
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
    });
    // Negative-ID BackgroundPicture covers right half x=2..4 (unzoomed, on top of MapParallax)
    scene.quads.push(DrawQuad {
        layer: RenderLayer::BackgroundPicture(-1),
        texture: TextureRef::ImagePath("bg.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 2.0,
            y: 0.0,
            width: 2.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Map tile at (0..1, 0..1) zooms to (0..2, 0..2) on top of parallax
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("tile.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });

    let frame = SoftwareRenderer::new()
        .render_scene(&scene, &store)
        .unwrap();
    // (0, 0): zoomed green map tile toned (-20 R: (30*235+127)/255 = 28) -> [28, 200, 40, 255]
    assert_eq!(frame.pixel(0, 0), [28, 200, 40, 255]);
    // (0, 3): blue parallax visible where neither tile nor bg covers, toned (-20 R: 18) -> [18, 120, 220, 255]
    assert_eq!(frame.pixel(0, 3), [18, 120, 220, 255]);
    // (3, 3): red BackgroundPicture sits ON TOP of parallax, toned (-20 R: 184) -> [184, 30, 30, 255]
    assert_eq!(frame.pixel(3, 3), [184, 30, 30, 255]);
}
