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

mod atlas;
mod batch;
mod device_health;
mod encode;
mod filter_bake;
mod filter_cache;
mod pipelines;
mod post;
mod texture_cache;
mod textures;
mod tiling;
mod uniforms;

pub use atlas::{
    ATLAS_GUTTER_PX, ATLAS_MAX_TEXTURE_DIM, AtlasPlacement, DEFAULT_ATLAS_PAGE_SIZE,
    DEFAULT_MAX_ATLAS_PAGES, TextureAtlasStats, texture_is_atlas_eligible, uv_within_unit_bounds,
};
pub use batch::{
    PlannedBatch, QuadPipelineKind, plan_draw_batches, plan_draw_batches_for_scene,
    plan_draw_batches_with_filters, plan_draw_batches_with_filters_and_locks,
};
pub use device_health::{GpuDeviceHealth, MAX_GPU_ERROR_MESSAGE_LEN, truncate_gpu_error};
pub use filter_cache::{
    BakedFilterCache, BakedFilterCacheStats, BakedFilterKey, DEFAULT_MAX_BAKED_FILTER_BYTES,
    DEFAULT_MAX_BAKED_FILTER_ENTRIES,
};
pub use texture_cache::{
    CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES, DEFAULT_MAX_TEXTURE_CACHE_BYTES, GpuTextureCache,
    TextureCacheStats, compute_tiled_byte_size, texture_is_evictable,
};
pub use tiling::{TextureTileRect, compute_texture_tiles, split_quad_across_tiles};
pub use uniforms::{PostUniforms, QuadInstance, SceneUniforms};

use atlas::ShelfTextureAtlas;
use pipelines::{
    CompositorLayouts, GpuTextureEntry, PostPassParams, PostPipelines, QuadPipelines, RenderTarget,
    create_layouts_and_samplers, create_mask_texture, create_post_pipelines,
    create_post_uniform_buffer, create_quad_pipelines, create_render_target,
    create_scene_bind_group, record_post_pass_raw, write_post_uniform_buf,
};
use std::collections::BTreeMap;
use wgpu::util::DeviceExt;
use wolf_core::render_scene::{ScreenMaskOp, TextureRef};

#[cfg(test)]
use batch::{BatchPlanOptions, plan_draw_batches_full, should_use_linear_filter};
#[cfg(test)]
use tiling::extract_tile_rgba;

/// WGSL source for the instanced 2D quad compositor.
pub const QUAD_WGSL: &str = include_str!("quad.wgsl");

/// WGSL source for full-screen tone/flash/zoom/transition post-processing.
pub const POST_WGSL: &str = include_str!("post.wgsl");

const INITIAL_INSTANCE_CAPACITY: usize = 256;

/// Complete `wgpu` 2D compositor for `wolf-core` [`wolf_core::render_scene::RenderScene`] frames.
pub struct WgpuCompositor {
    target_format: wgpu::TextureFormat,
    viewport: [u32; 2],

    // Layouts, samplers & pipelines
    layouts: CompositorLayouts,
    quad_pipelines: QuadPipelines,
    post_pipelines: PostPipelines,

    // Persistent GPU resources
    scene_uniform_buffer: wgpu::Buffer,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    post_uniform_buffers: Vec<wgpu::Buffer>,
    mask_texture: wgpu::Texture,
    mask_view: wgpu::TextureView,
    _dummy_mask_texture: wgpu::Texture,
    scene_bind_group: wgpu::BindGroup,
    mask_pass_scene_bind_group: wgpu::BindGroup,
    offscreen_a: RenderTarget,
    offscreen_b: RenderTarget,
    map_target: RenderTarget,
    /// Lazily allocated scratch render target for separable H-blur on `map_target` (`290[map] 0xD2`).
    map_blur_target: Option<RenderTarget>,
    /// Tracks which offscreen render target (`offscreen_a` vs `offscreen_b`) holds the most
    /// recently encoded complete scene prior to transition overlay, for `capture_current_offscreen`.
    last_active_is_a: bool,
    /// `true` when `offscreen_a`/`offscreen_b` holds the most recently encoded scene; `false`
    /// after direct-to-surface fast-path frames until materialized via [`Self::encode_scene_offscreen_only`].
    offscreen_holds_last_scene: bool,

