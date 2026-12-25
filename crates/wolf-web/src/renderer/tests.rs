use super::*;
use wolf_core::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, UvRect};

#[test]
fn fallback_order_matches_webgpu_webgl2_software2d_policy() {
    assert_eq!(
        RendererPreference::Auto.fallback_order(),
        &[
            RenderBackendKind::WebGpu,
            RenderBackendKind::WebGl2,
            RenderBackendKind::Software2d,
        ]
    );
    assert_eq!(
        RendererPreference::parse("webgl2").fallback_order(),
        &[RenderBackendKind::WebGl2, RenderBackendKind::Software2d]
    );
    assert_eq!(
        RendererPreference::parse("software2d").fallback_order(),
        &[RenderBackendKind::Software2d]
    );
}

#[test]
fn software_renderer_renders_scene_and_encodes_png_and_jpeg() {
    let mut renderer = WebRenderer::new_software();
    assert_eq!(renderer.backend_kind(), RenderBackendKind::Software2d);

    let key = TextureRef::ImagePath("Picture/test.png".into());
    renderer
        .upload_rgba_texture(key.clone(), 2, 2, &[255, 0, 0, 255].repeat(4))
        .unwrap();
    assert!(renderer.has_texture(&key));

    let mut scene = RenderScene::new(8, 8);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: key,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 2.0,
            y: 2.0,
            width: 4.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    renderer.render_scene(&scene).unwrap();

    let surface = renderer.last_software_surface().unwrap();
    assert_eq!(surface.pixel(0, 0), [0, 0, 0, 255]);
    assert_eq!(surface.pixel(3, 3), [255, 0, 0, 255]);

    let png = WebRenderer::encode_surface_png(surface).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    let decoded = wolf_media::decode_image(&png).unwrap();
    assert_eq!(decoded.dimensions(), (8, 8));
    assert_eq!(decoded.pixel(3, 3), Some([255, 0, 0, 255]));

    let jpg = WebRenderer::encode_surface_jpeg(surface, 90).unwrap();
    assert!(jpg.starts_with(&[0xFF, 0xD8]));
}

#[test]
fn software_renderer_supersamples_2x_backing_dimensions() {
    let mut renderer = WebRenderer::new_software();
    let key = TextureRef::ImagePath("Picture/hi.png".into());
    renderer
        .upload_rgba_texture(key.clone(), 4, 4, &[20, 200, 90, 255].repeat(16))
        .unwrap();

    let mut scene = RenderScene::new(8, 8);
    scene.render_scale = 2;
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: key,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 2.0,
            y: 2.0,
            width: 4.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    renderer.render_scene(&scene).unwrap();

    let surface = renderer.last_software_surface().unwrap();
    assert_eq!((surface.width, surface.height), (16, 16));
    assert_eq!(surface.pixel(0, 0), [0, 0, 0, 255]);
    assert_eq!(surface.pixel(4, 4), [20, 200, 90, 255]);
    assert_eq!(surface.pixel(11, 11), [20, 200, 90, 255]);

    let png = WebRenderer::encode_surface_png(surface).unwrap();
    let decoded = wolf_media::decode_image(&png).unwrap();
    assert_eq!(decoded.dimensions(), (16, 16));
}

#[test]
fn reset_captures_invalidates_dynamic_text_keys_without_evicting_static_images() {
    let mut renderer = WebRenderer::new_software();
    let img_key = TextureRef::ImagePath("Picture/bg.png".into());
    let txt_key = TextureRef::DynamicText {
        picture_id: 1,
        revision: 1,
    };
    renderer
        .upload_rgba_texture(img_key.clone(), 2, 2, &[10, 20, 30, 255].repeat(4))
        .unwrap();
    renderer
        .upload_rgba_texture(txt_key.clone(), 2, 2, &[255, 0, 0, 255].repeat(4))
        .unwrap();
    assert!(renderer.has_texture(&img_key));
    assert!(renderer.has_texture(&txt_key));

    // Resetting (e.g. on ReturnToTitle) must invalidate DynamicText revisions so rebooted
    // revision=1 text re-rasterizes, while static image assets stay cached.
    renderer.reset_captures();
    assert!(renderer.has_texture(&img_key));
    assert!(!renderer.has_texture(&txt_key));

    renderer
        .upload_rgba_texture(txt_key.clone(), 2, 2, &[0, 255, 0, 255].repeat(4))
        .unwrap();
    assert!(renderer.has_texture(&txt_key));

    // Dynamic fallback font invalidation evicts DynamicText without touching static images or captures.
    renderer.capture_screen(1).unwrap();
    let cap_key = TextureRef::ScreenCapture { capture_id: 1 };
    assert!(renderer.has_texture(&cap_key));
    renderer.invalidate_dynamic_text();
    assert!(renderer.has_texture(&img_key));
    assert!(renderer.has_texture(&cap_key));
    assert!(!renderer.has_texture(&txt_key));
}

