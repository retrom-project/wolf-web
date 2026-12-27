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

#[test]
fn recommended_texture_budget_and_recovery_backoff_policy() {
    // WebGL2, <= 4096 max_texture_dim, or <= 4 GiB deviceMemory choose 128 MiB conservative budget.
    assert_eq!(
        recommended_texture_cache_bytes(RenderBackendKind::WebGl2, 8192, Some(16.0)),
        CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES
    );
    assert_eq!(
        recommended_texture_cache_bytes(RenderBackendKind::WebGpu, 4096, Some(16.0)),
        CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES
    );
    assert_eq!(
        recommended_texture_cache_bytes(RenderBackendKind::WebGpu, 8192, Some(4.0)),
        CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES
    );
    assert_eq!(
        recommended_texture_cache_bytes(RenderBackendKind::WebGpu, 8192, Some(8.0)),
        DEFAULT_MAX_TEXTURE_CACHE_BYTES
    );
    assert_eq!(
        recommended_texture_cache_bytes(RenderBackendKind::WebGpu, 8192, None),
        DEFAULT_MAX_TEXTURE_CACHE_BYTES
    );

    // Fallback order: WebGPU -> WebGL2 -> Software2D.
    assert_eq!(
        next_fallback_backend(RenderBackendKind::WebGpu),
        Some(RenderBackendKind::WebGl2)
    );
    assert_eq!(
        next_fallback_backend(RenderBackendKind::WebGl2),
        Some(RenderBackendKind::Software2d)
    );
    assert_eq!(next_fallback_backend(RenderBackendKind::Software2d), None);

    // Recovery plan: 3 same-backend attempts (250ms -> 500ms -> 1000ms), then cross-backend fallback.
    let webgpu_plan = build_recovery_plan(RenderBackendKind::WebGpu);
    assert_eq!(
        webgpu_plan,
        vec![
            GpuRecoveryStep {
                backend: RenderBackendKind::WebGpu,
                attempt: 1,
                backoff_ms: 250,
            },
            GpuRecoveryStep {
                backend: RenderBackendKind::WebGpu,
                attempt: 2,
                backoff_ms: 500,
            },
            GpuRecoveryStep {
                backend: RenderBackendKind::WebGpu,
                attempt: 3,
                backoff_ms: 1000,
            },
            GpuRecoveryStep {
                backend: RenderBackendKind::WebGl2,
                attempt: 1,
                backoff_ms: 0,
            },
            GpuRecoveryStep {
                backend: RenderBackendKind::Software2d,
                attempt: 1,
                backoff_ms: 0,
            },
        ]
    );

    // Repeated surface failures escalate cleanly after MAX_CONSECUTIVE_SURFACE_FAILURES (3).
    let mut tracker = SurfaceFailureTracker::default();
    assert!(tracker.record_failure("outdated").is_none());
    assert!(tracker.record_failure("lost").is_none());
    assert_eq!(tracker.consecutive_failures(), 2);
    tracker.record_success();
    assert_eq!(tracker.consecutive_failures(), 0);
    assert!(tracker.record_failure("outdated").is_none());
    assert!(tracker.record_failure("outdated").is_none());
    let escalated = tracker.record_failure("validation");
    assert!(
        escalated
            .as_deref()
            .is_some_and(|msg| msg.contains("3 consecutive times") && msg.contains("validation"))
    );
    assert_eq!(tracker.consecutive_failures(), 0);
}

fn build_test_png_bytes(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::new(width, height, rgba.repeat((width * height) as usize)).unwrap();
    encode_png(&img).unwrap()
}

fn mount_test_bridge_with_image(path: &str, rgba: [u8; 4]) -> crate::WebHostBridge {
    let png = build_test_png_bytes(8, 8, rgba);
    let src: Arc<dyn wolf_vfs::RandomAccessSource> = Arc::new(wolf_vfs::MemorySource::new(png));
    let mut bridge = crate::WebHostBridge::new("gpu-recovery-test", 44_100).unwrap();
    bridge
        .mount_sources(vec![(format!("Data/{path}"), src)], &[])
        .unwrap();
    bridge
}