    // Texture cache, dynamic small-texture shelf atlas, baked filter cache & screen mask tracking
    textures: GpuTextureCache<GpuTextureEntry>,
    atlas: ShelfTextureAtlas,
    next_texture_revision: u64,
    frame_generation: u64,
    baked_filters: BakedFilterCache<GpuTextureEntry>,
    dynamic_hashes: BTreeMap<u64, (u32, u32, u64)>,
    last_mask_ops: Vec<ScreenMaskOp>,
    mask_dirty: bool,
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

        let layouts = create_layouts_and_samplers(device);
        let quad_pipelines = create_quad_pipelines(device, &layouts, &quad_shader, target_format);
        let post_pipelines = create_post_pipelines(device, &layouts, &post_shader, target_format);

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
        let scene_bind_group = create_scene_bind_group(
            device,
            &layouts.scene_bind_group_layout,
            &scene_uniform_buffer,
            &mask_view,
            &layouts.nearest_sampler,
            "wolf scene bind group",
        );
        // Separate bind group referencing a 1x1 dummy mask so GPU passes writing into `mask_view`
        // never alias `@group(0) @binding(1)`.
        let mask_pass_scene_bind_group = create_scene_bind_group(
            device,
            &layouts.scene_bind_group_layout,
            &scene_uniform_buffer,
            &dummy_mask_view,
            &layouts.nearest_sampler,
            "wolf mask pass scene bind group",
        );