#[test]
fn software_target_reuses_framebuffer_when_unique_and_cows_when_shared() {
    use wolf_render::software::{SoftwareRenderer, SoftwareSurface, SoftwareTextureStore};

    let mut renderer = WebRenderer::new_software();
    let red = TextureRef::ImagePath("Picture/red.png".into());
    let green = TextureRef::ImagePath("Picture/green.png".into());
    let blue = TextureRef::ImagePath("Picture/blue.png".into());
    renderer
        .upload_rgba_texture(red.clone(), 2, 2, &[255, 0, 0, 255].repeat(4))
        .unwrap();
    renderer
        .upload_rgba_texture(green.clone(), 2, 2, &[0, 255, 0, 255].repeat(4))
        .unwrap();
    renderer
        .upload_rgba_texture(blue.clone(), 2, 2, &[0, 0, 255, 255].repeat(4))
        .unwrap();

    let make_scene = |tex: TextureRef, x: f32| {
        let mut scene = RenderScene::new(8, 8);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_001),
            texture: tex,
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
        });
        scene
    };

    // Frame 1 allocates framebuffer.
    renderer.render_scene(&make_scene(red, 0.0)).unwrap();
    let ptr1 = renderer.last_software_surface().unwrap().rgba.as_ptr();
    assert_eq!(
        renderer.last_software_surface().unwrap().pixel(1, 1),
        [255, 0, 0, 255]
    );

    // Frame 2 with no external Arc reference must reuse the exact same allocation in place
    // and clear prior pixels cleanly.
    renderer.render_scene(&make_scene(green, 4.0)).unwrap();
    let ptr2 = renderer.last_software_surface().unwrap().rgba.as_ptr();
    assert_eq!(ptr2, ptr1, "unique SoftwareTarget surface must be reused");
    assert_eq!(
        renderer.last_software_surface().unwrap().pixel(1, 1),
        [0, 0, 0, 255]
    );
    assert_eq!(
        renderer.last_software_surface().unwrap().pixel(5, 1),
        [0, 255, 0, 255]
    );

    // Holding an Arc clone forces copy-on-write on Frame 3 so the shared snapshot stays immutable.
    let held_frame2 = renderer.last_software_surface_arc().unwrap();
    renderer.render_scene(&make_scene(blue, 0.0)).unwrap();
    let ptr3 = renderer.last_software_surface().unwrap().rgba.as_ptr();
    assert_ne!(
        ptr3, ptr2,
        "shared Arc snapshot must not be overwritten in place"
    );
    assert_eq!(held_frame2.pixel(5, 1), [0, 255, 0, 255]);
    assert_eq!(
        renderer.last_software_surface().unwrap().pixel(1, 1),
        [0, 0, 255, 255]
    );

    // Direct `SoftwareRenderer::render_scene_into` also reuses target buffer across equal frames
    // and resizes cleanly on dimension changes.
    let sw = SoftwareRenderer::new();
    let store = SoftwareTextureStore::new();
    let mut surface = SoftwareSurface::new(8, 8, [0, 0, 0, 255]).unwrap();
    let base_ptr = surface.rgba.as_ptr();
    sw.render_scene_into(&RenderScene::new(8, 8), &store, &mut surface)
        .unwrap();
    assert_eq!(surface.rgba.as_ptr(), base_ptr);
    sw.render_scene_into(&RenderScene::new(16, 12), &store, &mut surface)
        .unwrap();
    assert_eq!((surface.width, surface.height), (16, 12));
}
