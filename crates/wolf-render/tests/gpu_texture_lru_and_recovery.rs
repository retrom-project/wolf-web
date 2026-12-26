//! GPU ordinary texture memory budget (active-frame-pinned LRU eviction) and
//! `GpuDeviceHealth` live device-loss rebuild verification suite.

#![allow(clippy::print_stderr)]

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::collections::BTreeMap;
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::future::Future;
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::sync::Arc;
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::task::{Context, Poll, Waker};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_core::render_scene::{
    BlendMode, DrawQuad, DynamicRgbaImage, QuadGeometry, RenderLayer, RenderScene, TextureRef,
    UvRect,
};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_render::software::{SoftwareRenderer, SoftwareTexture, SoftwareTextureStore};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_render::wgpu_backend::{
    CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES, DEFAULT_MAX_TEXTURE_CACHE_BYTES, GpuDeviceHealth,
    GpuTextureCache, WgpuCompositor, compute_texture_tiles, compute_tiled_byte_size,
    texture_is_evictable, truncate_gpu_error,
};

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn block_on_boxed<F: Future>(fut: F) -> F::Output {
    let mut pinned = std::pin::pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn gpu_diff_required() -> bool {
    std::env::var("WOLF_REQUIRE_GPU_DIFF")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn request_test_adapter() -> Option<wgpu::Adapter> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    for force_fallback in [false, true] {
        let req = instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: force_fallback,
            ..Default::default()
        });
        if let Ok(adapter) = block_on_boxed(req) {
            return Some(adapter);
        }
    }
    None
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn request_test_device(adapter: &wgpu::Adapter) -> (wgpu::Device, wgpu::Queue) {
    block_on_boxed(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("wolf-render lru/recovery test device"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
        ..Default::default()
    }))
    .unwrap_or_else(|e| panic!("request_device failed: {e}"))
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn render_and_readback_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    compositor: &mut WgpuCompositor,
    scene: &RenderScene,
) -> Vec<u8> {
    let [width, height] = scene.backing_dimensions();
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("lru test output"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("lru test encoder"),
    });
    compositor
        .encode_scene(device, queue, &mut encoder, &view, scene)
        .unwrap_or_else(|e| panic!("encode_scene failed: {e}"));

    let padded_bpr = (width * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lru test readback"),
        size: u64::from(padded_bpr) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bpr),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(std::iter::once(encoder.finish()));

    let slice = readback.slice(..);
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ready_cb = Arc::clone(&ready);
    slice.map_async(wgpu::MapMode::Read, move |res| {
        assert!(res.is_ok(), "readback map failed: {res:?}");
        ready_cb.store(true, std::sync::atomic::Ordering::Release);
    });
    while !ready.load(std::sync::atomic::Ordering::Acquire) {
        let _ = device.poll(wgpu::PollType::Poll);
        std::thread::yield_now();
    }
    let Ok(mapped) = slice.get_mapped_range() else {
        panic!("readback mapped range failed");
    };
    let row_bytes = (width * 4) as usize;
    let mut rgba = Vec::with_capacity(row_bytes * height as usize);
    for y in 0..height as usize {
        let start = y * padded_bpr as usize;
        rgba.extend_from_slice(&mapped[start..start + row_bytes]);
    }
    drop(mapped);
    readback.unmap();
    rgba
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn assert_rgba_matches(label: &str, gpu: &[u8], sw: &[u8], max_channel_diff: u8) {
    assert_eq!(gpu.len(), sw.len(), "[{label}] RGBA length mismatch");
    let mut worst = 0u8;
    for (idx, (g, s)) in gpu
        .as_chunks::<4>()
        .0
        .iter()
        .zip(sw.as_chunks::<4>().0.iter())
        .enumerate()
    {
        for c in 0..4 {
            let d = g[c].abs_diff(s[c]);
            if d > worst {
                worst = d;
            }
            assert!(
                d <= max_channel_diff,
                "[{label}] pixel {idx} channel {c} diff {d} > {max_channel_diff}: gpu={g:?} sw={s:?}"
            );
        }
    }
    eprintln!("[gpu_texture_lru_and_recovery] {label}: max_diff={worst} (<= {max_channel_diff})");
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn solid_rgba(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    color.repeat((w as usize) * (h as usize))
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn quad_rect(layer: RenderLayer, texture: TextureRef, rect: [f32; 4]) -> DrawQuad {
    DrawQuad {
        layer,
        texture,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: rect[0],
            y: rect[1],
            width: rect[2],
            height: rect[3],
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn texture_cache_byte_accounting_active_frame_pinning_and_unpin_protection() {
    assert_eq!(DEFAULT_MAX_TEXTURE_CACHE_BYTES, 256 * 1024 * 1024);
    assert_eq!(CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES, 128 * 1024 * 1024);

    // 1. Multi-tile byte accounting sums ALL tiles of an oversized tileset strip.
    let tiles = compute_texture_tiles(320, 14_640, 8192);
    assert_eq!(tiles.len(), 2);
    assert_eq!(compute_tiled_byte_size(&tiles, 4), 320 * 14_640 * 4);

    // 2. Evictability policy protects SolidWhite, ScreenCapture, MapCapture, Video, DynamicRgba.
    assert!(!texture_is_evictable(&TextureRef::SolidWhite));
    assert!(!texture_is_evictable(&TextureRef::ScreenCapture {
        capture_id: 1
    }));
    assert!(!texture_is_evictable(&TextureRef::MapCapture {
        capture_id: 2
    }));
    assert!(!texture_is_evictable(&TextureRef::Video {
        picture_id: 3,
        frame_index: 9,
    }));
    assert!(!texture_is_evictable(&TextureRef::DynamicRgba {
        image_id: 4
    }));
    assert!(texture_is_evictable(&TextureRef::ImagePath(
        "Picture/a.png".into()
    )));
    assert!(texture_is_evictable(&TextureRef::DynamicText {
        picture_id: 1,
        revision: 1,
    }));

    // 3. Active-frame pinning & LRU eviction on a 4 MiB budget with 16 MiB static churn.
    let one_mib = 1024 * 1024;
    let four_mib = 4 * one_mib;
    let mut cache: GpuTextureCache<u32> = GpuTextureCache::new(four_mib);
    cache.insert(TextureRef::SolidWhite, 0, 4, 0);
    cache.insert(
        TextureRef::ScreenCapture { capture_id: 99 },
        99,
        512 * 1024,
        1,
    );
    cache.insert(TextureRef::DynamicRgba { image_id: 7 }, 7, 256 * 1024, 1);

    // Frame 1: 5 MiB of static textures active simultaneously (> 4 MiB budget) must stay pinned!
    for i in 0..5u32 {
        let key = TextureRef::ImagePath(format!("Picture/f1_{i}.png"));
        cache.insert(key.clone(), i, one_mib, 1);
        assert!(cache.touch_for_frame(&key, 1));
    }
    assert!(cache.evict_cold_below(1).is_empty());
    assert_eq!(cache.stats().evictions, 0);

    // Frame 2: touch only `f1_4` + insert `f2_0` (1 MiB).
    // Total is 6.75 MiB + 4 B vs 4 MiB budget -> stops evicting right after `f1_0..f1_2`
    // (3.75 MiB + 4 B <= 4 MiB), keeping `f1_3` warm until another 1 MiB upload pushes over budget.
    let f1_4 = TextureRef::ImagePath("Picture/f1_4.png".into());
    assert!(cache.touch_for_frame(&f1_4, 2));
    cache.insert(
        TextureRef::ImagePath("Picture/f2_0.png".into()),
        20,
        one_mib,
        2,
    );
    let evicted = cache.evict_cold_below(2);
    assert_eq!(
        evicted,
        vec![
            TextureRef::ImagePath("Picture/f1_0.png".into()),
            TextureRef::ImagePath("Picture/f1_1.png".into()),
            TextureRef::ImagePath("Picture/f1_2.png".into()),
        ]
    );
    assert!(cache.stats().resident_bytes <= four_mib);
    assert!(cache.contains_key(&TextureRef::ImagePath("Picture/f1_3.png".into())));

    // Adding `f2_1` (1 MiB) on Frame 2 pushes total to 4.75 MiB + 4 B -> evicts `f1_3`.
    cache.insert(
        TextureRef::ImagePath("Picture/f2_1.png".into()),
        21,
        one_mib,
        2,
    );
    let evicted2 = cache.evict_cold_below(2);
    assert_eq!(
        evicted2,
        vec![TextureRef::ImagePath("Picture/f1_3.png".into())]
    );
    assert!(cache.stats().resident_bytes <= four_mib);
    assert_eq!(cache.stats().evictions, 4);
    // Protected runtime textures remain resident untouched.
    assert!(cache.contains_key(&TextureRef::SolidWhite));
    assert!(cache.contains_key(&TextureRef::ScreenCapture { capture_id: 99 }));
    assert!(cache.contains_key(&TextureRef::DynamicRgba { image_id: 7 }));
    assert!(cache.contains_key(&f1_4));
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_compositor_4mib_budget_alternates_16mib_static_textures_and_reuploads_cleanly() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let budget = 4 * 1024 * 1024; // 4 MiB
    let mut compositor =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, [64, 48]);
    compositor.set_max_texture_cache_bytes(budget);
    assert_eq!(compositor.max_texture_cache_bytes(), budget);

    // 16 distinct static textures × 1 MiB (512×512×4) = 16 MiB total (> 4× the 4 MiB budget).
    let mut palette_rgba: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut sw_store = SoftwareTextureStore::new();
    for idx in 0..16u8 {
        let name = format!("Picture/chunk_{idx:02}.png");
        let color = [
            idx.wrapping_mul(15).saturating_add(16),
            240u8.saturating_sub(idx.wrapping_mul(12)),
            idx.wrapping_mul(29).wrapping_add(40),
            255,
        ];
        let rgba = solid_rgba(512, 512, color);
        sw_store.insert_image(
            name.clone(),
            SoftwareTexture::new(512, 512, rgba.clone()).unwrap(),
        );
        palette_rgba.insert(name, rgba);
    }

    let sw_renderer = SoftwareRenderer::new();

    // Alternate batches of 3 textures (3 MiB active < 4 MiB budget) across 8 frames, then loop back
    // to already-evicted early textures to verify seamless re-upload + pixel-exact output!
    let batches: [[u8; 3]; 8] = [
        [0, 1, 2],
        [3, 4, 5],
        [6, 7, 8],
        [9, 10, 11],
        [12, 13, 14],
        [15, 0, 1],
        [2, 3, 4],
        [0, 5, 10],
    ];
    for (frame_idx, ids) in batches.iter().enumerate() {
        let mut scene = RenderScene::new(64, 48);
        for (slot, &id) in ids.iter().enumerate() {
            let name = format!("Picture/chunk_{id:02}.png");
            let key = TextureRef::ImagePath(name.clone());
            if compositor.texture_dimensions(&key).is_none() {
                compositor.upload_rgba_texture(
                    &device,
                    &queue,
                    key.clone(),
                    512,
                    512,
                    &palette_rgba[&name],
                );
            }
            scene.quads.push(quad_rect(
                RenderLayer::UiPicture(100_000 + slot as i32),
                key,
                [(slot as f32) * 20.0 + 2.0, 8.0, 18.0, 32.0],
            ));
        }

        let gpu_rgba = render_and_readback_gpu(&device, &queue, &mut compositor, &scene);
        let sw_surface = sw_renderer.render_scene(&scene, &sw_store).unwrap();
        assert_rgba_matches(
            &format!("lru_16mib_frame_{frame_idx}"),
            &gpu_rgba,
            &sw_surface.rgba,
            1,
        );

        let stats = compositor.texture_cache_stats();
        assert!(
            stats.resident_bytes <= budget,
            "frame {frame_idx}: resident_bytes {} exceeded 4 MiB budget {}",
            stats.resident_bytes,
            budget
        );
    }

    let final_stats = compositor.texture_cache_stats();
    assert!(
        final_stats.evictions >= 12,
        "expected >= 12 cold LRU evictions across 16 MiB churn, got {final_stats:?}"
    );
    assert!(final_stats.hits > 0);

    // Single-frame overshoot (5 MiB active in one frame > 4 MiB budget): must finish rendering
    // without evicting active-frame textures, then shrink back <= 4 MiB on the next 1 MiB frame.
    let mut big_scene = RenderScene::new(64, 48);
    for id in 0..5u8 {
        let name = format!("Picture/chunk_{id:02}.png");
        let key = TextureRef::ImagePath(name.clone());
        if compositor.texture_dimensions(&key).is_none() {
            compositor.upload_rgba_texture(
                &device,
                &queue,
                key.clone(),
                512,
                512,
                &palette_rgba[&name],
            );
        }
        big_scene.quads.push(quad_rect(
            RenderLayer::UiPicture(100_010 + i32::from(id)),
            key,
            [f32::from(id) * 12.0, 4.0, 10.0, 40.0],
        ));
    }
    let big_gpu = render_and_readback_gpu(&device, &queue, &mut compositor, &big_scene);
    let big_sw = sw_renderer.render_scene(&big_scene, &sw_store).unwrap();
    assert_rgba_matches("lru_single_frame_overshoot_5mib", &big_gpu, &big_sw.rgba, 1);
    assert!(compositor.texture_cache_stats().resident_bytes >= 5 * 1024 * 1024);

    // Next small frame (1 MiB) immediately evicts cold overshoot textures back within 4 MiB.
    let small_key = TextureRef::ImagePath("Picture/chunk_15.png".into());
    if compositor.texture_dimensions(&small_key).is_none() {
        compositor.upload_rgba_texture(
            &device,
            &queue,
            small_key.clone(),
            512,
            512,
            &palette_rgba["Picture/chunk_15.png"],
        );
    }
    let mut small_scene = RenderScene::new(64, 48);
    small_scene.quads.push(quad_rect(
        RenderLayer::UiPicture(100_000),
        small_key,
        [4.0, 4.0, 56.0, 40.0],
    ));
    let _ = render_and_readback_gpu(&device, &queue, &mut compositor, &small_scene);
    assert!(compositor.texture_cache_stats().resident_bytes <= budget);
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_compositor_eviction_pressure_preserves_screen_capture_and_dynamic_rgba_pixel_exact() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let budget = 4 * 1024 * 1024;
    let mut compositor =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, [64, 48]);
    compositor.set_max_texture_cache_bytes(budget);

    let sw_renderer = SoftwareRenderer::new();
    let mut sw_store = SoftwareTextureStore::new();

    // Frame 1: render a distinctive scene and freeze it as `ScreenCapture { capture_id: 1 }`.
    let base_key = TextureRef::ImagePath("Picture/capture_src.png".into());
    let base_rgba = solid_rgba(64, 48, [40, 180, 220, 255]);
    compositor.upload_rgba_texture(&device, &queue, base_key.clone(), 64, 48, &base_rgba);
    sw_store.insert_image(
        "Picture/capture_src.png",
        SoftwareTexture::new(64, 48, base_rgba).unwrap(),
    );

    let mut cap_src_scene = RenderScene::new(64, 48);
    cap_src_scene.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        base_key,
        [0.0, 0.0, 64.0, 48.0],
    ));
    {
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("capture materialize"),
        });
        compositor
            .encode_scene_offscreen_only(&device, &queue, &mut enc, &cap_src_scene)
            .unwrap();
        compositor.capture_current_offscreen(&device, &mut enc, 1);
        queue.submit(std::iter::once(enc.finish()));
    }
    let sw_cap_surf = sw_renderer.render_scene(&cap_src_scene, &sw_store).unwrap();
    sw_store.insert_capture(1, sw_cap_surf.to_texture());

    // Upload a live DynamicRgba image and Video frame (both non-evictable).
    let dyn_img = DynamicRgbaImage {
        width: 16,
        height: 16,
        rgba: solid_rgba(16, 16, [250, 90, 30, 255]),
    };
    let mut dyn_map = BTreeMap::new();
    dyn_map.insert(7u64, dyn_img.clone());
    compositor
        .sync_dynamic_images(&device, &queue, &dyn_map)
        .unwrap();
    let video_key = TextureRef::Video {
        picture_id: 9,
        frame_index: 1,
    };
    let video_rgba = solid_rgba(16, 16, [80, 240, 110, 255]);
    compositor.upload_rgba_texture(&device, &queue, video_key.clone(), 16, 16, &video_rgba);
    sw_store.insert(
        video_key.clone(),
        SoftwareTexture::new(16, 16, video_rgba).unwrap(),
    );

    // Churn 16 MiB (16 × 1 MiB) of static textures across intermediate frames WITHOUT referencing
    // `ScreenCapture { 1 }` or `Video { 9 }` — they must NEVER be evicted into black boxes!
    for i in 0..16u8 {
        let churn_key = TextureRef::ImagePath(format!("Picture/churn_{i:02}.png"));
        let rgba = solid_rgba(512, 512, [i * 14, 50, 200, 255]);
        compositor.upload_rgba_texture(&device, &queue, churn_key.clone(), 512, 512, &rgba);
        let mut s = RenderScene::new(64, 48);
        s.dynamic_images = dyn_map.clone();
        s.quads.push(quad_rect(
            RenderLayer::UiPicture(100_000),
            churn_key,
            [0.0, 0.0, 64.0, 48.0],
        ));
        let _ = render_and_readback_gpu(&device, &queue, &mut compositor, &s);
    }

    assert!(
        compositor
            .texture_dimensions(&TextureRef::ScreenCapture { capture_id: 1 })
            .is_some(),
        "ScreenCapture must remain resident under 16 MiB LRU churn"
    );
    assert!(
        compositor
            .texture_dimensions(&TextureRef::DynamicRgba { image_id: 7 })
            .is_some(),
        "DynamicRgba must remain resident under 16 MiB LRU churn"
    );
    assert!(
        compositor.texture_dimensions(&video_key).is_some(),
        "Video frame must remain resident under 16 MiB LRU churn"
    );
    assert!(compositor.texture_cache_stats().evictions >= 10);

    // Render composite scene combining preserved ScreenCapture + DynamicRgba + Video and verify
    // pixel-exact parity with SoftwareRenderer.
    let mut final_scene = RenderScene::new(64, 48);
    final_scene.dynamic_images = dyn_map;
    final_scene.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        TextureRef::ScreenCapture { capture_id: 1 },
        [0.0, 0.0, 64.0, 48.0],
    ));
    final_scene.quads.push(quad_rect(
        RenderLayer::UiPicture(100_001),
        TextureRef::DynamicRgba { image_id: 7 },
        [8.0, 8.0, 16.0, 16.0],
    ));
    final_scene.quads.push(quad_rect(
        RenderLayer::UiPicture(100_002),
        video_key,
        [36.0, 20.0, 16.0, 16.0],
    ));

    let gpu_rgba = render_and_readback_gpu(&device, &queue, &mut compositor, &final_scene);
    let sw_surface = sw_renderer.render_scene(&final_scene, &sw_store).unwrap();
    assert_rgba_matches(
        "lru_protected_capture_dynamic_video",
        &gpu_rgba,
        &sw_surface.rgba,
        1,
    );
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_device_health_and_live_device_loss_rebuild_renders_identical_scene() {
    // 1. Truncation & uncaptured error tracking on UTF-8 multibyte strings.
    let long_err = "日本語GPUエラー".repeat(40);
    let truncated = truncate_gpu_error(&long_err);
    assert!(truncated.len() <= 259);
    assert!(truncated.ends_with("..."));

    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };

    let mut scene = RenderScene::new(64, 48);
    let key = TextureRef::ImagePath("Picture/recover_hero.png".into());
    let hero_rgba = solid_rgba(32, 32, [230, 60, 140, 255]);
    scene.dynamic_images.insert(
        5,
        DynamicRgbaImage {
            width: 8,
            height: 8,
            rgba: solid_rgba(8, 8, [30, 220, 180, 255]),
        },
    );
    scene.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        key.clone(),
        [4.0, 4.0, 32.0, 32.0],
    ));
    scene.quads.push(quad_rect(
        RenderLayer::UiPicture(100_005),
        TextureRef::DynamicRgba { image_id: 5 },
        [44.0, 24.0, 16.0, 16.0],
    ));

    let mut sw_store = SoftwareTextureStore::new();
    sw_store.insert_image(
        "Picture/recover_hero.png",
        SoftwareTexture::new(32, 32, hero_rgba.clone()).unwrap(),
    );
    let sw_expected = SoftwareRenderer::new()
        .render_scene(&scene, &sw_store)
        .unwrap();

    // 2. First device lifecycle: attach health callbacks, render, simulate device loss, drop cleanly.
    let (dev1, queue1) = request_test_device(&adapter);
    let health1 = GpuDeviceHealth::new();
    health1.attach_to_device(&dev1);
    health1.record_uncaptured_error("simulated validation warning");
    assert_eq!(health1.uncaptured_error_count(), 1);
    assert_eq!(
        health1.take_uncaptured_error().as_deref(),
        Some("simulated validation warning")
    );
    assert!(health1.take_uncaptured_error().is_none());

    let mut comp1 = WgpuCompositor::new(&dev1, &queue1, wgpu::TextureFormat::Rgba8Unorm, [64, 48]);
    comp1.upload_rgba_texture(&dev1, &queue1, key.clone(), 32, 32, &hero_rgba);
    let before_rgba = render_and_readback_gpu(&dev1, &queue1, &mut comp1, &scene);
    assert_rgba_matches("before_device_loss", &before_rgba, &sw_expected.rgba, 1);

    // Simulate device loss and drop old compositor + device cleanly.
    health1.simulate_device_lost("simulated Vulkan TDR reset");
    assert!(health1.is_device_lost());
    assert!(
        health1
            .last_error()
            .as_deref()
            .is_some_and(|m| m.contains("simulated Vulkan TDR reset"))
    );
    health1.mark_intentional_destroy();
    drop(comp1);
    drop(queue1);
    dev1.destroy();
    drop(dev1);

    // 3. Rebuilt fresh device + compositor on the same adapter renders identical pixels with zero
    //    stale handles and a clean health handle unaffected by the old device's teardown.
    let (dev2, queue2) = request_test_device(&adapter);
    let health2 = GpuDeviceHealth::new();
    health2.attach_to_device(&dev2);
    let mut comp2 = WgpuCompositor::new(&dev2, &queue2, wgpu::TextureFormat::Rgba8Unorm, [64, 48]);
    comp2.upload_rgba_texture(&dev2, &queue2, key, 32, 32, &hero_rgba);
    let after_rgba = render_and_readback_gpu(&dev2, &queue2, &mut comp2, &scene);
    assert!(!health2.is_device_lost());
    assert_rgba_matches("after_device_rebuild", &after_rgba, &sw_expected.rgba, 1);
    assert_eq!(before_rgba, after_rgba);
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_compositor_pin_scene_textures_protects_older_resident_texture_during_upload_burst() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let budget = 4 * 1024 * 1024; // 4 MiB
    let mut compositor =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, [64, 48]);
    compositor.set_max_texture_cache_bytes(budget);

    let mut sw_store = SoftwareTextureStore::new();
    let make_tex = |name: &str, rgba: [u8; 4], sw: &mut SoftwareTextureStore| {
        let key = TextureRef::ImagePath(name.into());
        let data = solid_rgba(512, 512, rgba); // 1 MiB
        sw.insert(
            key.clone(),
            SoftwareTexture {
                width: 512,
                height: 512,
                rgba: data.clone(),
            },
        );
        (key, data)
    };

    let (t0, t0_rgba) = make_tex(
        "Picture/reused_from_n_minus_2.png",
        [220, 40, 40, 255],
        &mut sw_store,
    );
    let (t_old, t_old_rgba) = make_tex(
        "Picture/cold_from_n_minus_2.png",
        [40, 40, 220, 255],
        &mut sw_store,
    );
    let (t1, t1_rgba) = make_tex(
        "Picture/frame_n_minus_1.png",
        [40, 200, 80, 255],
        &mut sw_store,
    );

    // Frame 1 (N-2): upload and render `t0` + `t_old` (2 MiB <= 4 MiB budget).
    compositor.upload_rgba_texture(&device, &queue, t0.clone(), 512, 512, &t0_rgba);
    compositor.upload_rgba_texture(&device, &queue, t_old.clone(), 512, 512, &t_old_rgba);
    let mut f1 = RenderScene::new(64, 48);
    f1.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        t0.clone(),
        [0.0, 0.0, 32.0, 48.0],
    ));
    f1.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        t_old.clone(),
        [32.0, 0.0, 32.0, 48.0],
    ));
    let _ = render_and_readback_gpu(&device, &queue, &mut compositor, &f1);

    // Frame 2 (N-1): upload and render `t1` only. Total is 3 MiB <= 4 MiB so both `t0` and `t_old`
    // remain resident with `last_used_frame == 1 < frame_generation == 2`.
    compositor.upload_rgba_texture(&device, &queue, t1.clone(), 512, 512, &t1_rgba);
    let mut f2 = RenderScene::new(64, 48);
    f2.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        t1.clone(),
        [0.0, 0.0, 64.0, 48.0],
    ));
    let _ = render_and_readback_gpu(&device, &queue, &mut compositor, &f2);
    assert!(compositor.texture_dimensions(&t0).is_some());
    assert!(compositor.texture_dimensions(&t_old).is_some());

    // Frame 3 (N): reuses `t0` (from N-2) alongside 4 new 1 MiB textures `burst_0..3` (5 MiB > 4 MiB).
    let mut f3 = RenderScene::new(64, 48);
    f3.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        t0.clone(),
        [0.0, 0.0, 16.0, 48.0],
    ));
    let mut burst = Vec::new();
    for i in 0..4u8 {
        let (k, data) = make_tex(
            &format!("Picture/burst_{i}.png"),
            [50 + i * 45, 180 - i * 30, 80 + i * 35, 255],
            &mut sw_store,
        );
        f3.quads.push(quad_rect(
            RenderLayer::UiPicture(i32::from(i) + 1),
            k.clone(),
            [16.0 + f32::from(i) * 12.0, 0.0, 12.0, 48.0],
        ));
        burst.push((k, data));
    }

    // Pin active scene BEFORE the upload burst (exact contract of `prepare_scene_textures`).
    compositor.pin_scene_textures(&f3);
    for (k, data) in burst {
        compositor.upload_rgba_texture(&device, &queue, k, 512, 512, &data);
    }
    // Upload burst exceeded 4 MiB -> cold `t_old` (last_used_frame == 1) was evicted mid-burst,
    // while pinned `t0` (also from N-2) survived untouched for `encode_scene`.
    assert!(compositor.texture_dimensions(&t_old).is_none());
    assert!(compositor.texture_dimensions(&t0).is_some());

    let gpu_f3 = render_and_readback_gpu(&device, &queue, &mut compositor, &f3);
    let sw_f3 = SoftwareRenderer::new()
        .render_scene(&f3, &sw_store)
        .unwrap_or_else(|e| panic!("software render failed: {e}"))
        .rgba;
    assert_rgba_matches(
        "pin_scene_textures_n_minus_2_reuse_burst",
        &gpu_f3,
        &sw_f3,
        1,
    );
    // At end of Frame 3, `t1` (last_used_frame == 2 < 3) was also evicted while active 5 MiB stay pinned.
    assert!(compositor.texture_dimensions(&t1).is_none());
    assert!(compositor.texture_dimensions(&t0).is_some());
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn texture_cache_secondary_lru_and_video_indices_maintain_exact_invariants() {
    let one_mib = 1024 * 1024;
    let mut cache: GpuTextureCache<u32> = GpuTextureCache::new(4 * one_mib);
    assert!(cache.invariants_hold());

    // 1. Insert mix of standalone evictable, atlas (byte_size == 0), protected, and Video entries.
    let img_a = TextureRef::ImagePath("Picture/idx_a.png".into());
    let img_b = TextureRef::ImagePath("Picture/idx_b.png".into());
    let img_c = TextureRef::ImagePath("Picture/idx_c.png".into());
    let atlas_glyph = TextureRef::ImagePath("Picture/atlas_zero_bytes.png".into());
    let vid_p1_f1 = TextureRef::Video {
        picture_id: 1,
        frame_index: 1,
    };
    let vid_p1_f2 = TextureRef::Video {
        picture_id: 1,
        frame_index: 2,
    };
    let vid_p2_f1 = TextureRef::Video {
        picture_id: 2,
        frame_index: 1,
    };

    cache.insert(TextureRef::SolidWhite, 0, 4, 0);
    cache.insert(img_a.clone(), 1, one_mib, 1);
    cache.insert(img_b.clone(), 2, one_mib, 1);
    cache.insert(img_c.clone(), 3, one_mib, 2);
    cache.insert(atlas_glyph.clone(), 4, 0, 1); // atlas-backed -> NOT in evictable_lru!
    cache.insert(vid_p1_f1.clone(), 10, 512 * 1024, 1);
    cache.insert(vid_p1_f2.clone(), 11, 512 * 1024, 2);
    cache.insert(vid_p2_f1.clone(), 20, 512 * 1024, 2);
    assert!(cache.invariants_hold());
    assert_eq!(cache.evictable_lru_len(), 3); // only img_a, img_b, img_c
    assert_eq!(cache.video_index_len(), 3);
    assert_eq!(cache.get_video_for_picture(1), Some(&11)); // latest frame_index = 2
    assert_eq!(
        cache.video_keys_for_picture(1),
        vec![vid_p1_f1.clone(), vid_p1_f2.clone()]
    );
    assert_eq!(cache.all_video_keys().len(), 3);

    // 2. Video fallback touch via stale frame_index updates latest entry in O(log N) without scan.
    assert!(cache.touch_for_frame(
        &TextureRef::Video {
            picture_id: 1,
            frame_index: 999,
        },
        5
    ));
    assert!(cache.invariants_hold());

    // 3. Touch `img_a` to frame 3 -> `img_b` (frame 1) becomes oldest cold victim, then `img_c` (frame 2).
    assert!(cache.touch_for_frame(&img_a, 3));
    assert!(cache.invariants_hold());

    // 4. Transition `atlas_glyph` byte_size 0 -> 1 MiB (promotion to standalone) adds it to evictable_lru,
    //    and transitioning `img_c` byte_size 1 MiB -> 0 removes it from evictable_lru.
    cache.insert(atlas_glyph.clone(), 40, one_mib, 1);
    assert_eq!(cache.evictable_lru_len(), 4);
    assert!(cache.invariants_hold());
    cache.insert(img_c.clone(), 30, 0, 2);
    assert_eq!(cache.evictable_lru_len(), 3);
    assert!(cache.invariants_hold());

    // 5. `evict_cold_below_target` pops directly from front of `evictable_lru` in strict LRU order,
    //    terminating immediately once `frame >= min_pinned_frame` (never touching frame-3 `img_a`!).
    let evicted = cache.evict_cold_below_target(3, one_mib);
    assert_eq!(evicted, vec![img_b.clone(), atlas_glyph.clone()]);
    assert!(cache.contains_key(&img_a));
    assert!(cache.contains_key(&img_c)); // byte_size == 0 atlas entry untouched
    assert!(cache.contains_key(&TextureRef::SolidWhite));
    assert_eq!(cache.evictable_lru_len(), 1);
    assert!(cache.invariants_hold());

    // 6. `retain`, `evict_keys`, and `remove` keep both secondary indices strictly consistent.
    cache.retain(|k, _| !matches!(k, TextureRef::Video { picture_id: 2, .. }));
    assert_eq!(cache.video_index_len(), 2);
    assert!(cache.invariants_hold());
    assert_eq!(cache.evict_keys(&[img_a.clone(), img_c]), 2);
    assert_eq!(cache.evictable_lru_len(), 0);
    assert!(cache.invariants_hold());
    assert_eq!(cache.remove(&vid_p1_f2), Some(11));
    assert_eq!(cache.get_video_for_picture(1), Some(&10));
    assert_eq!(cache.remove(&vid_p1_f1), Some(10));
    assert_eq!(cache.get_video_for_picture(1), None);
    assert_eq!(cache.video_index_len(), 0);
    assert!(cache.invariants_hold());
}
