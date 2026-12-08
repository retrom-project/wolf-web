//! GPU 2D instanced compositor built on `wgpu` (WebGPU / WebGL2 on `wasm32`, Vulkan / DX12 / Metal on native).
//!
//! Consumes pure-data [`RenderScene`] draw lists from `wolf-core` and executes:
//! - Instanced arbitrary 4-corner / rotated / mirrored quads (`quad.wgsl`)
//! - Exact `Normal` / `Add` / `Sub` / alpha-aware `Multiply` hardware blend states
//! - Two-pass DxLib negative + positive RGB tinting preserving painter's order
//! - Screen mask clipping (`R8Unorm` / `Rgba8Unorm` mask texture)
//! - Post-processing passes (`post.wgsl`): screen tone between map & UI pictures, screen flash,
//!   scene zoom + screen shake, fade transitions, and IDA-verified `tr_ink` mask transitions
//!   (`saturate((mask + offset) * 4)`).

use crate::software::SoftwareTexture;
use crate::RenderError;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use wgpu::util::DeviceExt;
use wolf_core::render_scene::{
    BlendMode, DrawQuad, GradientSpec, QuadFilter, QuadGeometry, RenderScene, ScreenMaskOp,
    TextureRef, TransitionKind, UvRect,
};

/// WGSL source for the instanced 2D quad compositor.
pub const QUAD_WGSL: &str = include_str!("quad.wgsl");

/// WGSL source for full-screen tone/flash/zoom/transition post-processing.
pub const POST_WGSL: &str = include_str!("post.wgsl");

/// Per-scene uniform buffer uploaded to `@group(0) @binding(0)` in `quad.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SceneUniforms {
    pub viewport: [f32; 2],
    pub camera: [f32; 2],
    pub shake: [f32; 2],
    pub flags: u32,
    pub _pad: u32,
}

/// Per-quad instance buffer element matching `QuadInstance` in `quad.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct QuadInstance {
    pub c0: [f32; 2],
    pub c1: [f32; 2],
    pub c2: [f32; 2],
    pub c3: [f32; 2],
    pub uv_rect: [f32; 4],
    pub neg_tint_opacity: [f32; 4],
    pub pos_tint_mask: [f32; 4],
    /// `[hue_deg (-180..=180), sat_delta (-255..=255), light_delta (-255..=255), blur_radius (0..=16)]`
    pub filter_hsb_blur: [f32; 4],
}

impl QuadInstance {
    /// Converts a [`DrawQuad`] into GPU instance vertex data (neutral filter).
    pub fn from_draw_quad(quad: &DrawQuad) -> Self {
        Self::from_draw_quad_filtered(quad, None)
    }

    /// Converts a [`DrawQuad`] and optional [`QuadFilter`] into GPU instance vertex data (`HueType=0`).
    pub fn from_draw_quad_filtered(quad: &DrawQuad, filter: Option<QuadFilter>) -> Self {
        Self::from_draw_quad_filtered_mode(quad, filter, false)
    }

    /// Converts a [`DrawQuad`], optional [`QuadFilter`], and DxLib `hue_lock` (`HueType=1`) flag
    /// into GPU instance vertex data (packs `hue_lock` as `+32.0` in `filter_hsb_blur[3]`).
    pub fn from_draw_quad_filtered_mode(
        quad: &DrawQuad,
        filter: Option<QuadFilter>,
        hue_lock: bool,
    ) -> Self {
        let corners = quad.geometry.to_corners(quad.rotation);
        let neg = quad.negative_tint_factors();
        let pos = quad.positive_tint_factors();
        let filter_hsb_blur = match filter {
            Some(f) if hue_lock || !f.is_neutral() => [
                f.hsb[0],
                f.hsb[1],
                f.hsb[2],
                f32::from(f.blur_radius.min(16)) + if hue_lock { 32.0 } else { 0.0 },
            ],
            None if hue_lock => [0.0, 0.0, 0.0, 32.0],
            _ => [0.0, 0.0, 0.0, 0.0],
        };
        Self {
            c0: corners[0],
            c1: corners[1],
            c2: corners[2],
            c3: corners[3],
            uv_rect: quad.uv.as_array(),
            neg_tint_opacity: [neg[0], neg[1], neg[2], f32::from(quad.opacity) / 255.0],
            pos_tint_mask: [pos[0], pos[1], pos[2], if quad.masked { 1.0 } else { 0.0 }],
            filter_hsb_blur,
        }
    }
}

/// Full-screen post-processing uniform buffer matching `PostUniforms` in `post.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PostUniforms {
    pub tone_rgb: [f32; 4],
    pub flash_rgba: [f32; 4],
    /// `[opacity, tr_ink_offset, black_backdrop, zoom_factor]`
    pub params: [f32; 4],
    /// `[zoom_center_u, zoom_center_v, shake_u, shake_v]`
    pub zoom_shake: [f32; 4],
    /// `[hue_deg, sat_delta, light_delta, active_flag]`
    pub hsb: [f32; 4],
}

/// Pipeline selector for a batched draw call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuadPipelineKind {
    Normal,
    Add,
    Sub,
    Multiply,
    PositiveTint,
}

impl From<BlendMode> for QuadPipelineKind {
    fn from(mode: BlendMode) -> Self {
        match mode {
            BlendMode::Normal => Self::Normal,
            BlendMode::Add => Self::Add,
            BlendMode::Sub => Self::Sub,
            BlendMode::Multiply => Self::Multiply,
        }
    }
}

/// Single planned instanced GPU draw batch preserving strict painter's order.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedBatch {
    pub texture: TextureRef,
    pub pipeline: QuadPipelineKind,
    pub instance_start: u32,
    pub instance_count: u32,
    /// `true` when sampling a strictly downscaled full-UV high-res picture with bilinear filtering
    /// (keeping pixel-art tiles, sprites, 9-slice/atlas sub-rects, and 1:1 / upscaled art crisp `Nearest`).
    pub linear_filter: bool,
}

