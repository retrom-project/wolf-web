//! Automated `wgpu` GPU vs `SoftwareRenderer` differential pixel test suite for `<SCREENSHOT>`
//! (`TextureRef::ScreenCapture`) and `<MAP_SCREENSHOT>` (`TextureRef::MapCapture`).
//!
//! Verifies both `SoftwareRenderer` determinism and tight GPU-vs-Software pixel parity across:
//! - Moved, scaled, tinted, semi-transparent, cropped (`<CUT/...>`), and rotated `<SCREENSHOT>`
//! - `op=290` conversion filter stacks (HSB + Gaussian blur + invert) baked on `<SCREENSHOT>`
//! - `<MAP_SCREENSHOT>` excluding UI pictures (`>= 100_000`) while baking map `screen_tone`
//! - Transitive nested captures (`ScreenCapture #2` capturing a frame displaying `ScreenCapture #1`)
//!   at `render_scale = 2` HiDPI backing resolution.

#![allow(clippy::print_stderr)]

use std::collections::BTreeMap;

use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, PictureFilter, QuadGeometry, RenderLayer, RenderScene,
    TextureRef, UvRect,
};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_render::wgpu_backend::WgpuCompositor;

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
struct DiffMetrics {
    rmse: f64,
    max_channel_diff: u8,
    mismatch_pixels: usize,
    total_pixels: usize,
    worst_pixel: (u32, u32, [u8; 4], [u8; 4]),
}

#[cfg_attr(
    not(all(not(target_arch = "wasm32"), feature = "wgpu-backend")),
    allow(dead_code)
)]
struct DiffTolerance {
    max_rmse: f64,
    lsb_tol: u8,
    max_mismatch_ratio: f64,
    max_channel_diff: Option<u8>,
}

impl DiffTolerance {
    const STRICT: Self = Self {
        max_rmse: 1.0,
        lsb_tol: 2,
        max_mismatch_ratio: 0.0,
        max_channel_diff: Some(2),
    };

    const FILTERED_OR_TRANSFORMED: Self = Self {
        max_rmse: 2.0,
        lsb_tol: 4,
        max_mismatch_ratio: 0.02,
        max_channel_diff: Some(40),
    };
}

