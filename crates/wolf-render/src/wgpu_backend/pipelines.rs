//! `wgpu` bind group layouts, render pipelines, render targets, and post-pass submission helpers.

use super::atlas::AtlasPlacement;
use super::tiling::TextureTileRect;
use super::uniforms::{PostUniforms, QuadInstance, SceneUniforms};
use std::num::NonZeroU64;

pub(super) struct GpuTextureTile {
    pub(super) rect: TextureTileRect,
    pub(super) _texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) bind_group: wgpu::BindGroup,
    pub(super) linear_bind_group: wgpu::BindGroup,
}

pub(super) struct GpuTextureEntry {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) byte_size: usize,
    pub(super) revision: u64,
    pub(super) tile_rects: Vec<TextureTileRect>,
    pub(super) tiles: Vec<GpuTextureTile>,
    /// When `Some`, pixel storage lives inside `WgpuCompositor::atlas` page `page_index` rather
    /// than standalone `tiles` (which is empty).
    pub(super) atlas: Option<AtlasPlacement>,
}

pub(super) struct RenderTarget {
    pub(super) texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
}

pub(super) struct CompositorLayouts {
    pub(super) scene_bind_group_layout: wgpu::BindGroupLayout,
    pub(super) texture_bind_group_layout: wgpu::BindGroupLayout,
    pub(super) post_bind_group_layout: wgpu::BindGroupLayout,
    pub(super) nearest_sampler: wgpu::Sampler,
    pub(super) linear_sampler: wgpu::Sampler,
}

pub(super) struct QuadPipelines {
    pub(super) normal_fast: wgpu::RenderPipeline,
    pub(super) normal: wgpu::RenderPipeline,
    pub(super) add: wgpu::RenderPipeline,
    pub(super) sub: wgpu::RenderPipeline,
    pub(super) multiply: wgpu::RenderPipeline,
    pub(super) positive_tint: wgpu::RenderPipeline,
    pub(super) mask_and: wgpu::RenderPipeline,
    pub(super) mask_or: wgpu::RenderPipeline,
}

pub(super) struct PostPipelines {
    pub(super) screen_tone: wgpu::RenderPipeline,
    pub(super) screen_flash: wgpu::RenderPipeline,
    pub(super) screen_blur: wgpu::RenderPipeline,
    pub(super) screen_hsb: wgpu::RenderPipeline,
    pub(super) zoom_blit: wgpu::RenderPipeline,
    pub(super) transition_fade: wgpu::RenderPipeline,
    pub(super) transition_mask: wgpu::RenderPipeline,
    pub(super) bake_color: wgpu::RenderPipeline,
    pub(super) bake_blur: wgpu::RenderPipeline,
}

/// Parameters describing one fullscreen post-processing or filter-baking render pass.
pub(super) struct PostPassParams<'a> {
    pub(super) pipeline: &'a wgpu::RenderPipeline,
    pub(super) uniform_buf: &'a wgpu::Buffer,
    pub(super) primary_view: &'a wgpu::TextureView,
    pub(super) secondary_view: &'a wgpu::TextureView,
    pub(super) mask_view: &'a wgpu::TextureView,
    pub(super) sampler: &'a wgpu::Sampler,
    pub(super) output_view: &'a wgpu::TextureView,
    pub(super) load: wgpu::LoadOp<wgpu::Color>,
}

/// Shared borrowed `wgpu` submission handles threaded through internal encoding stages.
pub(super) struct EncodeContext<'a> {
    pub(super) device: &'a wgpu::Device,
    pub(super) queue: &'a wgpu::Queue,
    pub(super) encoder: &'a mut wgpu::CommandEncoder,
}

pub(super) fn create_layouts_and_samplers(device: &wgpu::Device) -> CompositorLayouts {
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

    let texture_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let sampler_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    };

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
                        min_binding_size: NonZeroU64::new(size_of::<SceneUniforms>() as u64),
                    },
                    count: None,
                },
                texture_entry(1),
                sampler_entry(2),
            ],
        });

    let texture_bind_group_layout =
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wolf quad texture"),
            entries: &[texture_entry(0), sampler_entry(1)],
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
                        min_binding_size: NonZeroU64::new(size_of::<PostUniforms>() as u64),
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
                texture_entry(3),
                sampler_entry(4),
            ],
        });

    CompositorLayouts {
        scene_bind_group_layout,
        texture_bind_group_layout,
        post_bind_group_layout,
        nearest_sampler,
        linear_sampler,
    }
}

