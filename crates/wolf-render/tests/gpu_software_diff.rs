//! Automated `wgpu` GPU vs `SoftwareRenderer` differential pixel test suite.
//!
//! Always verifies `SoftwareRenderer` bit-exact determinism and semantic pixel invariants on
//! every host. Whenever a native `wgpu` adapter is available (hardware or fallback), renders the
//! exact same [`RenderScene`] through [`WgpuCompositor`], reads back RGBA8 pixels, and verifies
//! tight RMSE and per-channel tolerances against `SoftwareRenderer`.

#![allow(clippy::print_stderr)]

use std::collections::BTreeMap;

use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, DynamicRgbaImage, PictureFilter, QuadGeometry,
    RenderLayer, RenderScene, SceneZoom, ScreenFlash, ScreenMaskOp, TextureRef, TransitionKind,
    TransitionState, UvRect,
};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
use wolf_render::wgpu_backend::WgpuCompositor;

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
    /// Tight pixel-exact tolerance for quads, blends, masks, mirrors, and post-filters.
    const STRICT: Self = Self {
        max_rmse: 1.0,
        lsb_tol: 2,
        max_mismatch_ratio: 0.0,
        max_channel_diff: Some(2),
    };

    /// Tolerance for multi-stage combined pipelines where subpixel geometry edges feed into
    /// full-screen blur/HSB post-filters.
    const COMBINED_PIPELINE: Self = Self {
        max_rmse: 1.25,
        lsb_tol: 3,
        max_mismatch_ratio: 0.005,
        max_channel_diff: Some(24),
    };
}

fn parse_truthy_env(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

fn gpu_diff_required() -> bool {
    std::env::var("WOLF_REQUIRE_GPU_DIFF")
        .ok()
        .is_some_and(|v| parse_truthy_env(&v))
}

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
        eprintln!("[gpu_software_diff] using wgpu adapter: {adapter_label}");
        Some(GpuContext {
            device,
            queue,
            adapter_label,
        })
    })
    .as_ref()
}

#[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
fn render_scene_gpu(
    ctx: &GpuContext,
    textures: &BTreeMap<TextureRef, (u32, u32, Vec<u8>)>,
    scene: &RenderScene,
) -> Vec<u8> {
    let [w, h] = scene.backing_dimensions();
    let mut compositor = WgpuCompositor::new(
        &ctx.device,
        &ctx.queue,
        wgpu::TextureFormat::Rgba8Unorm,
        [w, h],
    );
    for (tex_ref, (tw, th, rgba)) in textures {
        compositor.upload_rgba_texture(&ctx.device, &ctx.queue, tex_ref.clone(), *tw, *th, rgba);
    }

    let out_tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("diff test gpu output"),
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
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("diff test encoder"),
        });
    if let Err(err) =
        compositor.encode_scene(&ctx.device, &ctx.queue, &mut encoder, &out_view, scene)
    {
        panic!("GPU encode_scene must succeed: {err}");
    }

    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let bytes_per_row = (w * 4).div_ceil(align) * align;
    let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("diff test readback"),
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
    let done = Arc::new(Mutex::new(false));
    let done_cb = Arc::clone(&done);
    slice.map_async(wgpu::MapMode::Read, move |res| {
        if let Err(err) = res {
            panic!("readback map_async failed: {err}");
        }
        *done_cb.lock().unwrap_or_else(|e| panic!("lock done: {e}")) = true;
    });
    let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
    assert!(*done.lock().unwrap_or_else(|e| panic!("check done: {e}")));

    let mapped = slice
        .get_mapped_range()
        .unwrap_or_else(|e| panic!("mapped range: {e}"));
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in 0..h as usize {
        let start = row * bytes_per_row as usize;
        pixels.extend_from_slice(&mapped[start..start + (w as usize) * 4]);
    }
    drop(mapped);
    readback.unmap();
    pixels
}

struct TestFixture {
    sw_store: SoftwareTextureStore,
    gpu_textures: BTreeMap<TextureRef, (u32, u32, Vec<u8>)>,
}

impl TestFixture {
    fn new() -> Self {
        Self {
            sw_store: SoftwareTextureStore::new(),
            gpu_textures: BTreeMap::new(),
        }
    }

    fn insert_image(&mut self, path: &str, width: u32, height: u32, rgba: Vec<u8>) -> TextureRef {
        let tex = SoftwareTexture::new(width, height, rgba.clone())
            .unwrap_or_else(|e| panic!("valid test texture: {e}"));
        self.sw_store.insert_image(path, tex);
        let key = TextureRef::ImagePath(path.to_owned());
        self.gpu_textures.insert(key.clone(), (width, height, rgba));
        key
    }