        let offscreen_a = create_render_target(device, target_format, viewport, "wolf offscreen A");
        let offscreen_b = create_render_target(device, target_format, viewport, "wolf offscreen B");
        let map_target = create_render_target(device, target_format, viewport, "wolf map target");

        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wolf quad instance buffer"),
            size: (INITIAL_INSTANCE_CAPACITY * size_of::<QuadInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let post_uniform_buffers = (0..4).map(|_| create_post_uniform_buffer(device)).collect();

        let mut compositor = Self {
            target_format,
            viewport,
            layouts,
            quad_pipelines,
            post_pipelines,
            scene_uniform_buffer,
            instance_buffer,
            instance_capacity: INITIAL_INSTANCE_CAPACITY,
            post_uniform_buffers,
            mask_texture,
            mask_view,
            _dummy_mask_texture: dummy_mask_texture,
            scene_bind_group,
            mask_pass_scene_bind_group,
            offscreen_a,
            offscreen_b,
            map_target,
            map_blur_target: None,
            last_active_is_a: true,
            offscreen_holds_last_scene: false,
            textures: GpuTextureCache::default(),
            atlas: ShelfTextureAtlas::default(),
            next_texture_revision: 1,
            frame_generation: 0,
            baked_filters: BakedFilterCache::default(),
            dynamic_hashes: BTreeMap::new(),
            last_mask_ops: Vec::new(),
            mask_dirty: false,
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
        self.scene_bind_group = create_scene_bind_group(
            device,
            &self.layouts.scene_bind_group_layout,
            &self.scene_uniform_buffer,
            &self.mask_view,
            &self.layouts.nearest_sampler,
            "wolf scene bind group",
        );
        self.offscreen_a =
            create_render_target(device, self.target_format, viewport, "wolf offscreen A");
        self.offscreen_b =
            create_render_target(device, self.target_format, viewport, "wolf offscreen B");
        self.map_target =
            create_render_target(device, self.target_format, viewport, "wolf map target");
        self.map_blur_target = None;
        self.last_active_is_a = true;
        self.offscreen_holds_last_scene = false;
        self.last_mask_ops.clear();
        self.mask_dirty = false;
    }

    /// Configures whether eligible small textures (`<= 128×128`) pack into the dynamic shelf atlas.
    ///
    /// Enabled by default; disabling before uploading textures provides a clean A/B differential
    /// baseline against standalone per-texture draw calls.
    pub fn set_atlas_enabled(&mut self, enabled: bool) {
        self.atlas.set_enabled(enabled);
    }

    /// Returns `true` when dynamic small-texture shelf atlas admission is enabled.
    #[inline]
    pub const fn atlas_enabled(&self) -> bool {
        self.atlas.is_enabled()
    }

    /// Configures the maximum number of concurrently allocated `2048×2048` atlas pages
    /// (default `4` pages = `64 MiB`).
    pub fn set_atlas_max_pages(&mut self, max_pages: usize) {
        self.atlas.set_max_pages(max_pages);
        self.reclaim_cold_atlas_pages_without_encoder(self.frame_generation);
    }

    /// Returns allocation, packing, page-reset, and last-frame batching telemetry for the dynamic
    /// small-texture shelf atlas.
    #[inline]
    pub fn atlas_stats(&self) -> TextureAtlasStats {
        self.atlas.stats()
    }

    /// Configures the VRAM byte budget for the ordinary GPU texture LRU cache and immediately
    /// evicts eligible cold textures from prior frames if currently over budget.
    pub fn set_max_texture_cache_bytes(&mut self, bytes: usize) {
        self.textures.set_max_bytes(bytes);
        self.evict_cold_textures();
    }

    /// Returns the configured maximum VRAM byte budget for ordinary GPU textures.
    #[inline]
    pub const fn max_texture_cache_bytes(&self) -> usize {
        self.textures.max_bytes()
    }

    /// Returns resident entries, resident bytes (including allocated atlas pages), budget, hits,
    /// and eviction telemetry for the ordinary GPU texture cache.
    #[inline]
    pub fn texture_cache_stats(&self) -> TextureCacheStats {
        self.textures.stats()
    }

    /// Evicts cold evictable textures (`last_used_frame < frame_generation`) until within budget,
    /// invalidating any derived baked conversion filter textures. Returns the count evicted.
    pub fn evict_cold_textures(&mut self) -> usize {
        self.reclaim_cold_atlas_pages_without_encoder(self.frame_generation);
        self.evict_cold_textures_below(self.frame_generation)
    }

    pub(super) fn evict_cold_textures_below(&mut self, min_pinned_frame: u64) -> usize {
        let evicted = self.textures.evict_cold_below(min_pinned_frame);
        let count = evicted.len();
        for key in evicted {
            self.baked_filters.invalidate_texture(&key);
        }
        count
    }

    /// Returns diagnostic statistics for the GPU-baked conversion filter LRU cache.
    #[inline]
    pub const fn baked_filter_stats(&self) -> BakedFilterCacheStats {
        self.baked_filters.stats()
    }

    /// Returns total estimated VRAM bytes occupied by resident GPU-baked conversion filter textures.
    #[inline]
    pub const fn baked_filter_bytes(&self) -> usize {
        self.baked_filters.total_bytes()
    }

    /// Clears all cached GPU-baked filtered textures.
    pub fn clear_baked_filters(&mut self) {
        self.baked_filters.clear();
    }

    fn allocate_texture_revision(&mut self) -> u64 {
        let rev = self.next_texture_revision;
        self.next_texture_revision = self.next_texture_revision.wrapping_add(1).max(1);
        rev
    }

    /// Returns `true` when `offscreen_a`/`offscreen_b` holds the most recently encoded scene
    /// (so `capture_current_offscreen` can copy directly without re-encoding).
    #[inline]
    pub const fn offscreen_holds_last_scene(&self) -> bool {
        self.offscreen_holds_last_scene
    }

    fn ensure_instance_buffer(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        instances: &[QuadInstance],
    ) {
        if instances.is_empty() {
            return;
        }
        if instances.len() > self.instance_capacity {
            let new_cap = instances.len().next_power_of_two().max(256);
            self.instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wolf quad instance buffer"),
                size: (new_cap * size_of::<QuadInstance>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.instance_capacity = new_cap;
        }
        queue.write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(instances));
    }

    fn write_post_uniform(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: usize,
        uniforms: &PostUniforms,
    ) {
        write_post_uniform_buf(
            &mut self.post_uniform_buffers,
            device,
            queue,
            slot,
            uniforms,
        );
    }

    fn record_post_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        params: &PostPassParams<'_>,
    ) {
        record_post_pass_raw(
            device,
            encoder,
            &self.layouts.post_bind_group_layout,
            params,
        );
    }
}

#[cfg(test)]
mod tests;