enum CaptureStep {
    Screen { capture_id: u64, scene: RenderScene },
    Map { capture_id: u64, scene: RenderScene },
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn parse_truthy_env(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn gpu_diff_required() -> bool {
    std::env::var("WOLF_REQUIRE_GPU_DIFF")
        .ok()
        .is_some_and(|v| parse_truthy_env(&v))
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn compute_diff_metrics(
    width: u32,
    height: u32,
    gpu: &[u8],
    sw: &[u8],
    lsb_tol: u8,
) -> DiffMetrics {
    assert_eq!(gpu.len(), sw.len(), "GPU and Software RGBA lengths differ");
    let total_pixels = (width as usize) * (height as usize);
    assert_eq!(gpu.len(), total_pixels * 4);

    let mut sq_err_sum = 0.0f64;
    let mut max_channel_diff = 0u8;
    let mut mismatch_pixels = 0usize;
    let mut worst_pixel = (0u32, 0u32, [0u8; 4], [0u8; 4]);

    for idx in 0..total_pixels {
        let base = idx * 4;
        let g = [gpu[base], gpu[base + 1], gpu[base + 2], gpu[base + 3]];
        let s = [sw[base], sw[base + 1], sw[base + 2], sw[base + 3]];
        let mut px_max = 0u8;
        for c in 0..4 {
            let d = g[c].abs_diff(s[c]);
            sq_err_sum += f64::from(d) * f64::from(d);
            if d > px_max {
                px_max = d;
            }
        }
        if px_max > lsb_tol {
            mismatch_pixels += 1;
        }
        if px_max > max_channel_diff {
            max_channel_diff = px_max;
            let x = (idx as u32) % width;
            let y = (idx as u32) / width;
            worst_pixel = (x, y, g, s);
        }
    }

    let rmse = (sq_err_sum / ((total_pixels * 4).max(1) as f64)).sqrt();
    DiffMetrics {
        rmse,
        max_channel_diff,
        mismatch_pixels,
        total_pixels,
        worst_pixel,
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn poll_ready<F: Future>(fut: F) -> F::Output {
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    let mut fut = std::pin::pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        match Pin::as_mut(&mut fut).poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
struct GpuContext {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_label: String,
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn shared_gpu_context() -> Option<&'static GpuContext> {
    static CTX: OnceLock<Option<GpuContext>> = OnceLock::new();
    CTX.get_or_init(|| {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = poll_ready(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .or_else(|_| {
            poll_ready(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: true,
                ..Default::default()
            }))
        })
        .ok()?;
        let info = adapter.get_info();
        let (device, queue) =
            poll_ready(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        let adapter_label = format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type);
        eprintln!("[gpu_software_diff_captures] using wgpu adapter: {adapter_label}");
        Some(GpuContext {
            device,
            queue,
            adapter_label,
        })
    })
    .as_ref()
}

fn render_sequence_software(
    textures: &BTreeMap<TextureRef, (u32, u32, Vec<u8>)>,
    captures: &[CaptureStep],
    final_scene: &RenderScene,
) -> SoftwareSurface {
    let mut store = SoftwareTextureStore::new();
    for (tex_ref, (tw, th, rgba)) in textures {
        let tex = match SoftwareTexture::new(*tw, *th, rgba.clone()) {
            Ok(t) => t,
            Err(err) => panic!("valid test texture: {err}"),
        };
        store.insert(tex_ref.clone(), tex);
    }
    let renderer = SoftwareRenderer::new();
    for step in captures {
        match step {
            CaptureStep::Screen { capture_id, scene } => {
                let surface = match renderer.render_scene(scene, &store) {
                    Ok(s) => s,
                    Err(err) => panic!("software screen capture scene must render: {err}"),
                };
                store.insert_capture(*capture_id, surface.to_texture());
            }
            CaptureStep::Map { capture_id, scene } => {
                let surface = match renderer.render_scene(scene, &store) {
                    Ok(s) => s,
                    Err(err) => panic!("software map capture scene must render: {err}"),
                };
                store.insert_map_capture(*capture_id, surface.to_texture());
            }
        }
    }
    match renderer.render_scene(final_scene, &store) {
        Ok(s) => s,
        Err(err) => panic!("software final scene must render: {err}"),
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn render_sequence_gpu(
    ctx: &GpuContext,
    textures: &BTreeMap<TextureRef, (u32, u32, Vec<u8>)>,
    captures: &[CaptureStep],
    final_scene: &RenderScene,
) -> Vec<u8> {
    let [w, h] = final_scene.backing_dimensions();
    let mut compositor = WgpuCompositor::new(
        &ctx.device,
        &ctx.queue,
        wgpu::TextureFormat::Rgba8Unorm,
        [w, h],
    );
    for (tex_ref, (tw, th, rgba)) in textures {
        compositor.upload_rgba_texture(&ctx.device, &ctx.queue, tex_ref.clone(), *tw, *th, rgba);
    }

    for step in captures {
        let mut cap_encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("capture diff step encoder"),
            });
        match step {
            CaptureStep::Screen { capture_id, scene } => {
                if let Err(err) = compositor.encode_scene_offscreen_only(
                    &ctx.device,
                    &ctx.queue,
                    &mut cap_encoder,
                    scene,
                ) {
                    panic!("GPU offscreen screen capture encode must succeed: {err}");
                }
                compositor.capture_current_offscreen(&ctx.device, &mut cap_encoder, *capture_id);
            }
            CaptureStep::Map { capture_id, scene } => {
                if let Err(err) = compositor.encode_scene_offscreen_only(
                    &ctx.device,
                    &ctx.queue,
                    &mut cap_encoder,
                    scene,
                ) {
                    panic!("GPU offscreen map capture encode must succeed: {err}");
                }
                compositor.capture_current_offscreen_map(
                    &ctx.device,
                    &mut cap_encoder,
                    *capture_id,
                );
            }
        }
        ctx.queue.submit(std::iter::once(cap_encoder.finish()));
    }

    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("capture diff final encoder"),
        });

    let out_tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("capture diff test gpu output"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let out_view = out_tex.create_view(&wgpu::TextureViewDescriptor::default());
    if let Err(err) = compositor.encode_scene(
        &ctx.device,
        &ctx.queue,
        &mut encoder,
        &out_view,
        final_scene,
    ) {
        panic!("GPU final capture scene encode must succeed: {err}");
    }

    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let bytes_per_row = (w * 4).div_ceil(align) * align;
    let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("capture diff test readback"),
        size: u64::from(bytes_per_row) * u64::from(h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &out_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    ctx.queue.submit(std::iter::once(encoder.finish()));

    let slice = readback.slice(..);
    let map_result = Arc::new(Mutex::new(None));
    let map_clone = Arc::clone(&map_result);
    slice.map_async(wgpu::MapMode::Read, move |res| {
        if let Ok(mut guard) = map_clone.lock() {
            *guard = Some(res);
        }
    });
    let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
    let status = match map_result.lock() {
        Ok(mut guard) => match guard.take() {
            Some(s) => s,
            None => panic!("buffer map callback must run"),
        },
        Err(err) => panic!("map_result lock poisoned: {err}"),
    };
    if let Err(err) = status {
        panic!("readback buffer map must succeed: {err}");
    }

    let mapped = match slice.get_mapped_range() {
        Ok(view) => view,
        Err(err) => panic!("mapped readback range failed: {err}"),
    };
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h as usize {
        let src =
            &mapped[y * bytes_per_row as usize..y * bytes_per_row as usize + (w as usize) * 4];
        let dst = &mut out[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        dst.copy_from_slice(src);
    }
    drop(mapped);
    readback.unmap();
    out
}

fn verify_capture_diff(
    case_name: &str,
    textures: &BTreeMap<TextureRef, (u32, u32, Vec<u8>)>,
    captures: &[CaptureStep],
    final_scene: &RenderScene,
    tol: DiffTolerance,
) -> SoftwareSurface {
    let _ = &tol;
    let sw_a = render_sequence_software(textures, captures, final_scene);
    let sw_b = render_sequence_software(textures, captures, final_scene);
    assert_eq!(
        sw_a.rgba, sw_b.rgba,
        "[{case_name}] SoftwareRenderer must be bit-exact deterministic across capture runs"
    );

    #[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
    {
        if let Some(ctx) = shared_gpu_context() {
            let gpu = render_sequence_gpu(ctx, textures, captures, final_scene);
            let m = compute_diff_metrics(sw_a.width, sw_a.height, &gpu, &sw_a.rgba, tol.lsb_tol);
            let mismatch_ratio = m.mismatch_pixels as f64 / m.total_pixels.max(1) as f64;
            eprintln!(
                "[gpu_software_diff_captures:{case_name}] adapter={} rmse={:.3} max_diff={} mismatch={}/{} ({:.3}%) worst=({},{} gpu={:?} sw={:?})",
                ctx.adapter_label,
                m.rmse,
                m.max_channel_diff,
                m.mismatch_pixels,
                m.total_pixels,
                mismatch_ratio * 100.0,
                m.worst_pixel.0,
                m.worst_pixel.1,
                m.worst_pixel.2,
                m.worst_pixel.3,
            );
            assert!(
                m.rmse <= tol.max_rmse,
                "[{case_name}] GPU vs Software RMSE {:.3} exceeded {:.3} (worst={:?})",
                m.rmse,
                tol.max_rmse,
                m.worst_pixel
            );
            assert!(
                mismatch_ratio <= tol.max_mismatch_ratio,
                "[{case_name}] GPU vs Software mismatch ratio {:.4} exceeded {:.4} (lsb_tol={}, worst={:?})",
                mismatch_ratio,
                tol.max_mismatch_ratio,
                tol.lsb_tol,
                m.worst_pixel
            );
            if let Some(max_allowed) = tol.max_channel_diff {
                assert!(
                    m.max_channel_diff <= max_allowed,
                    "[{case_name}] GPU vs Software max_channel_diff {} exceeded {} (worst={:?})",
                    m.max_channel_diff,
                    max_allowed,
                    m.worst_pixel
                );
            }
        } else if gpu_diff_required() {
            panic!(
                "[{case_name}] WOLF_REQUIRE_GPU_DIFF is set, but no wgpu GPU adapter was available"
            );
        }
    }

    sw_a
}

fn solid_quad(layer: RenderLayer, x: f32, y: f32, w: f32, h: f32, rgb_tint: [i16; 3]) -> DrawQuad {
    DrawQuad {
        layer,
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x,
            y,
            width: w,
            height: h,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint,
        blend: BlendMode::Normal,
        masked: false,
    }
}

fn make_four_quadrant_scene(w: u32, h: u32, render_scale: u32) -> RenderScene {
    let mut scene = RenderScene::new(w, h);
    scene.render_scale = render_scale;
    let hw = (w as f32) * 0.5;
    let hh = (h as f32) * 0.5;
    // TL: red, TR: green, BL: blue, BR: yellow
    scene.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        0.0,
        0.0,
        hw,
        hh,
        [0, -230, -230],
    ));
    scene.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        hw,
        0.0,
        hw,
        hh,
        [-230, 0, -230],
    ));
    scene.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        0.0,
        hh,
        hw,
        hh,
        [-230, -230, 0],
    ));
    scene.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        hw,
        hh,
        hw,
        hh,
        [0, -15, -230],
    ));
    scene
}