    fn insert_capture(
        &mut self,
        capture_id: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> TextureRef {
        let tex = SoftwareTexture::new(width, height, rgba.clone())
            .unwrap_or_else(|e| panic!("valid capture texture: {e}"));
        let key = TextureRef::ScreenCapture { capture_id };
        self.sw_store.insert(key.clone(), tex);
        self.gpu_textures.insert(key.clone(), (width, height, rgba));
        key
    }

    /// Runs `SoftwareRenderer` twice (verifying bit-exact determinism and reused-surface parity),
    /// then compares against `WgpuCompositor` whenever a `wgpu` adapter is available.
    fn verify_diff(&self, label: &str, scene: &RenderScene, tol: DiffTolerance) -> SoftwareSurface {
        let renderer = SoftwareRenderer::new();
        let sw_first = renderer
            .render_scene(scene, &self.sw_store)
            .unwrap_or_else(|e| panic!("[{label}] SoftwareRenderer first render failed: {e}"));
        let sw_second = renderer
            .render_scene(scene, &self.sw_store)
            .unwrap_or_else(|e| panic!("[{label}] SoftwareRenderer second render failed: {e}"));
        assert_eq!(
            sw_first.rgba, sw_second.rgba,
            "[{label}] SoftwareRenderer must be bit-exact deterministic across runs"
        );

        let mut reused = SoftwareSurface::new(1, 1, [0, 0, 0, 255])
            .unwrap_or_else(|e| panic!("init scratch surface: {e}"));
        if let Err(err) = renderer.render_scene_into(scene, &self.sw_store, &mut reused) {
            panic!("[{label}] SoftwareRenderer render_scene_into failed: {err}");
        }
        assert_eq!(
            sw_first.rgba, reused.rgba,
            "[{label}] render_scene_into must match render_scene bit-for-bit"
        );

        #[cfg(all(not(target_arch = "wasm32"), feature = "wgpu-backend"))]
        if let Some(ctx) = shared_gpu_context() {
            let gpu_rgba = render_scene_gpu(ctx, &self.gpu_textures, scene);
            let m = compute_diff_metrics(
                sw_first.width,
                sw_first.height,
                &gpu_rgba,
                &sw_first.rgba,
                tol.lsb_tol,
            );
            let mismatch_ratio = m.mismatch_pixels as f64 / (m.total_pixels.max(1) as f64);
            eprintln!(
                "[gpu_software_diff] {label} ({}): rmse={:.3} max_diff={} mismatch={}/{} ({:.2}%)",
                ctx.adapter_label,
                m.rmse,
                m.max_channel_diff,
                m.mismatch_pixels,
                m.total_pixels,
                mismatch_ratio * 100.0,
            );
            assert!(
                m.rmse <= tol.max_rmse,
                "[{label}] GPU vs Software RMSE {:.3} > {:.3} (max_diff={}, worst=({}, {}) gpu={:?} sw={:?})",
                m.rmse,
                tol.max_rmse,
                m.max_channel_diff,
                m.worst_pixel.0,
                m.worst_pixel.1,
                m.worst_pixel.2,
                m.worst_pixel.3,
            );
            assert!(
                mismatch_ratio <= tol.max_mismatch_ratio,
                "[{label}] GPU vs Software mismatch ratio {:.4} > {:.4} ({}/{} px > {} LSB, worst=({}, {}) gpu={:?} sw={:?})",
                mismatch_ratio,
                tol.max_mismatch_ratio,
                m.mismatch_pixels,
                m.total_pixels,
                tol.lsb_tol,
                m.worst_pixel.0,
                m.worst_pixel.1,
                m.worst_pixel.2,
                m.worst_pixel.3,
            );
            if let Some(cap) = tol.max_channel_diff {
                assert!(
                    m.max_channel_diff <= cap,
                    "[{label}] GPU vs Software max channel diff {} > {} at ({}, {}) gpu={:?} sw={:?}",
                    m.max_channel_diff,
                    cap,
                    m.worst_pixel.0,
                    m.worst_pixel.1,
                    m.worst_pixel.2,
                    m.worst_pixel.3,
                );
            }
        } else {
            let _ = tol;
            assert!(
                !gpu_diff_required(),
                "[{label}] WOLF_REQUIRE_GPU_DIFF is set, but no wgpu GPU adapter is available"
            );
            eprintln!(
                "[gpu_software_diff] {label}: no wgpu adapter on host; verified SoftwareRenderer determinism only"
            );
        }

        #[cfg(not(all(not(target_arch = "wasm32"), feature = "wgpu-backend")))]
        {
            let _ = tol;
            assert!(
                !gpu_diff_required(),
                "[{label}] WOLF_REQUIRE_GPU_DIFF is set, but wolf-render was compiled without wgpu-backend"
            );
        }

        sw_first
    }
}

fn make_rgba(width: u32, height: u32, mut f: impl FnMut(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            out.extend_from_slice(&f(x, y));
        }
    }
    out
}

fn make_quadrant_sprite(size: u32) -> Vec<u8> {
    let half = size / 2;
    make_rgba(size, size, |x, y| match (x < half, y < half) {
        (true, true) => [230, 40, 40, 255],    // TL: Red
        (false, true) => [40, 220, 60, 255],   // TR: Green
        (true, false) => [40, 90, 235, 255],   // BL: Blue
        (false, false) => [240, 210, 35, 255], // BR: Yellow
    })
}

fn make_checker_backdrop(width: u32, height: u32) -> Vec<u8> {
    make_rgba(width, height, |x, y| {
        if ((x / 8) + (y / 8)) % 2 == 0 {
            [50, 90, 145, 255]
        } else {
            [115, 70, 130, 255]
        }
    })
}

fn plain_quad(layer: RenderLayer, texture: TextureRef, geometry: QuadGeometry) -> DrawQuad {
    DrawQuad {
        layer,
        texture,
        uv: UvRect::FULL,
        geometry,
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    }
}