#[test]
fn simulated_device_loss_rebuilds_same_backend_and_rehydrates_captures_dynamic_rgba_and_video() {
    use super::test_fixtures::{SimulatedGpuTarget, SimulatedRecoveryPolicy};

    let mut bridge = mount_test_bridge_with_image("Picture/bg.png", [20, 120, 220, 255]);
    let sim = SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::RebuildSameBackend {
            succeed_on_attempt: 2,
        },
    );
    let health = Arc::clone(sim.health());
    bridge.set_renderer(WebRenderer::SimulatedGpu(Box::new(sim)));
    assert_eq!(bridge.backend_kind(), RenderBackendKind::WebGpu);

    // Frame 1: draw blue static background.
    let bg_key = TextureRef::ImagePath("Picture/bg.png".into());
    let mut frame1 = RenderScene::new(16, 16);
    frame1.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: bg_key.clone(),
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
    bridge.render_scene(frame1).unwrap();

    // Frame 2: composite ScreenCapture(1) (blue) + DynamicRgba(7) (red) + Video(3) (green).
    let video_rgba = [30u8, 220, 60, 255].repeat(4 * 4);
    bridge
        .seed_video_texture_for_test(3, 1, 4, 4, &video_rgba)
        .unwrap();

    let mut frame2 = RenderScene::new(16, 16);
    frame2.dynamic_images.insert(
        7,
        DynamicRgbaImage {
            width: 4,
            height: 4,
            rgba: [240, 40, 40, 255].repeat(16),
        },
    );
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ScreenCapture { capture_id: 1 },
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
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_001),
        texture: TextureRef::DynamicRgba { image_id: 7 },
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
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_002),
        texture: TextureRef::Video {
            picture_id: 3,
            frame_index: 1,
        },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 10.0,
            y: 10.0,
            width: 4.0,
            height: 4.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    bridge.render_scene(frame2.clone()).unwrap();
    let baseline_png = bridge.screenshot_png().unwrap();

    // Simulate uncaptured error + asynchronous WebGPU device loss.
    health.record_uncaptured_error("simulated shader validation glitch");
    health.simulate_device_lost("GPU driver TDR reset");

    // Tick 1 after device loss: enters Recovering, drops old compositor, emits WOLF_GPU_DEVICE_LOST,
    // skips GPU submit cleanly without panic.
    bridge.render_scene(frame2.clone()).unwrap();
    let diags1 = bridge.drain_diagnostics();
    assert!(
        diags1.iter().any(|d| d.code == DIAG_GPU_UNCAPTURED_ERROR),
        "expected uncaptured error diagnostic: {diags1:?}"
    );
    assert!(
        diags1.iter().any(|d| d.code == DIAG_GPU_DEVICE_LOST),
        "expected WOLF_GPU_DEVICE_LOST diagnostic: {diags1:?}"
    );

    // Tick 2: retry attempt 1 (250ms) fails -> stays Recovering without panic.
    bridge.render_scene(frame2.clone()).unwrap();

    // Tick 3: retry attempt 2 (500ms) succeeds -> rebuilds WebGPU, emits WOLF_GPU_DEVICE_RECOVERED,
    // rehydrates ScreenCapture(1), DynamicRgba(7), and Video(3), and produces identical pixels!
    bridge.render_scene(frame2).unwrap();
    let diags3 = bridge.drain_diagnostics();
    assert!(
        diags3.iter().any(|d| d.code == DIAG_GPU_DEVICE_RECOVERED),
        "expected WOLF_GPU_DEVICE_RECOVERED diagnostic: {diags3:?}"
    );
    assert_eq!(bridge.backend_kind(), RenderBackendKind::WebGpu);
    let recovered_png = bridge.screenshot_png().unwrap();
    assert_eq!(
        recovered_png, baseline_png,
        "recovered first frame must match pre-loss frame losslessly across Capture/DynamicRgba/Video"
    );
}