#[test]
fn diff_screen_capture_moved_scaled_tinted_cropped() {
    let textures = BTreeMap::new();
    let mut frame1 = make_four_quadrant_scene(128, 96, 1);
    frame1.screen_tone = [16, -12, 8, 0];

    let mut frame2 = RenderScene::new(128, 96);
    // Dark neutral slate backdrop so alpha-blended captures are visually distinguishable.
    frame2.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        0.0,
        0.0,
        128.0,
        96.0,
        [-220, -220, -210],
    ));
    // Quad 1 (TL): moved & scaled 50% (64x48 -> TL=red, TR=green, BL=blue, BR=yellow)
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(10),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 48.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Quad 2 (TR): tinted & semi-transparent capture
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(11),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 64.0,
            y: 0.0,
            width: 64.0,
            height: 48.0,
        },
        rotation: 0.0,
        opacity: 180,
        rgb_tint: [30, -50, 40],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Quad 3 (BL): `<CUT/...>` UV crop of only the yellow bottom-right quadrant of Frame 1
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(12),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
        uv: UvRect {
            u_min: 0.5,
            v_min: 0.5,
            u_max: 1.0,
            v_max: 1.0,
        },
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 48.0,
            width: 64.0,
            height: 48.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    // Quad 4 (BR): rotated `<SCREENSHOT>`
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(13),
        texture: TextureRef::ScreenCapture { capture_id: 1 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 72.0,
            y: 54.0,
            width: 48.0,
            height: 36.0,
        },
        rotation: DrawQuad::wolf_tenths_to_radians(150),
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });

    let sw = verify_capture_diff(
        "screen_capture_moved_scaled_tinted_cropped",
        &textures,
        &[CaptureStep::Screen {
            capture_id: 1,
            scene: frame1,
        }],
        &frame2,
        DiffTolerance::FILTERED_OR_TRANSFORMED,
    );

    // Semantic checks: Quad 1 preserves all 4 colors (NOT black!), Quad 3 is yellow crop.
    let tl_red = sw.pixel(12, 12);
    let tr_green = sw.pixel(48, 12);
    let bl_yellow_crop = sw.pixel(32, 72);
    assert!(
        tl_red[0] >= 240 && tl_red[1] <= 40,
        "expected red: {tl_red:?}"
    );
    assert!(
        tr_green[1] >= 220 && tr_green[0] <= 60,
        "expected green: {tr_green:?}"
    );
    assert!(
        bl_yellow_crop[0] >= 240 && bl_yellow_crop[1] >= 210 && bl_yellow_crop[2] <= 50,
        "expected yellow <CUT> crop: {bl_yellow_crop:?}"
    );
}