#[test]
fn diff_free_deform_trapezoid_and_rotated_quads() {
    let mut fx = TestFixture::new();
    let bg = fx.insert_image("bg.png", 64, 64, make_checker_backdrop(64, 64));
    // 16x16 sprite upscaled into larger FreeCorners quads so nearest vs smooth_scaling modes
    // match consistently between GPU and SoftwareRenderer.
    let sprite = fx.insert_image("quadrant.png", 16, 16, make_quadrant_sprite(16));

    for smooth_scaling in [false, true] {
        let mut scene = RenderScene::new(64, 64);
        scene.smooth_scaling = smooth_scaling;
        scene.quads.push(plain_quad(
            RenderLayer::MapTilePriority0,
            bg.clone(),
            QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
            },
        ));
        // Perspective-like trapezoid via FreeCorners.
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(1),
            texture: sprite.clone(),
            uv: UvRect::FULL,
            geometry: QuadGeometry::FreeCorners([
                [12.0, 6.0],
                [52.0, 10.0],
                [60.0, 36.0],
                [4.0, 32.0],
            ]),
            rotation: 0.0,
            opacity: 230,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        // Rotated FreeCorners diamond/rhombus in lower half.
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(2),
            texture: sprite.clone(),
            uv: UvRect::FULL,
            geometry: QuadGeometry::FreeCorners([
                [16.0, 36.0],
                [48.0, 38.0],
                [52.0, 60.0],
                [12.0, 58.0],
            ]),
            rotation: DrawQuad::wolf_tenths_to_radians(180),
            opacity: 255,
            rgb_tint: [-30, 0, 40],
            blend: BlendMode::Normal,
            masked: false,
        });

        let label = if smooth_scaling {
            "free_deform_smooth"
        } else {
            "free_deform_nearest"
        };
        let surf = fx.verify_diff(label, &scene, DiffTolerance::STRICT);
        // Interior of trapezoid should reflect blended red/green top quadrants (distinct from backdrop).
        let tl_interior = surf.pixel(20, 14);
        let tr_interior = surf.pixel(44, 16);
        assert!(
            tl_interior[0] > 180 && tr_interior[1] > 160,
            "{label} interior colors unexpected: tl={tl_interior:?} tr={tr_interior:?}"
        );
    }
}

#[test]
fn diff_screen_mask_and_or_blue_channel_and_hidpi() {
    let mut fx = TestFixture::new();
    let bg = fx.insert_image(
        "bg.png",
        64,
        64,
        make_rgba(64, 64, |_, _| [24, 32, 48, 255]),
    );
    let overlay = fx.insert_image(
        "overlay.png",
        64,
        64,
        make_rgba(64, 64, |x, y| {
            [
                (80 + (x * 2).min(170)) as u8,
                (60 + (y * 2).min(190)) as u8,
                210,
                255,
            ]
        }),
    );
    // AND mask: left half has blue=0 (clears mask -> drawable), right half has blue=255 (keeps clipped).
    // Put inverted red/green channels so we prove ONLY the blue channel governs masking!
    let and_mask = fx.insert_image(
        "and_mask.png",
        64,
        64,
        make_rgba(64, 64, |x, _| {
            if x < 32 {
                [255, 255, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        }),
    );
    // OR mask: 16x16 centered patch with blue=255 that re-clips a hole inside the drawable left half.
    let or_mask = fx.insert_image(
        "or_mask.png",
        16,
        16,
        make_rgba(16, 16, |_, _| [0, 0, 255, 255]),
    );

    for render_scale in [1u32, 2u32] {
        let mut scene = RenderScene::new(64, 64);
        scene.render_scale = render_scale;
        scene.screen_mask_ops = vec![
            ScreenMaskOp::Fill,
            ScreenMaskOp::AndImage {
                texture: and_mask.clone(),
                x: 0,
                y: 0,
                centered: false,
            },
            ScreenMaskOp::OrImage {
                texture: or_mask.clone(),
                x: 16,
                y: 32,
                centered: true,
            },
        ];
        // Unmasked backdrop
        scene.quads.push(plain_quad(
            RenderLayer::MapTilePriority0,
            bg.clone(),
            QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
            },
        ));
        // Masked overlay: visible on left half EXCEPT the centered [8..24, 24..40] OR-clipped square.
        let mut masked_q = plain_quad(
            RenderLayer::MapPicture(1),
            overlay.clone(),
            QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
            },
        );
        masked_q.masked = true;
        scene.quads.push(masked_q);
        // Unmasked UI strip along bottom row must bypass the mask completely.
        scene.quads.push(plain_quad(
            RenderLayer::UiPicture(100_001),
            TextureRef::SolidWhite,
            QuadGeometry::Rect {
                x: 40.0,
                y: 52.0,
                width: 20.0,
                height: 8.0,
            },
        ));

        let label = format!("screen_mask_and_or_scale{render_scale}");
        let surf = fx.verify_diff(&label, &scene, DiffTolerance::STRICT);

        let s = render_scale;
        // Left drawable region (4, 4): overlay visible (blue channel == 210)
        assert_eq!(
            surf.pixel(4 * s, 4 * s)[2],
            210,
            "{label}: drawable left region"
        );
        // Centered OR-clipped hole (16, 32): backdrop shows through ([24, 32, 48])
        assert_eq!(
            surf.pixel(16 * s, 32 * s),
            [24, 32, 48, 255],
            "{label}: OR-clipped hole"
        );
        // Right Fill+AND-clipped region (48, 16): backdrop shows through
        assert_eq!(
            surf.pixel(48 * s, 16 * s),
            [24, 32, 48, 255],
            "{label}: right clipped half"
        );
        // Unmasked UI strip in right half (50, 56): pure white
        assert_eq!(
            surf.pixel(50 * s, 56 * s),
            [255, 255, 255, 255],
            "{label}: unmasked UI strip"
        );
    }
}