#[test]
fn simulated_device_loss_falls_back_webgpu_to_webgl2_and_software2d_with_diagnostics() {
    use super::test_fixtures::{SimulatedGpuTarget, SimulatedRecoveryPolicy};

    // Case A: WebGPU fails all 3 retries -> falls back to WebGL2 cleanly.
    let mut bridge_gl = mount_test_bridge_with_image("Picture/panel.png", [210, 140, 30, 255]);
    let sim_gl = SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::FallbackToWebGl2,
    );
    let health_gl = Arc::clone(sim_gl.health());
    bridge_gl.set_renderer(WebRenderer::SimulatedGpu(Box::new(sim_gl)));

    let mut scene = RenderScene::new(8, 8);
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_000),
        texture: TextureRef::ImagePath("Picture/panel.png".into()),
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
    bridge_gl.render_scene(scene.clone()).unwrap();
    health_gl.simulate_device_lost("WebGPU adapter revoked");

    let mut all_diags = Vec::new();
    for _ in 0..5 {
        bridge_gl.render_scene(scene.clone()).unwrap();
        all_diags.extend(bridge_gl.drain_diagnostics());
    }
    assert_eq!(bridge_gl.backend_kind(), RenderBackendKind::WebGl2);
    assert!(all_diags.iter().any(|d| d.code == DIAG_GPU_DEVICE_LOST));
    assert!(all_diags.iter().any(|d| {
        d.code == DIAG_GPU_BACKEND_FALLBACK
            && d.message.contains("webgpu")
            && d.message.contains("webgl2")
    }));
    let gl_png = bridge_gl.screenshot_png().unwrap();
    let gl_decoded = wolf_media::decode_image(&gl_png).unwrap();
    assert_eq!(gl_decoded.pixel(4, 4), Some([210, 140, 30, 255]));

    // Case B: WebGPU + WebGL2 both fail -> falls back to Software2D cleanly with intact pixels!
    let mut bridge_sw = mount_test_bridge_with_image("Picture/panel.png", [90, 200, 150, 255]);
    let sim_sw = SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::FallbackToSoftware,
    );
    let health_sw = Arc::clone(sim_sw.health());
    bridge_sw.set_renderer(WebRenderer::SimulatedGpu(Box::new(sim_sw)));
    bridge_sw.render_scene(scene.clone()).unwrap();
    health_sw.simulate_device_lost("WebGPU & WebGL2 context lost");

    let mut sw_diags = Vec::new();
    for _ in 0..6 {
        bridge_sw.render_scene(scene.clone()).unwrap();
        sw_diags.extend(bridge_sw.drain_diagnostics());
    }
    assert_eq!(bridge_sw.backend_kind(), RenderBackendKind::Software2d);
    assert!(sw_diags.iter().any(|d| d.code == DIAG_GPU_DEVICE_LOST));
    assert!(sw_diags.iter().any(|d| {
        d.code == DIAG_GPU_BACKEND_FALLBACK
            && d.message.contains("webgpu")
            && d.message.contains("software2d")
    }));
    let sw_png = bridge_sw.screenshot_png().unwrap();
    let sw_decoded = wolf_media::decode_image(&sw_png).unwrap();
    assert_eq!(sw_decoded.pixel(4, 4), Some([90, 200, 150, 255]));
}

#[test]
fn simulated_device_loss_hook_on_web_renderer_drops_compositor_and_recovers() {
    use super::test_fixtures::{SimulatedGpuTarget, SimulatedRecoveryPolicy};

    let mut renderer = WebRenderer::SimulatedGpu(Box::new(SimulatedGpuTarget::new(
        RenderBackendKind::WebGl2,
        SimulatedRecoveryPolicy::RebuildSameBackend {
            succeed_on_attempt: 1,
        },
    )));
    renderer.set_max_texture_cache_bytes(64 * 1024 * 1024);
    assert_eq!(
        renderer.texture_cache_stats().map(|s| s.max_bytes),
        Some(64 * 1024 * 1024)
    );

    renderer.simulate_device_lost("test hook device loss");
    let mut diags = Vec::new();
    assert!(!renderer.poll_recovery(&mut diags));
    assert!(renderer.is_recovering());
    assert!(diags.iter().any(|d| d.code == DIAG_GPU_DEVICE_LOST));
    // Verify old underlying compositor was dropped cleanly while recovering.
    if let WebRenderer::SimulatedGpu(ref sim) = renderer {
        assert!(!sim.has_active_compositor());
    }

    diags.clear();
    assert!(renderer.poll_recovery(&mut diags));
    assert!(!renderer.is_recovering());
    assert!(diags.iter().any(|d| d.code == DIAG_GPU_DEVICE_RECOVERED));
    if let WebRenderer::SimulatedGpu(ref sim) = renderer {
        assert!(sim.has_active_compositor());
        assert_eq!(sim.rebuild_count(), 1);
        assert_eq!(sim.recorded_steps().len(), 1);
        assert_eq!(sim.recorded_steps()[0].backoff_ms, 250);
    }

    // 3 consecutive surface failures must also escalate into full device recovery.
    if let WebRenderer::SimulatedGpu(ref mut sim) = renderer {
        sim.simulate_surface_failure("outdated #1");
        sim.simulate_surface_failure("outdated #2");
        assert!(!sim.health().is_device_lost());
        sim.simulate_surface_failure("lost #3");
        assert!(sim.health().is_device_lost());
    }
    diags.clear();
    assert!(!renderer.poll_recovery(&mut diags));
    assert!(renderer.is_recovering());
    assert!(diags.iter().any(|d| d.code == DIAG_GPU_DEVICE_LOST));
    diags.clear();
    assert!(renderer.poll_recovery(&mut diags));
    assert!(diags.iter().any(|d| d.code == DIAG_GPU_DEVICE_RECOVERED));
}