#[test]
fn diff_screen_capture_with_conversion_filters_hsb_and_blur() {
    let textures = BTreeMap::new();
    let frame1 = make_four_quadrant_scene(96, 64, 1);

    let mut frame2 = RenderScene::new(96, 64);
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_010),
        texture: TextureRef::ScreenCapture { capture_id: 2 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 96.0,
            height: 64.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let mut filter = PictureFilter::new();
    filter.push(ConversionFilterOp::HsbRelative {
        hue_deg: 60,
        sat_delta: 0,
        bright_delta: -20,
    });
    filter.push(ConversionFilterOp::GaussianBlur { radius: 2 });
    frame2.picture_conversion_filters.insert(100_010, filter);

    let sw = verify_capture_diff(
        "screen_capture_hsb_blur",
        &textures,
        &[CaptureStep::Screen {
            capture_id: 2,
            scene: frame1,
        }],
        &frame2,
        DiffTolerance::FILTERED_OR_TRANSFORMED,
    );

    // Center seam between red and green quadrants must be visibly blurred & non-black.
    let seam = sw.pixel(48, 16);
    assert!(
        seam[0] > 40 || seam[1] > 40 || seam[2] > 40,
        "filtered <SCREENSHOT> must remain non-black: {seam:?}"
    );
}