#[test]
fn diff_blend_modes_add_sub_multiply_and_two_pass_tints() {
    let mut fx = TestFixture::new();
    let bg = fx.insert_image(
        "bg.png",
        64,
        64,
        make_rgba(64, 64, |_, _| [120, 140, 160, 255]),
    );
    let patch = fx.insert_image(
        "patch.png",
        24,
        24,
        make_rgba(24, 24, |x, y| {
            let alpha = if x < 12 { 255 } else { 150 };
            let r = if y < 12 { 180 } else { 90 };
            [r, 120, 200, alpha]
        }),
    );

    let mut scene = RenderScene::new(64, 64);
    scene.quads.push(plain_quad(
        RenderLayer::MapTilePriority0,
        bg,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 64.0,
        },
    ));

    let modes = [
        (1, BlendMode::Normal, [4.0, 4.0], [-60, 0, 90], 200u8),
        (2, BlendMode::Add, [36.0, 4.0], [80, -40, 0], 180u8),
        (3, BlendMode::Sub, [4.0, 36.0], [-30, 50, -20], 220u8),
        (4, BlendMode::Multiply, [36.0, 36.0], [100, -80, 40], 210u8),
    ];
    for (id, blend, [x, y], tint, opacity) in modes {
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(id),
            texture: patch.clone(),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x,
                y,
                width: 24.0,
                height: 24.0,
            },
            rotation: 0.0,
            opacity,
            rgb_tint: tint,
            blend,
            masked: false,
        });
    }

    let surf = fx.verify_diff("blend_modes_and_tints", &scene, DiffTolerance::STRICT);
    // Sanity-check that Add brightens and Sub darkens relative to backdrop [120, 140, 160].
    assert!(surf.pixel(40, 8)[0] > 180, "Add quadrant should brighten R");
    assert!(surf.pixel(8, 40)[2] < 100, "Sub quadrant should darken B");
    assert!(
        surf.pixel(40, 40)[1] < 100,
        "Multiply with negative G tint should darken G"
    );
}

#[test]
fn diff_negative_mirror_scale_axes_and_rotation() {
    let mut fx = TestFixture::new();
    let sprite = fx.insert_image("quad4.png", 16, 16, make_quadrant_sprite(16));

    let mut scene = RenderScene::new(80, 48);
    scene.clear_color = [0.05, 0.05, 0.08, 1.0];
    // 1. Normal (+16, +16) at [4..20, 4..20]
    scene.quads.push(plain_quad(
        RenderLayer::MapPicture(1),
        sprite.clone(),
        QuadGeometry::Rect {
            x: 4.0,
            y: 4.0,
            width: 16.0,
            height: 16.0,
        },
    ));
    // 2. Horizontal mirror (-16, +16) occupying [24..40, 4..20]
    scene.quads.push(plain_quad(
        RenderLayer::MapPicture(2),
        sprite.clone(),
        QuadGeometry::Rect {
            x: 40.0,
            y: 4.0,
            width: -16.0,
            height: 16.0,
        },
    ));
    // 3. Vertical mirror (+16, -16) occupying [44..60, 4..20]
    scene.quads.push(plain_quad(
        RenderLayer::MapPicture(3),
        sprite.clone(),
        QuadGeometry::Rect {
            x: 44.0,
            y: 20.0,
            width: 16.0,
            height: -16.0,
        },
    ));
    // 4. Both axes mirrored (-16, -16) occupying [62..78, 4..20]
    scene.quads.push(plain_quad(
        RenderLayer::MapPicture(4),
        sprite.clone(),
        QuadGeometry::Rect {
            x: 78.0,
            y: 20.0,
            width: -16.0,
            height: -16.0,
        },
    ));

    let surf = fx.verify_diff(
        "negative_mirror_axis_aligned",
        &scene,
        DiffTolerance::STRICT,
    );
    // Normal TL = Red, Horizontal mirror TL = Green, Vertical mirror TL = Blue, Both TL = Yellow.
    assert_eq!(surf.pixel(6, 6), [230, 40, 40, 255], "normal TL=Red");
    assert_eq!(surf.pixel(26, 6), [40, 220, 60, 255], "mirror-X TL=Green");
    assert_eq!(surf.pixel(46, 6), [40, 90, 235, 255], "mirror-Y TL=Blue");
    assert_eq!(
        surf.pixel(64, 6),
        [240, 210, 35, 255],
        "mirror-XY TL=Yellow"
    );

    // 5. Rotated negative mirror quad (separate tolerance for rotated diagonal edges).
    let mut rot_scene = RenderScene::new(48, 48);
    rot_scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(5),
        texture: sprite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 36.0,
            y: 12.0,
            width: -24.0,
            height: 24.0,
        },
        rotation: DrawQuad::wolf_tenths_to_radians(300),
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let _ = fx.verify_diff("negative_mirror_rotated", &rot_scene, DiffTolerance::STRICT);
}