/// Flattens an ordered slice of [`DrawQuad`]s into GPU [`QuadInstance`]s and [`PlannedBatch`]es.
///
/// Consecutive quads without positive RGB tint sharing `(texture, blend)` are merged into a
/// single instanced draw call. Any quad with positive RGB tint emits its Pass-1 draw followed
/// immediately by its Pass-2 additive tint draw so overlapping sprites obey exact DxLib order.
pub fn plan_draw_batches(quads: &[DrawQuad]) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    plan_draw_batches_with_filters(quads, &BTreeMap::new())
}

/// Flattens [`DrawQuad`]s into [`QuadInstance`]s and [`PlannedBatch`]es, populating per-instance
/// [`QuadFilter`] HSB/blur parameters from `picture_filters` (`RenderScene::picture_filters`).
pub fn plan_draw_batches_with_filters(
    quads: &[DrawQuad],
    picture_filters: &BTreeMap<i32, QuadFilter>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    plan_draw_batches_with_filters_and_locks(quads, picture_filters, &BTreeSet::new())
}

/// Flattens [`DrawQuad`]s into [`QuadInstance`]s and [`PlannedBatch`]es, honoring both
/// `picture_filters` and DxLib `HueType=1` `picture_hsb_hue_lock` flags.
pub fn plan_draw_batches_with_filters_and_locks(
    quads: &[DrawQuad],
    picture_filters: &BTreeMap<i32, QuadFilter>,
    picture_hsb_hue_lock: &BTreeSet<i32>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    plan_draw_batches_full(quads, picture_filters, picture_hsb_hue_lock, 1, |_| None)
}

fn should_use_linear_filter(quad: &DrawQuad, tex_dims: [u32; 2], render_scale: u32) -> bool {
    if !matches!(quad.texture, TextureRef::ImagePath(_))
        || quad.layer.picture_id().is_none()
        || quad.uv != UvRect::FULL
    {
        return false;
    }
    let scale = render_scale.clamp(1, 4) as f32;
    let (dst_w, dst_h) = match quad.geometry {
        QuadGeometry::Rect { width, height, .. } => (width.abs() * scale, height.abs() * scale),
        QuadGeometry::FreeCorners(c) => {
            let w = ((c[1][0] - c[0][0]).hypot(c[1][1] - c[0][1])) * scale;
            let h = ((c[3][0] - c[0][0]).hypot(c[3][1] - c[0][1])) * scale;
            (w, h)
        }
    };
    dst_w + 0.5 < tex_dims[0] as f32 || dst_h + 0.5 < tex_dims[1] as f32
}

fn plan_draw_batches_full(
    quads: &[DrawQuad],
    picture_filters: &BTreeMap<i32, QuadFilter>,
    picture_hsb_hue_lock: &BTreeSet<i32>,
    render_scale: u32,
    tex_dims: impl Fn(&TextureRef) -> Option<[u32; 2]>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let mut instances = Vec::with_capacity(quads.len());
    let mut batches: Vec<PlannedBatch> = Vec::new();

    for quad in quads {
        if quad.opacity == 0 {
            continue;
        }
        let pic_id = quad.layer.picture_id();
        let hue_lock = pic_id.is_some_and(|id| picture_hsb_hue_lock.contains(&id));
        let filter = pic_id
            .and_then(|id| picture_filters.get(&id).copied())
            .filter(|f| hue_lock || !f.is_neutral());
        let linear_filter = tex_dims(&quad.texture)
            .is_some_and(|dims| should_use_linear_filter(quad, dims, render_scale));
        let inst = QuadInstance::from_draw_quad_filtered_mode(quad, filter, hue_lock);
        let idx = instances.len() as u32;
        instances.push(inst);

        let pass1 = QuadPipelineKind::from(quad.blend);
        if quad.has_positive_tint() {
            batches.push(PlannedBatch {
                texture: quad.texture.clone(),
                pipeline: pass1,
                instance_start: idx,
                instance_count: 1,
                linear_filter,
            });
            batches.push(PlannedBatch {
                texture: quad.texture.clone(),
                pipeline: QuadPipelineKind::PositiveTint,
                instance_start: idx,
                instance_count: 1,
                linear_filter,
            });
        } else if let Some(last) = batches.last_mut().filter(|b| {
            b.pipeline == pass1
                && b.texture == quad.texture
                && b.linear_filter == linear_filter
                && b.instance_start + b.instance_count == idx
        }) {
            last.instance_count += 1;
        } else {
            batches.push(PlannedBatch {
                texture: quad.texture.clone(),
                pipeline: pass1,
                instance_start: idx,
                instance_count: 1,
                linear_filter,
            });
        }
    }

    (instances, batches)
}

struct GpuTextureEntry {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    linear_bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

struct RenderTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// Complete `wgpu` 2D compositor for `wolf-core` [`RenderScene`] frames.
pub struct WgpuCompositor {
    target_format: wgpu::TextureFormat,
    viewport: [u32; 2],

    // Layouts & samplers
    scene_bind_group_layout: wgpu::BindGroupLayout,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    post_bind_group_layout: wgpu::BindGroupLayout,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,

    // Quad pipelines
    normal_pipeline: wgpu::RenderPipeline,
    add_pipeline: wgpu::RenderPipeline,
    sub_pipeline: wgpu::RenderPipeline,
    multiply_pipeline: wgpu::RenderPipeline,
    positive_tint_pipeline: wgpu::RenderPipeline,
    mask_and_pipeline: wgpu::RenderPipeline,
    mask_or_pipeline: wgpu::RenderPipeline,

    // Post-processing pipelines
    screen_tone_pipeline: wgpu::RenderPipeline,
    screen_flash_pipeline: wgpu::RenderPipeline,
    screen_hsb_pipeline: wgpu::RenderPipeline,
    zoom_blit_pipeline: wgpu::RenderPipeline,
    transition_fade_pipeline: wgpu::RenderPipeline,
    transition_mask_pipeline: wgpu::RenderPipeline,

