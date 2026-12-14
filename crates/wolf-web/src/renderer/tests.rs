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