#[test]
fn diff_map_zoom_letterbox_below_100_percent_and_ui_passthrough() {
    let mut fx = TestFixture::new();
    let tiles = fx.insert_image("tiles.png", 80, 60, make_checker_backdrop(80, 60));
    let ui_bar = fx.insert_image(
        "ui.png",
        80,
        8,
        make_rgba(80, 8, |_, _| [245, 190, 45, 255]),
    );

    for render_scale in [1u32, 2u32] {
        let mut scene = RenderScene::new(80, 60);
        scene.render_scale = render_scale;
        scene.scene_zoom = Some(SceneZoom {
            center: [40.0, 30.0],
            scale_percent: 50.0,
        });
        scene.screen_shake = [4.0, -2.0];
        // Map tiles extend beyond viewport to ensure clipping strictly enforces letterbox edges!
        scene.quads.push(plain_quad(
            RenderLayer::MapTilePriority0,
            tiles.clone(),
            QuadGeometry::Rect {
                x: -40.0,
                y: -30.0,
                width: 160.0,
                height: 120.0,
            },
        ));
        // UI picture across bottom letterbox bar must NOT be clipped or zoomed.
        scene.quads.push(plain_quad(
            RenderLayer::UiPicture(100_010),
            ui_bar.clone(),
            QuadGeometry::Rect {
                x: 0.0,
                y: 52.0,
                width: 80.0,
                height: 8.0,
            },
        ));

        let label = format!("map_zoom_50pct_letterbox_scale{render_scale}");
        let surf = fx.verify_diff(&label, &scene, DiffTolerance::STRICT);

        let s = render_scale;
        // 50% zoom centered at (40,30) + shake (4,-2) maps [0..80, 0..60] -> [24..64, 13..43].
        // Top-left corner (4, 4) is outside zoomed viewport -> black letterbox!
        assert_eq!(
            surf.pixel(4 * s, 4 * s),
            [0, 0, 0, 255],
            "{label}: top-left letterbox must be black"
        );
        // Right border outside zoomed rect (74, 25) -> black letterbox!
        assert_eq!(
            surf.pixel(74 * s, 25 * s),
            [0, 0, 0, 255],
            "{label}: right letterbox must be black"
        );
        // Inside zoomed map rect (40, 28) -> non-black map tile pixel!
        let mid = surf.pixel(40 * s, 28 * s);
        assert!(
            mid[0] > 0 || mid[1] > 0 || mid[2] > 0,
            "{label}: zoomed map interior must be visible, got {mid:?}"
        );
        // Bottom UI bar (4, 55) extends across letterbox -> gold UI color!
        assert_eq!(
            surf.pixel(4 * s, 55 * s),
            [245, 190, 45, 255],
            "{label}: UI bar must render over letterbox"
        );
    }
}