#[test]
fn diff_map_capture_excludes_ui_and_preserves_map_tone() {
    let textures = BTreeMap::new();
    let mut frame1 = make_four_quadrant_scene(96, 64, 1);
    frame1.screen_tone = [0, 48, 0, 0];
    // Full-screen opaque cyan UI picture MUST be excluded by `map_only_clone()`.
    frame1.quads.push(solid_quad(
        RenderLayer::UiPicture(100_001),
        0.0,
        0.0,
        96.0,
        64.0,
        [-255, 0, 0],
    ));

    let map_snapshot = frame1.map_only_clone();
    let mut frame2 = RenderScene::new(96, 64);
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_002),
        texture: TextureRef::MapCapture { capture_id: 3 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 16.0,
            y: 8.0,
            width: 64.0,
            height: 48.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });

    let sw = verify_capture_diff(
        "map_capture_excludes_ui_and_preserves_tone",
        &textures,
        &[CaptureStep::Map {
            capture_id: 3,
            scene: map_snapshot,
        }],
        &frame2,
        DiffTolerance::STRICT,
    );

    // Top-left inside placed MapCapture (16+8, 8+8) is red map tile + green screen_tone (zero cyan UI blue!).
    let tl = sw.pixel(24, 16);
    assert!(
        tl[0] >= 240 && tl[1] >= 60 && tl[2] <= 30,
        "expected red map tile + green tone with zero cyan UI leak, got {tl:?}"
    );
}

#[test]
fn diff_nested_transitive_screen_captures_at_hidpi_scale_2() {
    let textures = BTreeMap::new();
    let frame1 = make_four_quadrant_scene(64, 48, 2);

    // Frame 2: dark purple background + Capture #10 scaled 50% in top-left.
    let mut frame2 = RenderScene::new(64, 48);
    frame2.render_scale = 2;
    frame2.quads.push(solid_quad(
        RenderLayer::MapTilePriority0,
        0.0,
        0.0,
        64.0,
        48.0,
        [-130, -230, -100],
    ));
    frame2.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(20),
        texture: TextureRef::ScreenCapture { capture_id: 10 },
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

    // Frame 3: displays Capture #11 (which itself captured Capture #10!) full-screen.
    let mut frame3 = RenderScene::new(64, 48);
    frame3.render_scale = 2;
    frame3.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(100_020),
        texture: TextureRef::ScreenCapture { capture_id: 11 },
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 48.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });

    let sw = verify_capture_diff(
        "nested_transitive_captures_hidpi_2x",
        &textures,
        &[
            CaptureStep::Screen {
                capture_id: 10,
                scene: frame1,
            },
            CaptureStep::Screen {
                capture_id: 11,
                scene: frame2,
            },
        ],
        &frame3,
        DiffTolerance::STRICT,
    );

    assert_eq!((sw.width, sw.height), (128, 96));
    // Backing pixel (12, 12) lies inside Capture #10's red TL quadrant nested inside Capture #11!
    let nested_red = sw.pixel(12, 12);
    // Backing pixel (96, 72) lies on Frame 2's purple backdrop captured into Capture #11!
    let backdrop_purple = sw.pixel(96, 72);
    assert!(
        nested_red[0] >= 240 && nested_red[1] <= 30 && nested_red[2] <= 30,
        "expected nested red capture pixel, got {nested_red:?}"
    );
    assert!(
        backdrop_purple[0] >= 110 && backdrop_purple[1] <= 35 && backdrop_purple[2] >= 140,
        "expected purple Frame 2 backdrop in Capture #11, got {backdrop_purple:?}"
    );
}