pub(super) fn create_quad_pipelines(
    device: &wgpu::Device,
    layouts: &CompositorLayouts,
    quad_shader: &wgpu::ShaderModule,
    target_format: wgpu::TextureFormat,
) -> QuadPipelines {
    let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("wolf quad pipeline layout"),
        bind_group_layouts: &[
            Some(&layouts.scene_bind_group_layout),
            Some(&layouts.texture_bind_group_layout),
        ],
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

    QuadPipelines {
        normal_fast: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_normal_fast",
            target_format,
            normal_blend,
            "wolf quad normal fast",
        ),
        normal: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_normal",
            target_format,
            normal_blend,
            "wolf quad normal",
        ),
        add: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_add_sub",
            target_format,
            add_blend,
            "wolf quad add",
        ),
        sub: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_add_sub",
            target_format,
            sub_blend,
            "wolf quad sub",
        ),
        multiply: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_multiply",
            target_format,
            multiply_blend,
            "wolf quad multiply",
        ),
        positive_tint: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_positive_tint",
            target_format,
            positive_tint_blend,
            "wolf quad positive tint",
        ),
        mask_and: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_mask_blue",
            wgpu::TextureFormat::Rgba8Unorm,
            mask_and_blend,
            "wolf mask and",
        ),
        mask_or: create_quad_pipeline(
            device,
            &quad_layout,
            quad_shader,
            "fs_mask_blue",
            wgpu::TextureFormat::Rgba8Unorm,
            mask_or_blend,
            "wolf mask or",
        ),
    }
}

pub(super) fn create_post_pipelines(
    device: &wgpu::Device,
    layouts: &CompositorLayouts,
    post_shader: &wgpu::ShaderModule,
    target_format: wgpu::TextureFormat,
) -> PostPipelines {
    let post_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("wolf post pipeline layout"),
        bind_group_layouts: &[Some(&layouts.post_bind_group_layout)],
        immediate_size: 0,
    });

    PostPipelines {
        screen_tone: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_screen_tone",
            target_format,
            None,
            "wolf post screen tone",
        ),
        screen_flash: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_screen_flash",
            target_format,
            None,
            "wolf post screen flash",
        ),
        screen_blur: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_blur_1d",
            target_format,
            None,
            "wolf post separable blur",
        ),
        screen_hsb: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_screen_hsb",
            target_format,
            None,
            "wolf post screen hsb",
        ),
        // `map_target` accumulates premultiplied RGB + coverage alpha; composite with premultiplied alpha.
        zoom_blit: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_zoom_blit",
            target_format,
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            "wolf post zoom blit",
        ),
        transition_fade: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_transition_fade",
            target_format,
            None,
            "wolf post transition fade",
        ),
        transition_mask: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_transition_mask",
            target_format,
            None,
            "wolf post transition mask",
        ),
        bake_color: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_filter_color",
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            "wolf bake filter color",
        ),
        bake_blur: create_post_pipeline(
            device,
            &post_layout,
            post_shader,
            "fs_blur_1d",
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            "wolf bake filter blur 1d",
        ),
    }
}

pub(super) fn create_scene_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    scene_uniform_buffer: &wgpu::Buffer,
    mask_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    label: &str,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: scene_uniform_buffer.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(mask_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

pub(super) fn create_texture_bind_groups(
    device: &wgpu::Device,
    layouts: &CompositorLayouts,
    view: &wgpu::TextureView,
    nearest_label: &str,
    linear_label: &str,
) -> (wgpu::BindGroup, wgpu::BindGroup) {
    let nearest = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(nearest_label),
        layout: &layouts.texture_bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&layouts.nearest_sampler),
            },
        ],
    });
    let linear = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(linear_label),
        layout: &layouts.texture_bind_group_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&layouts.linear_sampler),
            },
        ],
    });
    (nearest, linear)
}

pub(super) fn record_post_pass_raw(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    layout: &wgpu::BindGroupLayout,
    params: &PostPassParams<'_>,
) {
    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("wolf post pass bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: params.uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(params.primary_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(params.secondary_view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(params.mask_view),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(params.sampler),
            },
        ],
    });
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("wolf post pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: params.output_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: params.load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(params.pipeline);
    pass.set_bind_group(0, &bg, &[]);
    pass.draw(0..3, 0..1);
}

pub(super) fn write_post_uniform_buf(
    buffers: &mut Vec<wgpu::Buffer>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    slot: usize,
    uniforms: &PostUniforms,
) {
    while buffers.len() <= slot {
        buffers.push(create_post_uniform_buffer(device));
    }
    queue.write_buffer(&buffers[slot], 0, bytemuck::bytes_of(uniforms));
}

pub(super) fn create_baked_render_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    label: &str,
) -> RenderTarget {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    RenderTarget { texture, view }
}

pub(super) fn create_post_uniform_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wolf post pass uniforms"),
        size: size_of::<PostUniforms>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

pub(super) fn fnv1a_hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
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
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<QuadInstance>() as u64,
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

pub(super) fn create_render_target(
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

pub(super) fn create_mask_texture(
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