#[test]
fn diff_gaussian_blur_hsb_level_invert_and_mosaic_post_filters() {
    let mut fx = TestFixture::new();
    // High-contrast vertical step texture for conversion-filter & blur tests.
    let step = fx.insert_image(
        "step.png",
        16,
        16,
        make_rgba(16, 16, |x, y| {
            if x < 8 {
                [45, 70, 160, 255]
            } else if y < 8 {
                [235, 190, 60, 255]
            } else {
                [210, 65, 110, 255]
            }
        }),
    );

    // 1. Ordered per-picture conversion filters (Blur/HSB/Invert/Level) + nearest-neighbor mosaic.
    let mut pic_scene = RenderScene::new(64, 32);
    pic_scene.smooth_scaling = false;
    // 4x4 vivid mosaic texture stretched 4x to 16x16 via DynamicRgba (crisp pixel blocks).
    let mosaic_rgba = make_rgba(4, 4, |x, y| match (x + y) % 4 {
        0 => [240, 50, 50, 255],
        1 => [50, 230, 80, 255],
        2 => [50, 110, 245, 255],
        _ => [245, 220, 40, 255],
    });
    pic_scene.dynamic_images.insert(
        7,
        DynamicRgbaImage {
            width: 4,
            height: 4,
            rgba: mosaic_rgba,
        },
    );

    let mut f_blur_level = PictureFilter::new();
    f_blur_level.push(ConversionFilterOp::GaussianBlur { radius: 4 });
    f_blur_level.push(ConversionFilterOp::Level {
        min: 70,
        max: 190,
        after_min: 10,
        after_max: 245,
    });
    let mut f_level_blur = PictureFilter::new();
    f_level_blur.push(ConversionFilterOp::Level {
        min: 70,
        max: 190,
        after_min: 10,
        after_max: 245,
    });
    f_level_blur.push(ConversionFilterOp::GaussianBlur { radius: 4 });
    let mut f_hsb_inv = PictureFilter::new();
    f_hsb_inv.push(ConversionFilterOp::HsbAbsolute {
        hue_deg: 210,
        sat_delta: 60,
        bright_delta: -25,
    });
    f_hsb_inv.push(ConversionFilterOp::Invert);
    let mut f_mosaic_hsb = PictureFilter::new();
    f_mosaic_hsb.push(ConversionFilterOp::HsbRelative {
        hue_deg: 95,
        sat_delta: 40,
        bright_delta: 15,
    });

    pic_scene.picture_conversion_filters.insert(1, f_blur_level);
    pic_scene.picture_conversion_filters.insert(2, f_level_blur);
    pic_scene.picture_conversion_filters.insert(3, f_hsb_inv);
    pic_scene.picture_conversion_filters.insert(4, f_mosaic_hsb);

    pic_scene.quads.push(plain_quad(
        RenderLayer::UiPicture(1),
        step.clone(),
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
    ));
    pic_scene.quads.push(plain_quad(
        RenderLayer::UiPicture(2),
        step.clone(),
        QuadGeometry::Rect {
            x: 16.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
    ));
    pic_scene.quads.push(plain_quad(
        RenderLayer::UiPicture(3),
        step.clone(),
        QuadGeometry::Rect {
            x: 32.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
    ));
    // Mosaic block stretched 4x (unfiltered on top row, HSB-filtered on bottom row).
    pic_scene.quads.push(plain_quad(
        RenderLayer::UiPicture(5),
        TextureRef::DynamicRgba { image_id: 7 },
        QuadGeometry::Rect {
            x: 48.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        },
    ));
    pic_scene.quads.push(plain_quad(
        RenderLayer::UiPicture(4),
        TextureRef::DynamicRgba { image_id: 7 },
        QuadGeometry::Rect {
            x: 48.0,
            y: 16.0,
            width: 16.0,
            height: 16.0,
        },
    ));

    let surf = fx.verify_diff(
        "conversion_filters_and_mosaic",
        &pic_scene,
        DiffTolerance::STRICT,
    );
    // Unfiltered mosaic cell (0,0) covers [48..52, 0..4] uniformly with [240, 50, 50, 255].
    for py in 0..4 {
        for px in 48..52 {
            assert_eq!(
                surf.pixel(px, py),
                [240, 50, 50, 255],
                "nearest-neighbor mosaic block must stay crisp at ({px},{py})"
            );
        }
    }

    // 2. Full-screen + map-layer Gaussian blur & HSB (including hue-lock) post-filters.
    let mut post_scene = RenderScene::new(32, 32);
    post_scene.map_blur_radius = 3;
    post_scene.map_hsb_filter = [35.0, 50.0, -15.0];
    post_scene.map_hsb_hue_lock = false;
    post_scene.screen_blur_radius = 4;
    post_scene.screen_hsb_filter = [140.0, 30.0, 10.0];
    post_scene.screen_hsb_hue_lock = true;
    post_scene.quads.push(plain_quad(
        RenderLayer::MapTilePriority0,
        step,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 32.0,
            height: 32.0,
        },
    ));
    let _ = fx.verify_diff(
        "map_and_screen_blur_hsb_post_filters",
        &post_scene,
        DiffTolerance::STRICT,
    );
}

#[test]
fn diff_screen_tone_flash_and_tr_ink_mask_transition() {
    let mut fx = TestFixture::new();
    let map_tex = fx.insert_image(
        "map.png",
        64,
        48,
        make_rgba(64, 48, |_, _| [160, 140, 120, 255]),
    );
    let ui_tex = fx.insert_image(
        "ui.png",
        24,
        24,
        make_rgba(24, 24, |_, _| [180, 180, 180, 255]),
    );
    let old_cap = fx.insert_capture(1, 64, 48, make_rgba(64, 48, |_, _| [30, 190, 220, 255]));
    let wipe_mask = fx.insert_image(
        "wipe.png",
        64,
        48,
        make_rgba(64, 48, |x, _| {
            let v = ((x * 255) / 63) as u8;
            [v, v, v, 255]
        }),
    );

    // 1. ScreenTone + ScreenFlash without transition (verifies tone boundary between map & UI).
    let mut tone_scene = RenderScene::new(64, 48);
    tone_scene.screen_tone = [-100, 0, 80, 0];
    tone_scene.screen_flash = Some(ScreenFlash {
        rgb: [255, 200, 100],
        alpha: 80,
    });
    tone_scene.quads.push(plain_quad(
        RenderLayer::MapTilePriority0,
        map_tex.clone(),
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 48.0,
        },
    ));
    tone_scene.quads.push(plain_quad(
        RenderLayer::UiPicture(100_005),
        ui_tex.clone(),
        QuadGeometry::Rect {
            x: 36.0,
            y: 12.0,
            width: 24.0,
            height: 24.0,
        },
    ));
    let tone_surf = fx.verify_diff("screen_tone_and_flash", &tone_scene, DiffTolerance::STRICT);
    // UI picture was NOT darkened by screen_tone.r=-100 so its red channel stays higher than map's.
    assert!(
        tone_surf.pixel(48, 24)[0] > tone_surf.pixel(10, 24)[0] + 40,
        "UiPicture must sit above screen_tone boundary"
    );

    // 2. Active `tr_ink` mask transition blending captured old frame and new frame.
    let mut trans_scene = tone_scene;
    trans_scene.transition = Some(TransitionState::from_timers(
        TransitionKind::Mask { texture: wipe_mask },
        old_cap,
        12,
        24,
        false,
    ));
    let trans_surf = fx.verify_diff(
        "tr_ink_mask_transition",
        &trans_scene,
        DiffTolerance::STRICT,
    );
    // Right side (mask.r near 255) holds old cyan capture; left side (mask.r near 0) reveals new scene.
    assert!(
        trans_surf.pixel(62, 24)[2] > 180 && trans_surf.pixel(62, 24)[0] < 60,
        "right edge of tr_ink mask should still show old cyan capture"
    );
}