    // Persistent GPU resources
    scene_uniform_buffer: wgpu::Buffer,
    mask_texture: wgpu::Texture,
    mask_view: wgpu::TextureView,
    _dummy_mask_texture: wgpu::Texture,
    scene_bind_group: wgpu::BindGroup,
    mask_pass_scene_bind_group: wgpu::BindGroup,
    offscreen_a: RenderTarget,
    offscreen_b: RenderTarget,
    map_target: RenderTarget,
    /// Tracks which offscreen render target (`offscreen_a` vs `offscreen_b`) holds the most
    /// recently encoded complete scene prior to transition overlay, for `capture_current_offscreen`.
    last_active_is_a: bool,

    // Texture cache & screen mask tracking
    textures: BTreeMap<TextureRef, GpuTextureEntry>,
    last_mask_ops: Vec<ScreenMaskOp>,
}

impl WgpuCompositor {
    /// Initializes all `wgpu` pipelines and offscreen render targets for `viewport`.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_format: wgpu::TextureFormat,
        viewport: [u32; 2],
    ) -> Self {
        let viewport = [viewport[0].max(1), viewport[1].max(1)];

        let quad_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wolf quad compositor"),
            source: wgpu::ShaderSource::Wgsl(QUAD_WGSL.into()),
        });
        let post_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wolf post compositor"),
            source: wgpu::ShaderSource::Wgsl(POST_WGSL.into()),
        });

        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wolf nearest sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wolf linear sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let scene_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("wolf scene uniforms & mask"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<SceneUniforms>() as u64,
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let texture_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("wolf quad texture"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let post_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("wolf post bind group"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<PostUniforms>() as u64,
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 4,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wolf quad pipeline layout"),
            bind_group_layouts: &[
                Some(&scene_bind_group_layout),
                Some(&texture_bind_group_layout),
            ],
            immediate_size: 0,
        });

        let post_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wolf post pipeline layout"),
            bind_group_layouts: &[Some(&post_bind_group_layout)],
            immediate_size: 0,
        });

        // Porter-Duff alpha accumulation: keeps dst_a == 1.0 on opaque targets while building
        // exact premultiplied coverage on transparent targets such as `map_target`.
        let accumulate_alpha = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let keep_alpha = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };

        let normal_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: accumulate_alpha,
        };
        let add_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: accumulate_alpha,
        };
        let sub_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::ReverseSubtract,
            },
            alpha: accumulate_alpha,
        };
        let multiply_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Dst,
                dst_factor: wgpu::BlendFactor::Zero,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: keep_alpha,
        };
        let positive_tint_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: keep_alpha,
        };

        let normal_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_normal",
            target_format,
            normal_blend,
            "wolf quad normal",
        );
        let add_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_add_sub",
            target_format,
            add_blend,
            "wolf quad add",
        );
        let sub_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_add_sub",
            target_format,
            sub_blend,
            "wolf quad sub",
        );
        let multiply_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_multiply",
            target_format,
            multiply_blend,
            "wolf quad multiply",
        );
        let positive_tint_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_positive_tint",
            target_format,
            positive_tint_blend,
            "wolf quad positive tint",
        );
        let mask_and_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Min,
            },
            alpha: keep_alpha,
        };
        let mask_or_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            },
            alpha: keep_alpha,
        };
        let mask_and_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_mask_blue",
            wgpu::TextureFormat::Rgba8Unorm,
            mask_and_blend,
            "wolf mask and",
        );
        let mask_or_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_mask_blue",
            wgpu::TextureFormat::Rgba8Unorm,
            mask_or_blend,
            "wolf mask or",
        );

        let screen_tone_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_screen_tone",
            target_format,
            None,
            "wolf post screen tone",
        );
        let screen_flash_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_screen_flash",
            target_format,
            None,
            "wolf post screen flash",
        );
        let screen_hsb_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_screen_hsb",
            target_format,
            None,
            "wolf post screen hsb",
        );
        // `map_target` accumulates premultiplied RGB + coverage alpha; composite with premultiplied alpha.
        let zoom_blit_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_zoom_blit",
            target_format,
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            "wolf post zoom blit",
        );
        let transition_fade_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_transition_fade",
            target_format,
            None,
            "wolf post transition fade",
        );
        let transition_mask_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_transition_mask",
            target_format,
            None,
            "wolf post transition mask",
        );

        let scene_uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wolf scene uniforms"),
            contents: bytemuck::bytes_of(&SceneUniforms {
                viewport: [viewport[0] as f32, viewport[1] as f32],
                camera: [0.0, 0.0],
                shake: [0.0, 0.0],
                flags: 0,
                _pad: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let (mask_texture, mask_view) = create_mask_texture(device, queue, viewport);
        let (dummy_mask_texture, dummy_mask_view) = create_mask_texture(device, queue, [1, 1]);
        let scene_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf scene bind group"),
            layout: &scene_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: scene_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&nearest_sampler),
                },
            ],
        });
        // Separate bind group referencing a 1x1 dummy mask so GPU passes writing into `mask_view`
        // never alias `@group(0) @binding(1)`.
        let mask_pass_scene_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf mask pass scene bind group"),
            layout: &scene_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: scene_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&dummy_mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&nearest_sampler),
                },
            ],
        });

        let offscreen_a = create_render_target(device, target_format, viewport, "wolf offscreen A");
        let offscreen_b = create_render_target(device, target_format, viewport, "wolf offscreen B");
        let map_target = create_render_target(device, target_format, viewport, "wolf map target");

        let mut compositor = Self {
            target_format,
            viewport,
            scene_bind_group_layout,
            texture_bind_group_layout,
            post_bind_group_layout,
            nearest_sampler,
            linear_sampler,
            normal_pipeline,
            add_pipeline,
            sub_pipeline,
            multiply_pipeline,
            positive_tint_pipeline,
            mask_and_pipeline,
            mask_or_pipeline,
            screen_tone_pipeline,
            screen_flash_pipeline,
            screen_hsb_pipeline,
            zoom_blit_pipeline,
            transition_fade_pipeline,
            transition_mask_pipeline,
            scene_uniform_buffer,
            mask_texture,
            mask_view,
            _dummy_mask_texture: dummy_mask_texture,
            scene_bind_group,
            mask_pass_scene_bind_group,
            offscreen_a,
            offscreen_b,
            map_target,
            last_active_is_a: true,
            textures: BTreeMap::new(),
            last_mask_ops: Vec::new(),
        };
        compositor.upload_rgba_texture(device, queue, TextureRef::SolidWhite, 1, 1, &[255; 4]);
        compositor
    }

    /// Resizes offscreen render targets and screen mask when the logical viewport changes.
    pub fn resize(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, viewport: [u32; 2]) {
        let viewport = [viewport[0].max(1), viewport[1].max(1)];
        if viewport == self.viewport {
            return;
        }
        self.viewport = viewport;
        let (mask_texture, mask_view) = create_mask_texture(device, queue, viewport);
        self.mask_texture = mask_texture;
        self.mask_view = mask_view;
        self.scene_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf scene bind group"),
            layout: &self.scene_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.scene_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&self.mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        self.offscreen_a =
            create_render_target(device, self.target_format, viewport, "wolf offscreen A");
        self.offscreen_b =
            create_render_target(device, self.target_format, viewport, "wolf offscreen B");
        self.map_target =
            create_render_target(device, self.target_format, viewport, "wolf map target");
        self.last_active_is_a = true;
        self.last_mask_ops.clear();
    }

    /// Uploads or replaces an RGBA8 texture associated with `key`.
    pub fn upload_rgba_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wolf 2d texture"),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width.max(1) * 4),
                rows_per_image: Some(height.max(1)),
            },
            wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf texture bind group"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        let linear_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf texture linear bind group"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });
        self.textures.insert(
            key,
            GpuTextureEntry {
                _texture: texture,
                view,
                bind_group,
                linear_bind_group,
                width,
                height,
            },
        );
    }

    /// Generates and caches a GPU texture for a WOLF `<GRADX/Y>` specification on demand.
    pub fn ensure_gradient_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        spec: &GradientSpec,
    ) -> Result<(), RenderError> {
        let key = TextureRef::Gradient(*spec);
        if self.textures.contains_key(&key) {
            return Ok(());
        }
        let tex = SoftwareTexture::from_gradient(spec)?;
        self.upload_rgba_texture(device, queue, key, tex.width, tex.height, &tex.rgba);
        Ok(())
    }

    /// Uploads a raw `width * height` single-byte screen mask (`0` = drawable, `255` = clipped).
    pub fn upload_screen_mask(&mut self, queue: &wgpu::Queue, mask_r8: &[u8]) -> Result<(), RenderError> {
        let expected = self.viewport[0] as usize * self.viewport[1] as usize;
        if mask_r8.len() != expected {
            return Err(RenderError::InvalidDimensions(format!(
                "screen mask expected {expected} bytes, got {}",
                mask_r8.len()
            )));
        }
        let mut rgba = vec![0u8; expected * 4];
        for (dst, &m) in rgba.chunks_exact_mut(4).zip(mask_r8.iter()) {
            dst[0] = m;
            dst[3] = 255;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.mask_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.viewport[0] * 4),
                rows_per_image: Some(self.viewport[1]),
            },
            wgpu::Extent3d {
                width: self.viewport[0],
                height: self.viewport[1],
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    /// Captures the current rendered offscreen scene into `TextureRef::ScreenCapture { capture_id }`.
    pub fn capture_current_offscreen(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        capture_id: u64,
    ) {
        let [w, h] = self.viewport;
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wolf screen capture"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let src_texture = if self.last_active_is_a {
            &self.offscreen_a.texture
        } else {
            &self.offscreen_b.texture
        };
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: src_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf capture bind group"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        let linear_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf capture linear bind group"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });
        self.textures.insert(
            TextureRef::ScreenCapture { capture_id },
            GpuTextureEntry {
                _texture: tex,
                view,
                bind_group,
                linear_bind_group,
                width: w,
                height: h,
            },
        );
    }

    /// Returns cached texture dimensions if uploaded.
    pub fn texture_dimensions(&self, key: &TextureRef) -> Option<[u32; 2]> {
        self.textures.get(key).map(|t| [t.width, t.height])
    }

    /// Encodes a complete [`RenderScene`] onto `output_view`.
    pub fn encode_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        output_view: &wgpu::TextureView,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        let render_scale = scene.effective_render_scale();
        let logical_w = scene.viewport[0].max(1) as f32;
        let logical_h = scene.viewport[1].max(1) as f32;
        self.resize(device, queue, scene.backing_dimensions());

        // Ensure procedural gradients exist on the GPU.
        for quad in &scene.quads {
            if let TextureRef::Gradient(spec) = &quad.texture {
                self.ensure_gradient_texture(device, queue, spec)?;
            }
        }

        queue.write_buffer(
            &self.scene_uniform_buffer,
            0,
            bytemuck::bytes_of(&SceneUniforms {
                viewport: [logical_w, logical_h],
                camera: scene.camera,
                shake: scene.screen_shake,
                flags: 0,
                _pad: 0,
            }),
        );

        // Update GPU screen mask buffer whenever `screen_mask_ops` changes (including `AndImage`/`OrImage`).
        if scene.screen_mask_ops != self.last_mask_ops {
            self.encode_screen_mask_ops(device, queue, encoder, &scene.screen_mask_ops)?;
        }

        // Partition quads into: map parallax, background pictures, map tiles/actors,
        // pre-tone pictures, and post-tone UI pictures.
        let mut parallax_quads = Vec::new();
        let mut bg_quads = Vec::new();
        let mut map_quads = Vec::new();
        let mut pre_tone_quads = Vec::new();
        let mut post_tone_quads = Vec::new();
        for quad in &scene.quads {
            if matches!(quad.layer, wolf_core::render_scene::RenderLayer::MapParallax) {
                parallax_quads.push(quad.clone());
            } else if matches!(
                quad.layer,
                wolf_core::render_scene::RenderLayer::BackgroundPicture(_)
            ) {
                bg_quads.push(quad.clone());
            } else if quad.layer.is_map_pass() {
                map_quads.push(quad.clone());
            } else if quad.layer.affected_by_screen_tone() {
                pre_tone_quads.push(quad.clone());
            } else {
                post_tone_quads.push(quad.clone());
            }
        }

        let has_map_hsb = scene.has_map_hsb_filter();
        let has_map_blur = scene.has_map_blur_filter();
        let has_map_xform = scene.scene_zoom.is_some()
            || scene.screen_shake[0] != 0.0
            || scene.screen_shake[1] != 0.0
            || has_map_hsb
            || has_map_blur;
        let has_tone = scene.screen_tone[0] != 0
            || scene.screen_tone[1] != 0
            || scene.screen_tone[2] != 0;
        let has_flash = scene.screen_flash.is_some_and(|f| f.alpha > 0);
        let has_screen_hsb = scene.has_screen_hsb_filter();
        let has_screen_blur = scene.has_screen_blur_filter();
        let has_transition = scene.transition.is_some();

        // First stage renders into offscreen_a.
        let clear = wgpu::Color {
            r: f64::from(scene.clear_color[0]),
            g: f64::from(scene.clear_color[1]),
            b: f64::from(scene.clear_color[2]),
            a: f64::from(scene.clear_color[3]),
        };
        if has_map_xform {
            let zoom_factor = scene
                .scene_zoom
                .map_or(1.0, |z| z.scale_percent / 100.0);
            let zoom_center = scene
                .scene_zoom
                .map_or([0.0, 0.0], |z| [z.center[0] / logical_w, z.center[1] / logical_h]);
            let shake_uv = [
                scene.screen_shake[0] / logical_w,
                scene.screen_shake[1] / logical_h,
            ];
            let map_hsb_mode = if !has_map_hsb {
                0.0
            } else if scene.map_hsb_hue_lock {
                2.0
            } else {
                1.0
            };
            let map_post_uniforms = PostUniforms {
                tone_rgb: [0.0; 4],
                flash_rgba: [0.0; 4],
                params: [
                    f32::from(scene.map_blur_radius.min(16)),
                    render_scale as f32,
                    0.0,
                    zoom_factor,
                ],
                zoom_shake: [zoom_center[0], zoom_center[1], shake_uv[0], shake_uv[1]],
                hsb: [
                    scene.map_hsb_filter[0],
                    scene.map_hsb_filter[1],
                    scene.map_hsb_filter[2],
                    map_hsb_mode,
                ],
            };

            if bg_quads.is_empty() {
                // Fast path: composite MapParallax + Map tiles/actors together into one map_target pass.
                let mut combined_map = parallax_quads;
                combined_map.extend(map_quads);
                self.encode_quad_pass(
                    device,
                    encoder,
                    &self.offscreen_a.view,
                    Some(clear),
                    &[],
                    &scene.picture_filters,
                    &scene.picture_hsb_hue_lock,
                    render_scale,
                )?;
                if !combined_map.is_empty() {
                    self.encode_quad_pass(
                        device,
                        encoder,
                        &self.map_target.view,
                        Some(wgpu::Color::TRANSPARENT),
                        &combined_map,
                        &scene.picture_filters,
                        &scene.picture_hsb_hue_lock,
                        render_scale,
                    )?;
                    self.encode_post_pass(
                        device,
                        encoder,
                        &self.zoom_blit_pipeline,
                        &self.map_target.view,
                        &self.map_target.view,
                        &self.mask_view,
                        &self.offscreen_a.view,
                        wgpu::LoadOp::Load,
                        map_post_uniforms,
                    );
                }
            } else {
                // Preserve exact layer order: MapParallax (map xform) -> BackgroundPicture -> Map tiles/actors (map xform).
                let mut offscreen_cleared = false;
                if !parallax_quads.is_empty() {
                    self.encode_quad_pass(
                        device,
                        encoder,
                        &self.map_target.view,
                        Some(wgpu::Color::TRANSPARENT),
                        &parallax_quads,
                        &scene.picture_filters,
                        &scene.picture_hsb_hue_lock,
                        render_scale,
                    )?;
                    self.encode_post_pass(
                        device,
                        encoder,
                        &self.zoom_blit_pipeline,
                        &self.map_target.view,
                        &self.map_target.view,
                        &self.mask_view,
                        &self.offscreen_a.view,
                        wgpu::LoadOp::Clear(clear),
                        map_post_uniforms,
                    );
                    offscreen_cleared = true;
                }
                self.encode_quad_pass(
                    device,
                    encoder,
                    &self.offscreen_a.view,
                    (!offscreen_cleared).then_some(clear),
                    &bg_quads,
                    &scene.picture_filters,
                    &scene.picture_hsb_hue_lock,
                    render_scale,
                )?;
                if !map_quads.is_empty() {
                    self.encode_quad_pass(
                        device,
                        encoder,
                        &self.map_target.view,
                        Some(wgpu::Color::TRANSPARENT),
                        &map_quads,
                        &scene.picture_filters,
                        &scene.picture_hsb_hue_lock,
                        render_scale,
                    )?;
                    self.encode_post_pass(
                        device,
                        encoder,
                        &self.zoom_blit_pipeline,
                        &self.map_target.view,
                        &self.map_target.view,
                        &self.mask_view,
                        &self.offscreen_a.view,
                        wgpu::LoadOp::Load,
                        map_post_uniforms,
                    );
                }
            }
            if !pre_tone_quads.is_empty() {
                self.encode_quad_pass(
                    device,
                    encoder,
                    &self.offscreen_a.view,
                    None,
                    &pre_tone_quads,
                    &scene.picture_filters,
                    &scene.picture_hsb_hue_lock,
                    render_scale,
                )?;
            }
        } else {
            let mut combined = parallax_quads;
            combined.extend(bg_quads);
            combined.extend(map_quads);
            combined.extend(pre_tone_quads);
            self.encode_quad_pass(
                device,
                encoder,
                &self.offscreen_a.view,
                Some(clear),
                &combined,
                &scene.picture_filters,
                &scene.picture_hsb_hue_lock,
                render_scale,
            )?;
        }

        // Apply screen tone into offscreen_b (or copy in place) before UI pictures.
        let mut active_is_a = true;
        if has_tone {
            self.encode_post_pass(
                device,
                encoder,
                &self.screen_tone_pipeline,
                &self.offscreen_a.view,
                &self.offscreen_a.view,
                &self.mask_view,
                &self.offscreen_b.view,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                PostUniforms {
                    tone_rgb: [
                        f32::from(scene.screen_tone[0]) / 255.0,
                        f32::from(scene.screen_tone[1]) / 255.0,
                        f32::from(scene.screen_tone[2]) / 255.0,
                        0.0,
                    ],
                    flash_rgba: [0.0; 4],
                    params: [0.0, 0.0, 0.0, 1.0],
                    zoom_shake: [0.0; 4],
                    hsb: [0.0; 4],
                },
            );
            active_is_a = false;
        }

        // Draw post-tone UI pictures (`id >= 0`).
        if !post_tone_quads.is_empty() {
            let target_view = if active_is_a {
                &self.offscreen_a.view
            } else {
                &self.offscreen_b.view
            };
            self.encode_quad_pass(
                device,
                encoder,
                target_view,
                None,
                &post_tone_quads,
                &scene.picture_filters,
                &scene.picture_hsb_hue_lock,
                render_scale,
            )?;
        }

        // Apply screen flash if active.
        if let Some(flash) = scene.screen_flash.filter(|_| has_flash) {
            let (src, dst) = if active_is_a {
                (&self.offscreen_a.view, &self.offscreen_b.view)
            } else {
                (&self.offscreen_b.view, &self.offscreen_a.view)
            };
            self.encode_post_pass(
                device,
                encoder,
                &self.screen_flash_pipeline,
                src,
                src,
                &self.mask_view,
                dst,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                PostUniforms {
                    tone_rgb: [0.0; 4],
                    flash_rgba: [
                        f32::from(flash.rgb[0]) / 255.0,
                        f32::from(flash.rgb[1]) / 255.0,
                        f32::from(flash.rgb[2]) / 255.0,
                        f32::from(flash.alpha) / 255.0,
                    ],
                    params: [0.0, 0.0, 0.0, 1.0],
                    zoom_shake: [0.0; 4],
                    hsb: [0.0; 4],
                },
            );
            active_is_a = !active_is_a;
        }

        // Apply full-screen HSB (`290` `0x102`/`0x112`) and/or blur (`290` `0x122`) if active.
        if has_screen_hsb || has_screen_blur {
            let (src, dst) = if active_is_a {
                (&self.offscreen_a.view, &self.offscreen_b.view)
            } else {
                (&self.offscreen_b.view, &self.offscreen_a.view)
            };
            let screen_hsb_mode = if !has_screen_hsb {
                0.0
            } else if scene.screen_hsb_hue_lock {
                2.0
            } else {
                1.0
            };
            self.encode_post_pass(
                device,
                encoder,
                &self.screen_hsb_pipeline,
                src,
                src,
                &self.mask_view,
                dst,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                PostUniforms {
                    tone_rgb: [0.0; 4],
                    flash_rgba: [0.0; 4],
                    params: [
                        f32::from(scene.screen_blur_radius.min(16)),
                        render_scale as f32,
                        0.0,
                        1.0,
                    ],
                    zoom_shake: [0.0; 4],
                    hsb: [
                        scene.screen_hsb_filter[0],
                        scene.screen_hsb_filter[1],
                        scene.screen_hsb_filter[2],
                        screen_hsb_mode,
                    ],
                },
            );
            active_is_a = !active_is_a;
        }

        // Final present / transition pass directly into `output_view`.
        self.last_active_is_a = active_is_a;
        let final_src = if active_is_a {
            &self.offscreen_a.view
        } else {
            &self.offscreen_b.view
        };

        if let Some(tr) = &scene.transition.as_ref().filter(|_| has_transition) {
            let captured = self
                .textures
                .get(&tr.captured)
                .ok_or_else(|| RenderError::MissingTexture(format!("{:?}", tr.captured)))?;
            let (pipeline, mask_view) = match &tr.kind {
                TransitionKind::Fade => (&self.transition_fade_pipeline, &self.mask_view),
                TransitionKind::Mask { texture } => {
                    let mask_entry = self
                        .textures
                        .get(texture)
                        .ok_or_else(|| RenderError::MissingTexture(format!("{texture:?}")))?;
                    (&self.transition_mask_pipeline, &mask_entry.view)
                }
            };
            self.encode_post_pass(
                device,
                encoder,
                pipeline,
                final_src,
                &captured.view,
                mask_view,
                output_view,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                PostUniforms {
                    tone_rgb: [0.0; 4],
                    flash_rgba: [0.0; 4],
                    params: [
                        f32::from(tr.opacity) / 255.0,
                        tr.ink_offset,
                        if tr.black_backdrop { 1.0 } else { 0.0 },
                        1.0,
                    ],
                    zoom_shake: [0.0; 4],
                    hsb: [0.0; 4],
                },
            );
        } else {
            // Identity present via screen_tone shader with zero tone.
            self.encode_post_pass(
                device,
                encoder,
                &self.screen_tone_pipeline,
                final_src,
                final_src,
                &self.mask_view,
                output_view,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                PostUniforms {
                    tone_rgb: [0.0; 4],
                    flash_rgba: [0.0; 4],
                    params: [0.0, 0.0, 0.0, 1.0],
                    zoom_shake: [0.0; 4],
                    hsb: [0.0; 4],
                },
            );
        }

        Ok(())
    }

    fn encode_screen_mask_ops(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        ops: &[ScreenMaskOp],
    ) -> Result<(), RenderError> {
        if ops
            .iter()
            .all(|op| matches!(op, ScreenMaskOp::Clear | ScreenMaskOp::Fill))
        {
            let mut next_mask = vec![0u8; self.viewport[0] as usize * self.viewport[1] as usize];
            for op in ops {
                match op {
                    ScreenMaskOp::Clear => next_mask.fill(0),
                    ScreenMaskOp::Fill => next_mask.fill(255),
                    _ => {}
                }
            }
            self.upload_screen_mask(queue, &next_mask)?;
            self.last_mask_ops = ops.to_vec();
            return Ok(());
        }

        // Only run GPU mask composition once every referenced mask image is uploaded.
        for op in ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
                && !self.textures.contains_key(texture)
            {
                return Ok(());
            }
        }

        // Reset mask to 0 (drawable), then replay ops in exact order onto `self.mask_view`.
        let mut initial_clear = Some(wgpu::Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        for op in ops {
            match op {
                ScreenMaskOp::Clear => {
                    initial_clear = Some(wgpu::Color {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    });
                }
                ScreenMaskOp::Fill => {
                    initial_clear = Some(wgpu::Color::WHITE);
                }
                ScreenMaskOp::AndImage {
                    texture,
                    x,
                    y,
                    centered,
                }
                | ScreenMaskOp::OrImage {
                    texture,
                    x,
                    y,
                    centered,
                } => {
                    let tex = &self.textures[texture];
                    let ox = f64::from(*x)
                        - if *centered {
                            f64::from(tex.width / 2)
                        } else {
                            0.0
                        };
                    let oy = f64::from(*y)
                        - if *centered {
                            f64::from(tex.height / 2)
                        } else {
                            0.0
                        };
                    let corners = QuadGeometry::Rect {
                        x: ox as f32,
                        y: oy as f32,
                        width: tex.width as f32,
                        height: tex.height as f32,
                    }
                    .to_corners(0.0);
                    let inst = QuadInstance {
                        c0: corners[0],
                        c1: corners[1],
                        c2: corners[2],
                        c3: corners[3],
                        uv_rect: UvRect::FULL.as_array(),
                        neg_tint_opacity: [1.0, 1.0, 1.0, 1.0],
                        pos_tint_mask: [0.0, 0.0, 0.0, 0.0],
                        filter_hsb_blur: [0.0; 4],
                    };
                    let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("wolf mask quad instance"),
                        contents: bytemuck::bytes_of(&inst),
                        usage: wgpu::BufferUsages::VERTEX,
                    });
                    let load = match initial_clear.take() {
                        Some(c) => wgpu::LoadOp::Clear(c),
                        None => wgpu::LoadOp::Load,
                    };
                    let pipeline = if matches!(op, ScreenMaskOp::AndImage { .. }) {
                        &self.mask_and_pipeline
                    } else {
                        &self.mask_or_pipeline
                    };
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("wolf screen mask pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &self.mask_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &self.mask_pass_scene_bind_group, &[]);
                    pass.set_bind_group(1, &tex.bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.slice(..));
                    pass.draw(0..6, 0..1);
                }
            }
        }
        if let Some(c) = initial_clear {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wolf screen mask clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.mask_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(c),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        self.last_mask_ops = ops.to_vec();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_quad_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        clear: Option<wgpu::Color>,
        quads: &[DrawQuad],
        picture_filters: &BTreeMap<i32, QuadFilter>,
        picture_hsb_hue_lock: &BTreeSet<i32>,
        render_scale: u32,
    ) -> Result<(), RenderError> {
        let (instances, batches) = plan_draw_batches_full(
            quads,
            picture_filters,
            picture_hsb_hue_lock,
            render_scale,
            |key| self.textures.get(key).map(|t| [t.width, t.height]),
        );
        for batch in &batches {
            if !self.textures.contains_key(&batch.texture) {
                return Err(RenderError::MissingTexture(format!("{:?}", batch.texture)));
            }
        }
        let instance_buf = (!instances.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("wolf quad instances"),
                contents: bytemuck::cast_slice(&instances),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });

        let load = match clear {
            Some(c) => wgpu::LoadOp::Clear(c),
            None => wgpu::LoadOp::Load,
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wolf quad pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        if let Some(buf) = &instance_buf {
            pass.set_bind_group(0, &self.scene_bind_group, &[]);
            pass.set_vertex_buffer(0, buf.slice(..));
            for batch in &batches {
                let pipeline = match batch.pipeline {
                    QuadPipelineKind::Normal => &self.normal_pipeline,
                    QuadPipelineKind::Add => &self.add_pipeline,
                    QuadPipelineKind::Sub => &self.sub_pipeline,
                    QuadPipelineKind::Multiply => &self.multiply_pipeline,
                    QuadPipelineKind::PositiveTint => &self.positive_tint_pipeline,
                };
                let tex = &self.textures[&batch.texture];
                let tex_bg = if batch.linear_filter {
                    &tex.linear_bind_group
                } else {
                    &tex.bind_group
                };
                pass.set_pipeline(pipeline);
                pass.set_bind_group(1, tex_bg, &[]);
                pass.draw(0..6, batch.instance_start..batch.instance_start + batch.instance_count);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_post_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        primary_view: &wgpu::TextureView,
        secondary_view: &wgpu::TextureView,
        mask_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
        uniforms: PostUniforms,
    ) {
        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wolf post pass uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf post pass bind group"),
            layout: &self.post_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(primary_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(secondary_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wolf post pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: output_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.draw(0..3, 0..1);
    }
}

fn create_quad_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fs_entry: &str,
    format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
    label: &str,
) -> wgpu::RenderPipeline {
    let attributes = wgpu::vertex_attr_array![
        0 => Float32x2,
        1 => Float32x2,
        2 => Float32x2,
        3 => Float32x2,
        4 => Float32x4,
        5 => Float32x4,
        6 => Float32x4,
        7 => Float32x4,
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<QuadInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &attributes,
            })],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs_entry),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_post_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fs_entry: &str,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    label: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_fullscreen"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs_entry),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_render_target(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    viewport: [u32; 2],
    label: &str,
) -> RenderTarget {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: viewport[0],
            height: viewport[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    RenderTarget { texture, view }
}

fn create_mask_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    viewport: [u32; 2],
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wolf screen mask"),
        size: wgpu::Extent3d {
            width: viewport[0],
            height: viewport[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let zero = vec![0u8; viewport[0] as usize * viewport[1] as usize * 4];
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &zero,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(viewport[0] * 4),
            rows_per_image: Some(viewport[1]),
        },
        wgpu::Extent3d {
            width: viewport[0],
            height: viewport[1],
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wolf_core::render_scene::{QuadGeometry, RenderLayer, UvRect};

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wgsl_shaders_validate_with_strict_portable_naga_capabilities() {
        for (name, source) in [("quad.wgsl", QUAD_WGSL), ("post.wgsl", POST_WGSL)] {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|e| panic!("failed to parse {name}: {e}"));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("failed to validate {name}: {e}"));
        }
        assert_eq!(std::mem::size_of::<SceneUniforms>(), 32);
        assert_eq!(std::mem::size_of::<QuadInstance>(), 96);
        assert_eq!(std::mem::size_of::<PostUniforms>(), 80);
    }

    #[test]
    fn draw_batch_planner_merges_plain_quads_and_splits_two_pass_positive_tint() {
        let make = |tex: &str, blend: BlendMode, tint: [i16; 3]| DrawQuad {
            layer: RenderLayer::MapPicture(1),
            texture: TextureRef::ImagePath(tex.into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: tint,
            blend,
            masked: false,
        };
        let quads = vec![
            make("a.png", BlendMode::Normal, [0, 0, 0]),
            make("a.png", BlendMode::Normal, [-40, 0, 0]),
            make("a.png", BlendMode::Multiply, [50, -20, 0]),
            make("a.png", BlendMode::Normal, [0, 0, 0]),
        ];
        let (instances, batches) = plan_draw_batches(&quads);
        assert_eq!(instances.len(), 4);
        assert_eq!(batches.len(), 4);
        assert_eq!(batches[0].pipeline, QuadPipelineKind::Normal);
        assert_eq!((batches[0].instance_start, batches[0].instance_count), (0, 2));
        // Positive-tinted Multiply quad emits Pass 1 Multiply then Pass 2 PositiveTint
        assert_eq!(batches[1].pipeline, QuadPipelineKind::Multiply);
        assert_eq!((batches[1].instance_start, batches[1].instance_count), (2, 1));
        assert_eq!(batches[2].pipeline, QuadPipelineKind::PositiveTint);
        assert_eq!((batches[2].instance_start, batches[2].instance_count), (2, 1));
        assert_eq!(batches[3].pipeline, QuadPipelineKind::Normal);
        assert_eq!((batches[3].instance_start, batches[3].instance_count), (3, 1));
    }

    #[test]
    fn plan_draw_batches_with_filters_populates_instance_hsb_and_blur() {
        let mut filters = BTreeMap::new();
        filters.insert(
            65_000,
            QuadFilter {
                hsb: [-50.0, -255.0, -100.0],
                blur_radius: 5,
            },
        );
        let quads = vec![
            DrawQuad {
                layer: RenderLayer::MapPicture(65_000),
                texture: TextureRef::ImagePath("portrait.png".into()),
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 64.0,
                    height: 64.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            },
            DrawQuad {
                layer: RenderLayer::MapPicture(65_001),
                texture: TextureRef::ImagePath("portrait.png".into()),
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 64.0,
                    y: 0.0,
                    width: 64.0,
                    height: 64.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            },
        ];
        let (instances, batches) = plan_draw_batches_with_filters(&quads, &filters);
        assert_eq!(instances.len(), 2);
        assert_eq!(batches.len(), 1); // same texture & blend stays batched via per-instance filter!
        assert_eq!(instances[0].filter_hsb_blur, [-50.0, -255.0, -100.0, 5.0]);
        assert_eq!(instances[1].filter_hsb_blur, [0.0, 0.0, 0.0, 0.0]);

        // HueType=1 (`hue_lock`) packs +32.0 into `filter_hsb_blur[3]` and stays active even at `[0,0,0]`!
        let mut locks = BTreeSet::new();
        locks.insert(65_000);
        locks.insert(65_001);
        let (locked_instances, _) =
            plan_draw_batches_with_filters_and_locks(&quads, &filters, &locks);
        assert_eq!(locked_instances[0].filter_hsb_blur, [-50.0, -255.0, -100.0, 37.0]);
        assert_eq!(locked_instances[1].filter_hsb_blur, [0.0, 0.0, 0.0, 32.0]);
    }

    #[test]
    fn linear_filter_selects_only_strictly_downscaled_full_uv_pictures() {
        let make_quad = |layer: RenderLayer, tex: TextureRef, uv: UvRect, w: f32, h: f32| DrawQuad {
            layer,
            texture: tex,
            uv,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: w,
                height: h,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let img = TextureRef::ImagePath("Picture/still.png".into());
        // 1. 640x480 Title.jpg drawn into 320x240 logical at render_scale=2 -> 640x480 physical (1:1 -> Nearest!)
        assert!(!should_use_linear_filter(
            &make_quad(RenderLayer::UiPicture(1), img.clone(), UvRect::FULL, 320.0, 240.0),
            [640, 480],
            2,
        ));
        // 2. 2000x1500 CG drawn into 320x240 logical at render_scale=2 -> 640x480 physical (downscaled -> Linear!)
        assert!(should_use_linear_filter(
            &make_quad(RenderLayer::UiPicture(1), img.clone(), UvRect::FULL, 320.0, 240.0),
            [2000, 1500],
            2,
        ));
        // 3. Sub-rect UV (sprite sheet / 9-slice) -> ALWAYS Nearest even when downscaled!
        assert!(!should_use_linear_filter(
            &make_quad(
                RenderLayer::UiPicture(1),
                img.clone(),
                UvRect { u_min: 0.0, v_min: 0.0, u_max: 0.5, v_max: 1.0 },
                100.0,
                100.0,
            ),
            [2000, 1500],
            2,
        ));
        // 4. Map tile / actor -> ALWAYS Nearest!
        assert!(!should_use_linear_filter(
            &make_quad(RenderLayer::MapTilePriority0, img, UvRect::FULL, 16.0, 16.0),
            [256, 256],
            2,
        ));
        // 5. DynamicText -> ALWAYS Nearest (1:1 at render_scale)!
        assert!(!should_use_linear_filter(
            &make_quad(
                RenderLayer::UiPicture(2),
                TextureRef::DynamicText { picture_id: 2, revision: 1 },
                UvRect::FULL,
                100.0,
                20.0,
            ),
            [200, 40],
            2,
        ));
    }
}