#[test]
fn capture_triggered_during_async_recovery_preserves_pre_recovery_backdrop() {
    use super::test_fixtures::{SimulatedGpuTarget, SimulatedRecoveryPolicy};

    let mut bridge = mount_test_bridge_with_image("Picture/map_bg.png", [30, 140, 210, 255]);
    let sim = SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::RebuildSameBackend {
            succeed_on_attempt: 2,
        },
    );
    let health = Arc::clone(sim.health());
    bridge.set_renderer(WebRenderer::SimulatedGpu(Box::new(sim)));

    // Frame 1 (pre-loss): map background in blue.
    let mut map_frame = RenderScene::new(16, 16);
    map_frame.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("Picture/map_bg.png".into()),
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
    bridge.render_scene(map_frame).unwrap();

    // Trigger GPU device loss; next frame enters async recovery (`is_recovering() == true`).
    health.simulate_device_lost("browser GPU process reset mid-map");

    // Frame 2 (DURING async recovery): VM opens a menu referencing brand-new ScreenCapture(10)
    // and MapCapture(11) overlaid with a red corner DynamicRgba(5).
    let mut menu_frame = RenderScene::new(16, 16);
    menu_frame.dynamic_images.insert(
        5,
        DynamicRgbaImage {
            width: 4,
            height: 4,
            rgba: [230, 50, 50, 255].repeat(16),
        },
    );
    menu_frame.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(1),
        texture: TextureRef::ScreenCapture { capture_id: 10 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    menu_frame.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(2),
        texture: TextureRef::MapCapture { capture_id: 11 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 8.0,
            y: 0.0,
            width: 8.0,
            height: 16.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    menu_frame.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(3),
        texture: TextureRef::DynamicRgba { image_id: 5 },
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

    // Tick 1 after device loss: enters recovery (capture 10 & 11 must snapshot pre-loss map_frame!).
    bridge.render_scene(menu_frame.clone()).unwrap();
    assert!(bridge.renderer().is_recovering());
    // Tick 2: attempt 1 fails, still recovering (`menu_frame` repeats without clobbering captures).
    bridge.render_scene(menu_frame.clone()).unwrap();
    assert!(bridge.renderer().is_recovering());
    // Tick 3: attempt 2 succeeds -> rehydrates ScreenCapture(10) & MapCapture(11) cleanly!
    bridge.render_scene(menu_frame).unwrap();
    assert!(!bridge.renderer().is_recovering());

    let png = bridge.screenshot_png().unwrap();
    let decoded = wolf_media::decode_image(&png).unwrap();
    assert_eq!(decoded.pixel(1, 1), Some([230, 50, 50, 255])); // DynamicRgba(5)
    assert_eq!(decoded.pixel(6, 10), Some([30, 140, 210, 255])); // ScreenCapture(10) = blue map
    assert_eq!(decoded.pixel(12, 10), Some([30, 140, 210, 255])); // MapCapture(11) = blue map
}

#[test]
fn resize_during_async_recovery_immediately_reconfigures_rebuilt_gpu_surface() {
    use super::test_fixtures::{SimulatedGpuTarget, SimulatedRecoveryPolicy};

    // 1. Unit invariant check for `RecoveryViewportState`.
    let mut vp_state = RecoveryViewportState::new([640, 480]);
    assert_eq!(vp_state.latest_viewport(), [640, 480]);
    assert_eq!(vp_state.pending_reconfigure([640, 480]), None);
    assert_eq!(vp_state.record_resize([0, 720]), [1, 720]);
    assert_eq!(vp_state.record_resize([1280, 720]), [1280, 720]);
    assert_eq!(vp_state.pending_reconfigure([640, 480]), Some([1280, 720]));
    assert_eq!(vp_state.pending_reconfigure([1280, 720]), None);

    // 2. End-to-end `WebRenderer` resize arriving while `is_recovering() == true`.
    let mut renderer = WebRenderer::SimulatedGpu(Box::new(SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::RebuildSameBackend {
            succeed_on_attempt: 2,
        },
    )));
    renderer.resize([640, 480]);
    renderer.simulate_device_lost("window rotated during WebGPU reset");

    let mut diags = Vec::new();
    // Poll 1: enters async recovery, capturing initial `[640, 480]`.
    assert!(!renderer.poll_recovery(&mut diags));
    assert!(renderer.is_recovering());

    // Host resizes/rotates canvas twice while async recovery is in flight (`active` is None!).
    renderer.resize([800, 600]);
    renderer.resize([1280, 720]);
    if let WebRenderer::SimulatedGpu(ref sim) = renderer {
        assert_eq!(sim.latest_viewport(), [1280, 720]);
        assert!(!sim.has_active_compositor());
    }

    // Poll 2: attempt 1 fails, still recovering.
    assert!(!renderer.poll_recovery(&mut diags));
    assert!(renderer.is_recovering());

    // Poll 3: attempt 2 lands `RebuiltGpu` -> MUST immediately reconfigure surface to `[1280, 720]`
    // BEFORE the next `render_scene` call!
    let reconfigs_before = match &renderer {
        WebRenderer::SimulatedGpu(sim) => sim.surface_reconfigure_count(),
        _ => 0,
    };
    assert!(renderer.poll_recovery(&mut diags));
    assert!(!renderer.is_recovering());
    if let WebRenderer::SimulatedGpu(ref sim) = renderer {
        assert_eq!(sim.active_surface_viewport(), [1280, 720]);
        assert_eq!(sim.surface_reconfigure_count(), reconfigs_before + 1);
    }

    // 3. Also verify `WebHostBridge` propagates mid-recovery scene viewport resize automatically.
    let mut bridge = mount_test_bridge_with_image("Picture/bg_resize.png", [80, 180, 90, 255]);
    let sim_bridge = SimulatedGpuTarget::new(
        RenderBackendKind::WebGpu,
        SimulatedRecoveryPolicy::RebuildSameBackend {
            succeed_on_attempt: 2,
        },
    );
    let health_bridge = Arc::clone(sim_bridge.health());
    bridge.set_renderer(WebRenderer::SimulatedGpu(Box::new(sim_bridge)));

    let mut small_scene = RenderScene::new(16, 16);
    small_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("Picture/bg_resize.png".into()),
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
    bridge.render_scene(small_scene).unwrap();
    health_bridge.simulate_device_lost("DPI change during device lost");

    let mut large_scene = RenderScene::new(32, 24);
    large_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapTilePriority0,
        texture: TextureRef::ImagePath("Picture/bg_resize.png".into()),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 32.0,
            height: 24.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Tick 1 & 2: recovering with resized `32x24` scene -> updates `latest_viewport` mid-recovery.
    bridge.render_scene(large_scene.clone()).unwrap();
    assert!(bridge.renderer().is_recovering());
    bridge.render_scene(large_scene.clone()).unwrap();
    assert!(bridge.renderer().is_recovering());
    // Tick 3: recovery lands -> immediately reconfigures to `32x24` and renders valid `32x24` frame.
    bridge.render_scene(large_scene).unwrap();
    assert!(!bridge.renderer().is_recovering());
    if let WebRenderer::SimulatedGpu(sim) = bridge.renderer() {
        assert_eq!(sim.active_surface_viewport(), [32, 24]);
    }
    let png = bridge.screenshot_png().unwrap();
    let decoded = wolf_media::decode_image(&png).unwrap();
    assert_eq!([decoded.width, decoded.height], [32, 24]);
    assert_eq!(decoded.pixel(28, 20), Some([80, 180, 90, 255]));
}