#[test]
fn diff_combined_complex_compositing_pipeline() {
    let mut fx = TestFixture::new();
    let tiles = fx.insert_image("mega_tiles.png", 96, 72, make_checker_backdrop(96, 72));
    let sprite = fx.insert_image("mega_sprite.png", 24, 24, make_quadrant_sprite(24));
    let mask_and = fx.insert_image(
        "mega_and.png",
        96,
        72,
        make_rgba(96, 72, |x, y| {
            let b = if (16..80).contains(&x) && (12..60).contains(&y) {
                0
            } else {
                255
            };
            [0, 0, b, 255]
        }),
    );
    let mask_or = fx.insert_image(
        "mega_or.png",
        12,
        12,
        make_rgba(12, 12, |_, _| [0, 0, 255, 255]),
    );

    let mut scene = RenderScene::new(96, 72);
    scene.scene_zoom = Some(SceneZoom {
        center: [48.0, 36.0],
        scale_percent: 75.0,
    });
    scene.map_blur_radius = 2;
    scene.map_hsb_filter = [20.0, 35.0, -10.0];
    scene.screen_tone = [-40, 10, 30, 0];
    scene.screen_flash = Some(ScreenFlash {
        rgb: [255, 240, 200],
        alpha: 32,
    });
    scene.screen_hsb_filter = [-15.0, 20.0, 5.0];
    scene.screen_blur_radius = 2;
    scene.screen_mask_ops = vec![
        ScreenMaskOp::Fill,
        ScreenMaskOp::AndImage {
            texture: mask_and,
            x: 0,
            y: 0,
            centered: false,
        },
        ScreenMaskOp::OrImage {
            texture: mask_or,
            x: 48,
            y: 36,
            centered: true,
        },
    ];
    scene.dynamic_images.insert(
        42,
        DynamicRgbaImage {
            width: 4,
            height: 4,
            rgba: make_rgba(4, 4, |x, y| {
                if (x + y) % 2 == 0 {
                    [250, 120, 40, 255]
                } else {
                    [40, 180, 250, 255]
                }
            }),
        },
    );

    let mut conv = PictureFilter::new();
    conv.push(ConversionFilterOp::HsbAbsolute {
        hue_deg: 280,
        sat_delta: 40,
        bright_delta: 10,
    });
    conv.push(ConversionFilterOp::GaussianBlur { radius: 2 });
    scene.picture_conversion_filters.insert(20, conv);

    // Map pass (zoomed 75%, map blur + HSB; screen blur + HSB applied globally)
    scene.quads.push(plain_quad(
        RenderLayer::MapTilePriority0,
        tiles,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 96.0,
            height: 72.0,
        },
    ));
    // Masked Add FreeCorners quad
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(10),
        texture: sprite.clone(),
        uv: UvRect::FULL,
        geometry: QuadGeometry::FreeCorners([
            [18.0, 14.0],
            [52.0, 18.0],
            [48.0, 52.0],
            [14.0, 48.0],
        ]),
        rotation: 0.0,
        opacity: 190,
        rgb_tint: [40, 0, -30],
        blend: BlendMode::Add,
        masked: true,
    });
    // Negative-mirror Multiply quad
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(15),
        texture: sprite.clone(),
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 78.0,
            y: 16.0,
            width: -24.0,
            height: 24.0,
        },
        rotation: 0.0,
        opacity: 200,
        rgb_tint: [-20, 30, 0],
        blend: BlendMode::Multiply,
        masked: false,
    });
    // Conversion-filtered Sub quad
    scene.quads.push(DrawQuad {
        layer: RenderLayer::MapPicture(20),
        texture: sprite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 56.0,
            y: 40.0,
            width: 24.0,
            height: 24.0,
        },
        rotation: 0.0,
        opacity: 160,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Sub,
        masked: false,
    });
    // UI mosaic block over letterbox corner
    scene.quads.push(plain_quad(
        RenderLayer::UiPicture(100_020),
        TextureRef::DynamicRgba { image_id: 42 },
        QuadGeometry::Rect {
            x: 2.0,
            y: 2.0,
            width: 16.0,
            height: 16.0,
        },
    ));

    let _ = fx.verify_diff(
        "combined_complex_compositing_pipeline",
        &scene,
        DiffTolerance::COMBINED_PIPELINE,
    );
}

