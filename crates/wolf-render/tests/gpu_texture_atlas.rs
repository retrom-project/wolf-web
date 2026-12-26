//! Dynamic shelf texture atlas verification suite (Task 4A):
//! - Admission rules, `1px` clamped gutter, and affine UV mapping
//! - 100 distinct small glyph/UI quads packing into 1 atlas page & merging into 1 instanced draw call
//! - Adjacent contrasting glyphs under `Linear` filtering + rotation/scale/mirroring with zero bleeding
//! - Frame-boundary cold-page reset and mixed cold+active GPU compaction respecting the 4-page / 64 MiB cap
//! - Exact interop with conversion filters, `ScreenMask`, `TransitionKind::Mask`, and out-of-unit UVs.

#![allow(clippy::print_stderr)]

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::future::Future;
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::sync::Arc;
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::task::{Context, Poll, Waker};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, GradientAxis, GradientSpec, PictureFilter,
    QuadGeometry, RenderLayer, RenderScene, ScreenMaskOp, TextureRef, TransitionKind,
    TransitionState, UvRect,
};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_render::software::{SoftwareRenderer, SoftwareTexture, SoftwareTextureStore};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_render::wgpu_backend::{
    ATLAS_GUTTER_PX, ATLAS_MAX_TEXTURE_DIM, AtlasPlacement, DEFAULT_ATLAS_PAGE_SIZE,
    DEFAULT_MAX_ATLAS_PAGES, WgpuCompositor, texture_is_atlas_eligible, uv_within_unit_bounds,
};

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn block_on_pinned<F: Future>(fut: F) -> F::Output {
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
    block_on_pinned(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .ok()
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn request_test_device(adapter: &wgpu::Adapter) -> (wgpu::Device, wgpu::Queue) {
    block_on_pinned(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("wolf-render atlas test device"),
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
        label: Some("atlas test output"),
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
        label: Some("atlas test encoder"),
    });
    compositor
        .encode_scene(device, queue, &mut encoder, &view, scene)
        .unwrap_or_else(|e| panic!("encode_scene failed: {e}"));

    let padded_bpr = (width * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("atlas test readback"),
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
fn assert_rgba_diff(label: &str, a: &[u8], b: &[u8], max_channel_diff: u8, max_rmse: f64) {
    assert_eq!(a.len(), b.len(), "[{label}] RGBA length mismatch");
    let mut worst = 0u8;
    let mut sum_sq = 0.0f64;
    for (idx, (pa, pb)) in a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .enumerate()
    {
        for c in 0..4 {
            let d = pa[c].abs_diff(pb[c]);
            worst = worst.max(d);
            sum_sq += f64::from(d) * f64::from(d);
            assert!(
                d <= max_channel_diff,
                "[{label}] pixel {idx} channel {c} diff {d} > {max_channel_diff}: a={pa:?} b={pb:?}"
            );
        }
    }
    let rmse = (sum_sq / a.len().max(1) as f64).sqrt();
    assert!(
        rmse <= max_rmse,
        "[{label}] RMSE {rmse:.4} > {max_rmse:.4} (max_diff={worst})"
    );
    eprintln!("[gpu_texture_atlas] {label}: max_diff={worst} rmse={rmse:.4}");
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn solid_rgba(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
    color.repeat((w as usize) * (h as usize))
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn bordered_glyph_rgba(w: u32, h: u32, border: [u8; 4], fill: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let is_border = x == 0 || y == 0 || x + 1 == w || y + 1 == h;
            out.extend_from_slice(if is_border { &border } else { &fill });
        }
    }
    out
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
fn atlas_admission_and_affine_uv_unit_invariants() {
    assert_eq!(DEFAULT_ATLAS_PAGE_SIZE, 2048);
    assert_eq!(DEFAULT_MAX_ATLAS_PAGES, 4);
    assert_eq!(ATLAS_MAX_TEXTURE_DIM, 128);
    assert_eq!(ATLAS_GUTTER_PX, 1);

    // Strict admission: <= 128x128 ImagePath, DynamicText, Gradient only.
    assert!(texture_is_atlas_eligible(
        &TextureRef::ImagePath("Picture/icon.png".into()),
        1,
        1
    ));
    assert!(texture_is_atlas_eligible(
        &TextureRef::ImagePath("Picture/tile.png".into()),
        128,
        128
    ));
    assert!(texture_is_atlas_eligible(
        &TextureRef::DynamicText {
            picture_id: 1,
            revision: 7,
        },
        64,
        24
    ));
    assert!(texture_is_atlas_eligible(
        &TextureRef::Gradient(GradientSpec {
            width: 1,
            height: 64,
            axis: GradientAxis::Vertical,
            start_rgb: [255, 0, 0],
            end_rgb: [0, 0, 255],
        }),
        1,
        64
    ));

    // Reject oversized, zero-sized, and non-atlas runtime textures.
    assert!(!texture_is_atlas_eligible(
        &TextureRef::ImagePath("Picture/wide.png".into()),
        129,
        64
    ));
    assert!(!texture_is_atlas_eligible(
        &TextureRef::ImagePath("Picture/tall.png".into()),
        64,
        129
    ));
    assert!(!texture_is_atlas_eligible(
        &TextureRef::ImagePath("Picture/zero.png".into()),
        0,
        32
    ));
    assert!(!texture_is_atlas_eligible(&TextureRef::SolidWhite, 1, 1));
    assert!(!texture_is_atlas_eligible(
        &TextureRef::Video {
            picture_id: 1,
            frame_index: 1,
        },
        64,
        64
    ));
    assert!(!texture_is_atlas_eligible(
        &TextureRef::ScreenCapture { capture_id: 1 },
        64,
        64
    ));
    assert!(!texture_is_atlas_eligible(
        &TextureRef::MapCapture { capture_id: 1 },
        64,
        64
    ));
    assert!(!texture_is_atlas_eligible(
        &TextureRef::DynamicRgba { image_id: 1 },
        32,
        32
    ));

    // Unit UV bounds check (including mirrored UVs) vs out-of-range ClampToEdge UVs.
    assert!(uv_within_unit_bounds(UvRect::FULL));
    assert!(uv_within_unit_bounds(UvRect {
        u_min: 1.0,
        v_min: 0.25,
        u_max: 0.0,
        v_max: 0.75,
    }));
    assert!(!uv_within_unit_bounds(UvRect {
        u_min: -0.25,
        v_min: 0.0,
        u_max: 1.0,
        v_max: 1.0,
    }));
    assert!(!uv_within_unit_bounds(UvRect {
        u_min: 0.0,
        v_min: 0.0,
        u_max: 1.5,
        v_max: 1.0,
    }));

    // Affine UV mapping precision on a 2048x2048 page.
    let pl = AtlasPlacement {
        page_index: 0,
        content_x: 17,
        content_y: 33,
        width: 32,
        height: 16,
        page_size: 2048,
    };
    let full = pl.map_uv(UvRect::FULL);
    assert!((full[0] - 17.0 / 2048.0).abs() < 1e-7);
    assert!((full[1] - 33.0 / 2048.0).abs() < 1e-7);
    assert!((full[2] - 49.0 / 2048.0).abs() < 1e-7);
    assert!((full[3] - 49.0 / 2048.0).abs() < 1e-7);

    let mirrored_half = pl.map_uv(UvRect {
        u_min: 1.0,
        v_min: 0.5,
        u_max: 0.5,
        v_max: 1.0,
    });
    assert!((mirrored_half[0] - 49.0 / 2048.0).abs() < 1e-7);
    assert!((mirrored_half[1] - 41.0 / 2048.0).abs() < 1e-7);
    assert!((mirrored_half[2] - 33.0 / 2048.0).abs() < 1e-7);
    assert!((mirrored_half[3] - 49.0 / 2048.0).abs() < 1e-7);
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_atlas_100_distinct_small_glyphs_merge_into_single_instanced_draw_call() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let viewport = [320, 240];

    let mut comp_atlas =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    assert!(comp_atlas.atlas_enabled());

    let mut comp_no_atlas =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    comp_no_atlas.set_atlas_enabled(false);
    assert!(!comp_no_atlas.atlas_enabled());

    let mut sw_store = SoftwareTextureStore::new();
    let mut scene = RenderScene::new(viewport[0], viewport[1]);

    // 100 consecutive distinct small glyph/UI textures (<= 128x128), mixing DynamicText & ImagePath.
    for i in 0..100u32 {
        let w = match i % 4 {
            0 => 16,
            1 => 24,
            2 => 32,
            _ => 48,
        };
        let h = match i % 3 {
            0 => 16,
            1 => 20,
            _ => 24,
        };
        let key = if i % 2 == 0 {
            TextureRef::DynamicText {
                picture_id: 1000 + i as i32,
                revision: u64::from(i) + 1,
            }
        } else {
            TextureRef::ImagePath(format!("Picture/ui_glyph_{i:03}.png"))
        };
        let border = [
            ((i * 37 + 40) % 256) as u8,
            ((i * 73 + 90) % 256) as u8,
            ((i * 113 + 130) % 256) as u8,
            255,
        ];
        let fill = [
            ((i * 19 + 20) % 256) as u8,
            ((i * 53 + 60) % 256) as u8,
            ((i * 97 + 180) % 256) as u8,
            220,
        ];
        let rgba = bordered_glyph_rgba(w, h, border, fill);
        comp_atlas.upload_rgba_texture(&device, &queue, key.clone(), w, h, &rgba);
        comp_no_atlas.upload_rgba_texture(&device, &queue, key.clone(), w, h, &rgba);
        sw_store.insert(
            key.clone(),
            SoftwareTexture {
                width: w,
                height: h,
                rgba,
            },
        );

        let col = i % 10;
        let row = i / 10;
        // Draw each glyph at its native 1:1 dimensions (WOLF dialogue glyphs & UI icons) so all
        // 100 distinct small textures share identical sampler/blend state and merge into 1 batch.
        scene.quads.push(quad_rect(
            RenderLayer::UiPicture(i as i32 + 1),
            key,
            [(col * 32) as f32, (row * 24) as f32, w as f32, h as f32],
        ));
    }

    let atlas_rgba = render_and_readback_gpu(&device, &queue, &mut comp_atlas, &scene);
    let no_atlas_rgba = render_and_readback_gpu(&device, &queue, &mut comp_no_atlas, &scene);
    let sw_rgba = SoftwareRenderer::new()
        .render_scene(&scene, &sw_store)
        .unwrap_or_else(|e| panic!("software render failed: {e}"))
        .rgba;

    let atlas_stats = comp_atlas.atlas_stats();
    assert_eq!(atlas_stats.allocated_pages, 1);
    assert_eq!(atlas_stats.packed_entries, 100);
    assert_eq!(atlas_stats.last_frame_batches, 1);
    assert_eq!(atlas_stats.last_frame_atlas_batches, 1);
    assert_eq!(atlas_stats.last_frame_atlas_instances, 100);
    assert_eq!(
        atlas_stats.resident_bytes,
        (DEFAULT_ATLAS_PAGE_SIZE as usize) * (DEFAULT_ATLAS_PAGE_SIZE as usize) * 4
    );
    // Atlas page VRAM is accounted directly in `texture_cache_stats().resident_bytes` without double-counting.
    let cache_stats = comp_atlas.texture_cache_stats();
    assert_eq!(cache_stats.resident_entries, 101); // 100 glyphs + SolidWhite
    assert_eq!(cache_stats.resident_bytes, atlas_stats.resident_bytes + 4);

    let no_atlas_stats = comp_no_atlas.atlas_stats();
    assert_eq!(no_atlas_stats.allocated_pages, 0);
    assert_eq!(no_atlas_stats.last_frame_batches, 100);
    assert_eq!(no_atlas_stats.last_frame_atlas_batches, 0);

    assert_rgba_diff(
        "100_glyphs_atlas_vs_no_atlas",
        &atlas_rgba,
        &no_atlas_rgba,
        0,
        0.0,
    );
    assert_rgba_diff(
        "100_glyphs_atlas_vs_software",
        &atlas_rgba,
        &sw_rgba,
        1,
        0.5,
    );
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_atlas_adjacent_contrasting_glyphs_under_linear_rotation_and_scale_zero_bleed() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let viewport = [256, 160];

    let mut comp_atlas =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    let mut comp_no_atlas =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    comp_no_atlas.set_atlas_enabled(false);

    let mut sw_store = SoftwareTextureStore::new();
    // Pack violently contrasting solid & bordered 32x32 glyphs adjacently in the same shelf row.
    let palettes: [(&str, [u8; 4], [u8; 4]); 6] = [
        (
            "Picture/bleed_magenta.png",
            [255, 0, 255, 255],
            [255, 0, 255, 255],
        ),
        (
            "Picture/bleed_cyan.png",
            [0, 255, 255, 255],
            [0, 255, 255, 255],
        ),
        (
            "Picture/bleed_yellow.png",
            [255, 255, 0, 255],
            [255, 255, 0, 255],
        ),
        (
            "Picture/bleed_green.png",
            [0, 255, 0, 255],
            [10, 120, 10, 255],
        ),
        (
            "Picture/bleed_white_frame.png",
            [255, 255, 255, 255],
            [20, 30, 80, 255],
        ),
        (
            "Picture/bleed_red_clear.png",
            [255, 20, 20, 255],
            [0, 0, 0, 0],
        ),
    ];

    let mut keys = Vec::new();
    for &(name, border, fill) in &palettes {
        let key = TextureRef::ImagePath(name.into());
        let rgba = bordered_glyph_rgba(32, 32, border, fill);
        comp_atlas.upload_rgba_texture(&device, &queue, key.clone(), 32, 32, &rgba);
        comp_no_atlas.upload_rgba_texture(&device, &queue, key.clone(), 32, 32, &rgba);
        sw_store.insert(
            key.clone(),
            SoftwareTexture {
                width: 32,
                height: 32,
                rgba,
            },
        );
        keys.push(key);
    }

    // Enable `smooth_scaling` so scaled/rotated quads force hardware `Linear` filtering.
    let mut scene = RenderScene::new(viewport[0], viewport[1]);
    scene.smooth_scaling = true;

    // 1. Upscaled 1.73x + rotated contrasting adjacent glyphs.
    let angles = [
        17.0_f32.to_radians(),
        -33.0_f32.to_radians(),
        45.0_f32.to_radians(),
    ];
    for (i, &angle) in angles.iter().enumerate() {
        let mut q = quad_rect(
            RenderLayer::UiPicture(i as i32 + 1),
            keys[i].clone(),
            [14.0 + i as f32 * 82.0, 14.0, 55.36, 55.36],
        );
        q.rotation = angle;
        scene.quads.push(q);
    }

    // 2. Downscaled 0.63x + mirrored UVs + rotated 127 deg.
    let mut q_mirror = quad_rect(
        RenderLayer::UiPicture(4),
        keys[3].clone(),
        [24.0, 102.0, 20.16, 20.16],
    );
    q_mirror.uv = UvRect {
        u_min: 1.0,
        v_min: 0.0,
        u_max: 0.0,
        v_max: 1.0,
    };
    q_mirror.rotation = 127.0_f32.to_radians();
    scene.quads.push(q_mirror);

    // 3. FreeCorners trapezoid with high-contrast white border and transparent interior neighbor.
    scene.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(5),
        texture: keys[4].clone(),
        uv: UvRect::FULL,
        geometry: QuadGeometry::FreeCorners([
            [92.0, 96.0],
            [156.0, 102.0],
            [148.0, 148.0],
            [86.0, 142.0],
        ]),
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    scene.quads.push(quad_rect(
        RenderLayer::UiPicture(6),
        keys[5].clone(),
        [182.0, 96.0, 52.0, 52.0],
    ));

    let atlas_rgba = render_and_readback_gpu(&device, &queue, &mut comp_atlas, &scene);
    let no_atlas_rgba = render_and_readback_gpu(&device, &queue, &mut comp_no_atlas, &scene);
    let sw_rgba = SoftwareRenderer::new()
        .render_scene(&scene, &sw_store)
        .unwrap_or_else(|e| panic!("software render failed: {e}"))
        .rgba;

    let stats = comp_atlas.atlas_stats();
    assert_eq!(stats.allocated_pages, 1);
    assert_eq!(stats.last_frame_batches, 1);
    assert_eq!(stats.last_frame_atlas_batches, 1);
    assert_eq!(stats.last_frame_atlas_instances, 6);

    // Zero edge bleed: pixel-identical (`max_diff == 0`) to standalone `ClampToEdge` textures!
    assert_rgba_diff(
        "linear_rotated_atlas_vs_no_atlas",
        &atlas_rgba,
        &no_atlas_rgba,
        0,
        0.0,
    );
    // And tight parity with CPU `SoftwareRenderer` across rotated bilinear edges.
    assert_rgba_diff(
        "linear_rotated_atlas_vs_software",
        &atlas_rgba,
        &sw_rgba,
        3,
        0.5,
    );

    // Explicitly sample pure cyan quad's interior/edge pixels: R channel must be strictly 0
    // (proving zero magenta [255,0,255] neighbor bleed across the 1px gutter!).
    let cyan_px_idx = (42 * viewport[0] as usize + 124) * 4;
    assert_eq!(
        atlas_rgba[cyan_px_idx], 0,
        "red leaked from magenta neighbor into cyan!"
    );
    assert_eq!(atlas_rgba[cyan_px_idx + 1], 255);
    assert_eq!(atlas_rgba[cyan_px_idx + 2], 255);
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_atlas_cold_page_reset_and_mixed_compaction_respect_4_page_budget_and_preserve_active() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let viewport = [96, 64];
    let max_atlas_bytes = DEFAULT_MAX_ATLAS_PAGES
        * (DEFAULT_ATLAS_PAGE_SIZE as usize)
        * (DEFAULT_ATLAS_PAGE_SIZE as usize)
        * 4;

    // Part A: Fill all 4 real 2048x2048 pages across Frames 1..4 (225 x 128x128 = 1 full page/frame).
    let mut comp = WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    let mut sw_store = SoftwareTextureStore::new();
    let mut active_f4_key = TextureRef::ImagePath("Picture/f4_active.png".into());

    for frame in 0..4u32 {
        let mut scene = RenderScene::new(viewport[0], viewport[1]);
        for i in 0..225u32 {
            let key = TextureRef::ImagePath(format!("Picture/f{frame}_tile_{i:03}.png"));
            let color = [
                ((frame * 60 + i) % 256) as u8,
                ((frame * 40 + i * 3) % 256) as u8,
                ((200u32.saturating_sub(frame * 45) + i * 5) % 256) as u8,
                255,
            ];
            let rgba = solid_rgba(128, 128, color);
            comp.upload_rgba_texture(&device, &queue, key.clone(), 128, 128, &rgba);
            if i == 0 {
                sw_store.insert(
                    key.clone(),
                    SoftwareTexture {
                        width: 128,
                        height: 128,
                        rgba,
                    },
                );
                scene.quads.push(quad_rect(
                    RenderLayer::UiPicture(1),
                    key.clone(),
                    [0.0, 0.0, 48.0, 64.0],
                ));
                if frame == 3 {
                    active_f4_key = key;
                }
            }
        }
        let gpu = render_and_readback_gpu(&device, &queue, &mut comp, &scene);
        let sw = SoftwareRenderer::new()
            .render_scene(&scene, &sw_store)
            .unwrap_or_else(|e| panic!("software render failed: {e}"))
            .rgba;
        assert_rgba_diff(&format!("cold_page_frame_{frame}"), &gpu, &sw, 0, 0.0);

        let st = comp.atlas_stats();
        assert!(st.allocated_pages <= DEFAULT_MAX_ATLAS_PAGES);
        assert!(st.resident_bytes <= max_atlas_bytes);
        assert!(comp.texture_cache_stats().resident_bytes <= comp.max_texture_cache_bytes());
    }

    // At end of Frame 4 (4/4 pages allocated), cold Pages 0..2 must have reset cleanly while
    // Frame 4's active texture on Page 3 stays resident!
    let after_f4 = comp.atlas_stats();
    assert_eq!(after_f4.allocated_pages, DEFAULT_MAX_ATLAS_PAGES);
    assert!(
        after_f4.page_resets >= 3,
        "expected >=3 cold page resets, got {}",
        after_f4.page_resets
    );
    assert!(comp.texture_dimensions(&active_f4_key).is_some());

    // Frame 5: upload 225 new 128x128 textures + keep drawing `active_f4_key` from Page 3.
    let f5_key = TextureRef::ImagePath("Picture/f5_new_000.png".into());
    let f5_rgba = solid_rgba(128, 128, [250, 120, 30, 255]);
    comp.upload_rgba_texture(&device, &queue, f5_key.clone(), 128, 128, &f5_rgba);
    sw_store.insert(
        f5_key.clone(),
        SoftwareTexture {
            width: 128,
            height: 128,
            rgba: f5_rgba,
        },
    );
    let mut f5_scene = RenderScene::new(viewport[0], viewport[1]);
    f5_scene.quads.push(quad_rect(
        RenderLayer::UiPicture(1),
        active_f4_key.clone(),
        [0.0, 0.0, 48.0, 64.0],
    ));
    f5_scene.quads.push(quad_rect(
        RenderLayer::UiPicture(2),
        f5_key,
        [48.0, 0.0, 48.0, 64.0],
    ));
    let gpu_f5 = render_and_readback_gpu(&device, &queue, &mut comp, &f5_scene);
    let sw_f5 = SoftwareRenderer::new()
        .render_scene(&f5_scene, &sw_store)
        .unwrap_or_else(|e| panic!("software render failed: {e}"))
        .rgba;
    assert_rgba_diff("cold_page_frame_5_repacked", &gpu_f5, &sw_f5, 0, 0.0);
    assert!(comp.atlas_stats().allocated_pages <= DEFAULT_MAX_ATLAS_PAGES);

    // Part B: Mixed cold+active page GPU compaction (`copy_texture_to_texture`).
    // Keep one persistent patterned `hero_glyph` active on Page 0 across every frame while
    // filling all 4 pages with cold textures until compaction fires on Page 0!
    let mut comp_mix =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    let mut comp_mix_ref =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    comp_mix_ref.set_atlas_enabled(false);

    let hero_key = TextureRef::ImagePath("Picture/persistent_hero_glyph.png".into());
    let hero_rgba = bordered_glyph_rgba(32, 32, [255, 240, 40, 255], [40, 120, 250, 255]);
    comp_mix.upload_rgba_texture(&device, &queue, hero_key.clone(), 32, 32, &hero_rgba);
    comp_mix_ref.upload_rgba_texture(&device, &queue, hero_key.clone(), 32, 32, &hero_rgba);

    // Upload 920 cold 128x128 textures across 2 frames (> 4 pages = 900 slots) so Page 0 holds
    // `hero_glyph` + 224 cold entries and the 4-page cap overflows (`needs_compaction = true`).
    let cold_rgba = solid_rgba(128, 128, [220, 20, 200, 255]);
    for i in 0..450u32 {
        let k = TextureRef::ImagePath(format!("Picture/mix_cold_a_{i:03}.png"));
        comp_mix.upload_rgba_texture(&device, &queue, k, 128, 128, &cold_rgba);
    }
    let mut hero_scene = RenderScene::new(viewport[0], viewport[1]);
    hero_scene.smooth_scaling = true;
    let mut hero_q = quad_rect(
        RenderLayer::UiPicture(1),
        hero_key.clone(),
        [16.0, 8.0, 46.5, 46.5],
    );
    hero_q.rotation = 21.0_f32.to_radians();
    hero_scene.quads.push(hero_q);
    let _ = render_and_readback_gpu(&device, &queue, &mut comp_mix, &hero_scene);

    for i in 0..470u32 {
        let k = TextureRef::ImagePath(format!("Picture/mix_cold_b_{i:03}.png"));
        comp_mix.upload_rgba_texture(&device, &queue, k, 128, 128, &cold_rgba);
    }
    let _ = render_and_readback_gpu(&device, &queue, &mut comp_mix, &hero_scene);

    // After Frame 2 boundary compaction: Page 0 evicted its cold siblings and GPU-compacted
    // `hero_glyph` (including its 1px gutter!) without dropping it or exceeding 4 pages.
    let mix_stats = comp_mix.atlas_stats();
    assert!(mix_stats.allocated_pages <= DEFAULT_MAX_ATLAS_PAGES);
    assert!(
        mix_stats.page_resets >= 1,
        "expected mixed compaction reset"
    );
    assert!(comp_mix.texture_dimensions(&hero_key).is_some());
    assert!(
        comp_mix
            .texture_dimensions(&TextureRef::ImagePath("Picture/mix_cold_a_000.png".into()))
            .is_none()
    );

    // Render `hero_scene` again after compaction and verify zero pixel diff (and zero gutter bleed)
    // against Atlas-disabled standalone texture!
    let compacted_gpu = render_and_readback_gpu(&device, &queue, &mut comp_mix, &hero_scene);
    let ref_gpu = render_and_readback_gpu(&device, &queue, &mut comp_mix_ref, &hero_scene);
    assert_rgba_diff(
        "mixed_compaction_hero_after_copy_vs_no_atlas",
        &compacted_gpu,
        &ref_gpu,
        0,
        0.0,
    );
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn build_interop_mask_textures() -> (Vec<u8>, Vec<u8>) {
    let mut mask_rgba = vec![0u8; 64 * 64 * 4];
    let mut tr_mask_rgba = vec![0u8; 64 * 64 * 4];
    for y in 0..64usize {
        for x in 0..64usize {
            let off = (y * 64 + x) * 4;
            let b = if x >= 32 { 255 } else { 0 };
            mask_rgba[off..off + 4].copy_from_slice(&[b, b, b, 255]);
            let v = (x * 4).min(255) as u8;
            tr_mask_rgba[off..off + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    (mask_rgba, tr_mask_rgba)
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_atlas_interop_with_conversion_filters_screen_mask_transition_mask_and_oob_uv() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let viewport = [128, 96];

    let mut comp_atlas =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    let mut comp_no_atlas =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    comp_no_atlas.set_atlas_enabled(false);
    let mut sw_store = SoftwareTextureStore::new();

    let sprite_key = TextureRef::ImagePath("Picture/small_filtered_sprite.png".into());
    let sprite_rgba = bordered_glyph_rgba(64, 64, [240, 200, 40, 255], [40, 90, 210, 255]);
    let mask_key = TextureRef::ImagePath("Picture/small_screen_mask.png".into());
    let tr_mask_key = TextureRef::ImagePath("Picture/small_tr_mask.png".into());
    let (mask_rgba, tr_mask_rgba) = build_interop_mask_textures();
    let oob_key = TextureRef::ImagePath("Picture/small_oob_uv.png".into());
    let oob_rgba = bordered_glyph_rgba(32, 32, [255, 60, 60, 255], [40, 220, 80, 255]);

    for (k, w, h, data) in [
        (&sprite_key, 64, 64, &sprite_rgba),
        (&mask_key, 64, 64, &mask_rgba),
        (&tr_mask_key, 64, 64, &tr_mask_rgba),
        (&oob_key, 32, 32, &oob_rgba),
    ] {
        comp_atlas.upload_rgba_texture(&device, &queue, k.clone(), w, h, data);
        comp_no_atlas.upload_rgba_texture(&device, &queue, k.clone(), w, h, data);
        sw_store.insert(
            k.clone(),
            SoftwareTexture {
                width: w,
                height: h,
                rgba: data.clone(),
            },
        );
    }

    // All 4 small textures start inside atlas page 0.
    assert_eq!(comp_atlas.atlas_stats().allocated_pages, 1);
    assert_eq!(comp_atlas.atlas_stats().packed_entries, 4);

    // Frame 1: capture a frozen backdrop for TransitionKind::Mask.
    let cap_key = TextureRef::ScreenCapture { capture_id: 1 };
    let cap_rgba = solid_rgba(viewport[0], viewport[1], [30, 40, 50, 255]);
    comp_atlas.upload_rgba_texture(
        &device,
        &queue,
        cap_key.clone(),
        viewport[0],
        viewport[1],
        &cap_rgba,
    );
    comp_no_atlas.upload_rgba_texture(
        &device,
        &queue,
        cap_key.clone(),
        viewport[0],
        viewport[1],
        &cap_rgba,
    );
    sw_store.insert(
        cap_key.clone(),
        SoftwareTexture {
            width: viewport[0],
            height: viewport[1],
            rgba: cap_rgba,
        },
    );

    let mut scene = RenderScene::new(viewport[0], viewport[1]);
    scene.screen_mask_ops = vec![
        ScreenMaskOp::Clear,
        ScreenMaskOp::OrImage {
            texture: mask_key,
            x: 0,
            y: 0,
            centered: false,
        },
    ];
    scene.picture_conversion_filters.insert(
        1,
        PictureFilter {
            ops: vec![
                ConversionFilterOp::HsbRelative {
                    hue_deg: 60,
                    sat_delta: 20,
                    bright_delta: 10,
                },
                ConversionFilterOp::GaussianBlur { radius: 2 },
            ],
        },
    );

    let mut filtered_q = quad_rect(
        RenderLayer::UiPicture(1),
        sprite_key,
        [4.0, 8.0, 64.0, 64.0],
    );
    filtered_q.masked = true;
    scene.quads.push(filtered_q);

    // Out-of-unit UVs relying on ClampToEdge -> auto-promoted to standalone before draw.
    let mut oob_q = quad_rect(RenderLayer::UiPicture(2), oob_key, [72.0, 16.0, 48.0, 48.0]);
    oob_q.uv = UvRect {
        u_min: -0.5,
        v_min: -0.5,
        u_max: 1.5,
        v_max: 1.5,
    };
    scene.quads.push(oob_q);

    scene.transition = Some(TransitionState {
        captured: cap_key,
        progress: 0.45,
        opacity: 140,
        ink_offset: 0.25,
        black_backdrop: false,
        kind: TransitionKind::Mask {
            texture: tr_mask_key,
        },
    });

    let atlas_rgba = render_and_readback_gpu(&device, &queue, &mut comp_atlas, &scene);
    let no_atlas_rgba = render_and_readback_gpu(&device, &queue, &mut comp_no_atlas, &scene);
    let sw_rgba = SoftwareRenderer::new()
        .render_scene(&scene, &sw_store)
        .unwrap_or_else(|e| panic!("software render failed: {e}"))
        .rgba;

    assert_rgba_diff(
        "interop_filter_mask_tr_oob_atlas_vs_no_atlas",
        &atlas_rgba,
        &no_atlas_rgba,
        0,
        0.0,
    );
    assert_rgba_diff(
        "interop_filter_mask_tr_oob_atlas_vs_software",
        &atlas_rgba,
        &sw_rgba,
        3,
        1.0,
    );
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
#[test]
fn gpu_atlas_compaction_pre_evicts_cold_standalone_headroom_within_tight_budget() {
    let Some(adapter) = request_test_adapter() else {
        assert!(
            !gpu_diff_required(),
            "WOLF_REQUIRE_GPU_DIFF is set but no wgpu GPU adapter is available"
        );
        return;
    };
    let (device, queue) = request_test_device(&adapter);
    let viewport = [96, 64];
    let one_mib = 1024 * 1024;
    // Tight 84 MiB budget: 4 atlas pages (64 MiB, each holding 1 active hero glyph + 224 cold
    // tiles) + 2 MiB active standalone bg + 16 MiB cold standalone textures + 64 KiB overflow
    // = 82.0625 MiB <= 84 MiB. Without pre-eviction, allocating a temporary 16 MiB page during
    // `compact_atlas_page` would spike to 98.06 MiB > 84 MiB!
    let tight_budget = 84 * one_mib;

    let mut comp = WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    comp.set_max_texture_cache_bytes(tight_budget);
    let mut comp_ref =
        WgpuCompositor::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, viewport);
    comp_ref.set_atlas_enabled(false);

    // 1. Upload active 2 MiB standalone background (1024x512) + 16 x 1 MiB cold standalone textures.
    let active_bg_key = TextureRef::ImagePath("Picture/tight_active_2mib_bg.png".into());
    let active_bg_rgba = solid_rgba(1024, 512, [45, 75, 110, 255]);
    comp.upload_rgba_texture(
        &device,
        &queue,
        active_bg_key.clone(),
        1024,
        512,
        &active_bg_rgba,
    );
    comp_ref.upload_rgba_texture(
        &device,
        &queue,
        active_bg_key.clone(),
        1024,
        512,
        &active_bg_rgba,
    );

    let cold_standalone_rgba = solid_rgba(512, 512, [120, 40, 90, 255]);
    let mut cold_standalone_keys = Vec::new();
    for i in 0..16u32 {
        let k = TextureRef::ImagePath(format!("Picture/tight_cold_standalone_{i:02}.png"));
        comp.upload_rgba_texture(&device, &queue, k.clone(), 512, 512, &cold_standalone_rgba);
        cold_standalone_keys.push(k);
    }

    // 2. Populate all 4 atlas pages (each with 1 persistent 128x128 hero glyph + 224 cold 128x128
    //    tiles = 225/225 slots/page so every page is mixed cold+active and completely full).
    let cold_atlas_rgba = solid_rgba(128, 128, [210, 30, 190, 255]);
    let mut hero_keys = Vec::new();
    for page in 0..4u32 {
        let hk = TextureRef::ImagePath(format!("Picture/tight_hero_{page}.png"));
        let h_rgba = bordered_glyph_rgba(
            128,
            128,
            [255, (220 - page * 40) as u8, (40 + page * 50) as u8, 255],
            [(30 + page * 45) as u8, 140, (240 - page * 30) as u8, 255],
        );
        comp.upload_rgba_texture(&device, &queue, hk.clone(), 128, 128, &h_rgba);
        comp_ref.upload_rgba_texture(&device, &queue, hk.clone(), 128, 128, &h_rgba);
        hero_keys.push(hk);
        for i in 0..224u32 {
            let ck = TextureRef::ImagePath(format!("Picture/tight_p{page}_cold_{i:03}.png"));
            comp.upload_rgba_texture(&device, &queue, ck, 128, 128, &cold_atlas_rgba);
        }
    }
    assert_eq!(comp.atlas_stats().allocated_pages, 4);

    // Frame 1: draw active_bg, all 4 hero glyphs, and all 16 cold standalone textures (total
    // 82 MiB <= 84 MiB, so all 16 cold standalone textures stay resident after Frame 1).
    let mut f1 = RenderScene::new(viewport[0], viewport[1]);
    f1.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        active_bg_key.clone(),
        [0.0, 0.0, 96.0, 64.0],
    ));
    for (idx, k) in cold_standalone_keys.iter().enumerate() {
        f1.quads.push(quad_rect(
            RenderLayer::UiPicture(idx as i32 + 1),
            k.clone(),
            [0.0, 0.0, 4.0, 4.0],
        ));
    }
    for (idx, hk) in hero_keys.iter().enumerate() {
        f1.quads.push(quad_rect(
            RenderLayer::UiPicture(20 + idx as i32),
            hk.clone(),
            [4.0 + idx as f32 * 22.0, 12.0, 20.0, 20.0],
        ));
    }
    let _ = render_and_readback_gpu(&device, &queue, &mut comp, &f1);
    assert!(
        cold_standalone_keys
            .iter()
            .all(|k| comp.texture_dimensions(k).is_some()),
        "all 16 cold standalone textures should remain resident under 84 MiB before compaction"
    );

    // Trigger 1 single overflow small upload (64 KiB) -> marks `needs_compaction = true` while
    // total resident bytes stays 82.06 MiB <= 84 MiB (upload burst itself does NOT evict cold!).
    let overflow_key = TextureRef::ImagePath("Picture/tight_overflow_trigger.png".into());
    comp.upload_rgba_texture(&device, &queue, overflow_key, 128, 128, &cold_atlas_rgba);
    assert!(
        cold_standalone_keys
            .iter()
            .all(|k| comp.texture_dimensions(k).is_some()),
        "upload burst should still be <= 84 MiB before compaction"
    );

    // Frame 2: keep ONLY `active_bg` + 4 rotated `Linear` hero glyphs active -> triggers
    // `compact_atlas_page` at frame end, which MUST pre-evict cold standalone headroom BEFORE
    // allocating the temporary 16 MiB compaction page so peak VRAM never exceeds 84 MiB!
    let mut active_scene = RenderScene::new(viewport[0], viewport[1]);
    active_scene.smooth_scaling = true;
    active_scene.quads.push(quad_rect(
        RenderLayer::MapTilePriority0,
        active_bg_key.clone(),
        [0.0, 0.0, 96.0, 64.0],
    ));
    for (idx, hk) in hero_keys.iter().enumerate() {
        let mut hq = quad_rect(
            RenderLayer::UiPicture(20 + idx as i32),
            hk.clone(),
            [4.0 + idx as f32 * 22.0, 14.0, 21.5, 21.5],
        );
        hq.rotation = (15.0 + idx as f32 * 11.0).to_radians();
        active_scene.quads.push(hq);
    }
    let _ = render_and_readback_gpu(&device, &queue, &mut comp, &active_scene);

    let st = comp.atlas_stats();
    assert!(
        st.page_resets >= 4,
        "expected all 4 mixed pages compacted, got {}",
        st.page_resets
    );
    assert!(
        st.last_compaction_peak_bytes > 0 && st.last_compaction_peak_bytes <= tight_budget,
        "compaction peak {} exceeded tight budget {}",
        st.last_compaction_peak_bytes,
        tight_budget
    );
    assert!(comp.texture_cache_stats().resident_bytes <= tight_budget);
    // Cold standalone textures were pre-evicted for headroom while active bg & all 4 heroes survived!
    assert!(
        cold_standalone_keys
            .iter()
            .any(|k| comp.texture_dimensions(k).is_none()),
        "expected cold standalone textures to be pre-evicted for compaction headroom"
    );
    assert!(comp.texture_dimensions(&active_bg_key).is_some());
    for hk in &hero_keys {
        assert!(comp.texture_dimensions(hk).is_some());
    }

    // Final render after compaction is pixel-exact (`max_diff == 0`) vs Atlas-disabled reference.
    let gpu_after = render_and_readback_gpu(&device, &queue, &mut comp, &active_scene);
    let gpu_ref = render_and_readback_gpu(&device, &queue, &mut comp_ref, &active_scene);
    assert_rgba_diff(
        "tight_budget_compaction_headroom_vs_no_atlas",
        &gpu_after,
        &gpu_ref,
        0,
        0.0,
    );
}