#[test]
fn reset_for_remount_evicts_static_images_and_captures_across_software_and_simulated_gpu() {
    for mut renderer in [
        WebRenderer::new_software(),
        WebRenderer::SimulatedGpu(Box::new(test_fixtures::SimulatedGpuTarget::new(
            RenderBackendKind::WebGl2,
            test_fixtures::SimulatedRecoveryPolicy::RebuildSameBackend {
                succeed_on_attempt: 1,
            },
        ))),
    ] {
        let img_key = TextureRef::ImagePath("Picture/portrait.png".into());
        let txt_key = TextureRef::DynamicText {
            picture_id: 1,
            revision: 1,
        };
        renderer
            .upload_rgba_texture(img_key.clone(), 4, 3, &[255, 0, 0, 255].repeat(12))
            .unwrap();
        renderer
            .upload_rgba_texture(txt_key.clone(), 2, 2, &[0, 255, 0, 255].repeat(4))
            .unwrap();
        renderer.capture_screen(1).unwrap();
        let cap_key = TextureRef::ScreenCapture { capture_id: 1 };

        // `reset_captures()` keeps static images for intra-mount `ReturnToTitle`.
        renderer.reset_captures();
        assert!(renderer.has_texture(&img_key));
        assert!(!renderer.has_texture(&txt_key));
        assert!(!renderer.has_texture(&cap_key));

        // `reset_for_remount()` evicts static images as well so same-path remounts reload fresh bytes.
        renderer.reset_for_remount();
        assert!(!renderer.has_texture(&img_key));
        assert!(!renderer.has_texture(&txt_key));
        assert!(!renderer.has_texture(&cap_key));
    }
}