#[test]
fn diff_non_integer_zoom_blurred_letterbox_and_downscaled_picture_parity() {
    let mut fx = TestFixture::new();
    let tiles = fx.insert_image("p_tiles.png", 96, 72, make_checker_backdrop(96, 72));
    let bg_tex = fx.insert_image(
        "p_bg.png",
        64,
        48,
        make_rgba(64, 48, |_, _| [20, 60, 180, 255]),
    );
    let red_map = fx.insert_image(
        "p_red.png",
        64,
        48,
        make_rgba(64, 48, |_, _| [240, 40, 40, 255]),
    );
    // High-frequency 2x2 checker CG (64x48) to distinguish bilinear vs nearest downscaling.
    let hires_cg = fx.insert_image(
        "p_hires_cg.png",
        64,
        48,
        make_rgba(64, 48, |x, y| {
            let v = if (x / 2 + y / 2) % 2 == 0 { 240 } else { 20 };
            [v, 255 - v / 2, (x * 4) as u8, 255]
        }),
    );

    // 1. Non-integer 75% nearest-neighbor map zoom (pixel-center sampling parity).
    let mut z75 = RenderScene::new(96, 72);
    z75.scene_zoom = Some(SceneZoom {
        center: [48.0, 36.0],
        scale_percent: 75.0,
    });
    z75.quads.push(plain_quad(
        RenderLayer::MapTilePriority0,
        tiles,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 96.0,
            height: 72.0,
        },
    ));
    let z75_surf = fx.verify_diff("map_zoom_75pct_nearest_center", &z75, DiffTolerance::STRICT);
    assert_eq!(z75_surf.pixel(2, 2), [0, 0, 0, 255]);
    assert_ne!(z75_surf.pixel(48, 36), [0, 0, 0, 255]);

    // 2. map_blur_radius > 0 + map_hsb_filter + 50% zoom letterbox over non-black BackgroundPicture.
    let mut blur_lb = RenderScene::new(64, 48);
    blur_lb.scene_zoom = Some(SceneZoom {
        center: [32.0, 24.0],
        scale_percent: 50.0,
    });
    blur_lb.map_blur_radius = 3;
    blur_lb.map_hsb_filter = [30.0, 40.0, 15.0];
    blur_lb.quads.push(plain_quad(
        RenderLayer::BackgroundPicture(-100),
        bg_tex,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 48.0,
        },
    ));
    blur_lb.quads.push(plain_quad(
        RenderLayer::MapTilePriority0,
        red_map,
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 48.0,
        },
    ));
    let blur_lb_surf = fx.verify_diff(
        "map_blur_hsb_50pct_letterbox_premul",
        &blur_lb,
        DiffTolerance::STRICT,
    );
    // Border pixel at x=16,y=24 (50% blurred map edge over blue backdrop) must blend cleanly without double-premul.
    let border = blur_lb_surf.pixel(16, 24);
    assert!(
        border[0] > 100 && border[2] > 40,
        "expected blended blurred map edge over blue backdrop, got {border:?}"
    );

    // 3. Downscaled full-UV ImagePath pictures auto-select bilinear on BOTH GPU & Software even with smooth_scaling=false,
    //    while sub-UV downscaled sprite sheets stay crisp nearest.
    let mut ds = RenderScene::new(64, 48);
    ds.quads.push(plain_quad(
        RenderLayer::UiPicture(1),
        hires_cg.clone(),
        QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 30.0,
            height: 22.0,
        },
    ));
    ds.quads.push(plain_quad(
        RenderLayer::MapPicture(2),
        hires_cg.clone(),
        QuadGeometry::Rect {
            x: 34.0,
            y: 0.0,
            width: 28.0,
            height: 22.0,
        },
    ));
    ds.quads.push(DrawQuad {
        layer: RenderLayer::UiPicture(3),
        texture: hires_cg,
        uv: UvRect {
            u_min: 0.0,
            v_min: 0.0,
            u_max: 0.5,
            v_max: 0.5,
        },
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 26.0,
            width: 16.0,
            height: 12.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    });
    let ds_surf = fx.verify_diff(
        "downscaled_full_uv_picture_bilinear_and_sub_uv_nearest",
        &ds,
        DiffTolerance::STRICT,
    );
    // Full-UV downscaled picture must contain smooth intermediate values (not only 20/240 spikes).
    let has_smooth = (1..29).any(|x| {
        let r = ds_surf.pixel(x, 10)[0];
        r > 40 && r < 220
    });
    assert!(
        has_smooth,
        "downscaled full-UV ImagePath picture should bilinearly anti-alias"
    );
    // Sub-UV downscaled sprite sheet must remain crisp nearest (only 20 or 240 in red channel).
    assert!(
        (0..16).all(|x| matches!(ds_surf.pixel(x, 30)[0], 20 | 240)),
        "sub-UV downscaled sprite sheet must stay crisp nearest"
    );
}

#[test]
fn diff_metrics_calculator_reports_exact_rmse_and_worst_pixel() {
    let a = [10u8, 20, 30, 255, 100, 100, 100, 255];
    let b = [10u8, 20, 30, 255, 104, 100, 100, 255];
    let m = compute_diff_metrics(2, 1, &a, &b, 2);
    assert_eq!(m.total_pixels, 2);
    assert_eq!(m.mismatch_pixels, 1);
    assert_eq!(m.max_channel_diff, 4);
    assert_eq!(
        m.worst_pixel,
        (1, 0, [100, 100, 100, 255], [104, 100, 100, 255])
    );
    // sqrt(4^2 / 8) = sqrt(2)
    assert!((m.rmse - 2.0_f64.sqrt()).abs() < 1e-6);

    assert!(parse_truthy_env("1"));
    assert!(parse_truthy_env(" true "));
    assert!(parse_truthy_env("YES"));
    assert!(!parse_truthy_env("0"));
    assert!(!parse_truthy_env("false"));
    assert!(!parse_truthy_env(""));
}
