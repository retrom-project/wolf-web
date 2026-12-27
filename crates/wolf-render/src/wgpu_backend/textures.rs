//! GPU texture upload/tiling, dynamic/video/gradient management, offscreen capture, and screen mask composition.

use super::WgpuCompositor;
use super::atlas::texture_is_atlas_eligible;
use super::pipelines::{
    GpuTextureEntry, GpuTextureTile, create_texture_bind_groups, fnv1a_hash_bytes,
};
use super::texture_cache::{GpuTextureCache, compute_tiled_byte_size};
use super::tiling::{TextureTileRect, compute_texture_tiles, extract_tile_rgba};
use super::uniforms::QuadInstance;
use crate::RenderError;
use crate::software::SoftwareTexture;
use std::collections::BTreeMap;
use wgpu::util::DeviceExt;
use wolf_core::render_scene::{
    DynamicRgbaImage, GradientSpec, QuadGeometry, RenderScene, ScreenMaskOp, TextureRef,
    TransitionKind, UvRect,
};

impl WgpuCompositor {
    /// Uploads or replaces an RGBA8 texture associated with `key`.
    ///
    /// Automatically splits textures whose width or height exceeds `device.limits().max_texture_dimension_2d`
    /// into virtual GPU texture tiles (e.g., `320×14640` tilesets or `12800×960` spritesheets) while
    /// preserving exact 1:1 texels and zero overhead on normal-sized textures.
    ///
    /// When the GPU ordinary texture cache exceeds its configured byte budget, each upload evicts
    /// strictly older cold textures (`last_used_frame < self.frame_generation`) in LRU order.
    /// Callers performing a multi-texture upload burst for a scene that also reuses resident
    /// textures from earlier frames (`N-2` or older) must call [`Self::pin_scene_textures`] for
    /// that scene beforehand so those reused textures are pinned before any upload-burst eviction.
    pub fn upload_rgba_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        let w = width.max(1);
        let h = height.max(1);
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        let tile_rects = compute_texture_tiles(w, h, max_dim);
        let single_exact = tile_rects.len() == 1
            && rgba.len() == (w as usize).saturating_mul(h as usize).saturating_mul(4);

        // Reuse the existing GPU texture in-place for per-frame video updates when dimensions
        // match, and always evict superseded `frame_index` entries for the same `picture_id` so
        // streaming video playback never leaks VRAM.
        if let TextureRef::Video { picture_id, .. } = key
            && self.try_reuse_video_texture(
                queue,
                &key,
                picture_id,
                [width, height],
                single_exact,
                rgba,
            )
        {
            return;
        }

        // Pack eligible small textures (`<= 128×128`) into the dynamic shelf atlas with a `1px`
        // clamped gutter so consecutive small primitives merge into a single instanced draw call.
        if tile_rects.len() == 1 && texture_is_atlas_eligible(&key, w, h) {
            let max_bytes = self.textures.max_bytes();
            let frame_gen = self.frame_generation;
            let textures = &mut self.textures;
            let baked_filters = &mut self.baked_filters;
            if let Some(placement) = self.atlas.try_pack_and_upload(
                device,
                queue,
                &self.layouts,
                max_bytes,
                [w, h],
                rgba,
                |page_bytes| {
                    let target = max_bytes.saturating_sub(page_bytes);
                    if textures.total_resident_bytes() > target {
                        for evicted_key in textures.evict_cold_below_target(frame_gen, target) {
                            baked_filters.invalidate_texture(&evicted_key);
                        }
                    }
                },
            ) {
                self.textures
                    .set_external_bytes(self.atlas.resident_bytes());
                let revision = self.allocate_texture_revision();
                let pin_frame = self.frame_generation;
                self.baked_filters.invalidate_texture(&key);
                if let Some(prev) = self.textures.insert(
                    key,
                    GpuTextureEntry {
                        width,
                        height,
                        byte_size: 0,
                        revision,
                        tile_rects,
                        tiles: Vec::new(),
                        atlas: Some(placement),
                    },
                    0,
                    pin_frame,
                ) && let Some(old_placement) = prev.atlas
                {
                    self.atlas.mark_slot_freed(old_placement);
                }
                self.evict_cold_textures_below(self.frame_generation);
                return;
            }
        }

        let mut tiles = Vec::with_capacity(tile_rects.len());
        for &rect in &tile_rects {
            let owned;
            let tile_bytes: &[u8] = if single_exact {
                rgba
            } else {
                owned = extract_tile_rgba(rgba, w, rect);
                &owned
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("wolf 2d texture"),
                size: wgpu::Extent3d {
                    width: rect.width,
                    height: rect.height,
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
                tile_bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(rect.width * 4),
                    rows_per_image: Some(rect.height),
                },
                wgpu::Extent3d {
                    width: rect.width,
                    height: rect.height,
                    depth_or_array_layers: 1,
                },
            );
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let (bind_group, linear_bind_group) = create_texture_bind_groups(
                device,
                &self.layouts,
                &view,
                "wolf texture bind group",
                "wolf texture linear bind group",
            );
            tiles.push(GpuTextureTile {
                rect,
                _texture: texture,
                view,
                bind_group,
                linear_bind_group,
            });
        }
        let byte_size = compute_tiled_byte_size(&tile_rects, 4);
        let revision = self.allocate_texture_revision();
        let pin_frame = self.frame_generation;
        self.baked_filters.invalidate_texture(&key);
        if let Some(prev) = self.textures.insert(
            key,
            GpuTextureEntry {
                width,
                height,
                byte_size,
                revision,
                tile_rects,
                tiles,
                atlas: None,
            },
            byte_size,
            pin_frame,
        ) && let Some(old_placement) = prev.atlas
        {
            self.atlas.mark_slot_freed(old_placement);
        }
        // Reclaim strictly older cold textures during multi-texture upload bursts without ever
        // evicting textures from the immediately preceding frame or the active upload burst.
        self.evict_cold_textures_below(self.frame_generation);
    }

    fn try_reuse_video_texture(
        &mut self,
        queue: &wgpu::Queue,
        key: &TextureRef,
        picture_id: i32,
        dims: [u32; 2],
        single_exact: bool,
        rgba: &[u8],
    ) -> bool {
        let [width, height] = dims;
        let w = width.max(1);
        let h = height.max(1);
        let old_keys = self.textures.video_keys_for_picture(picture_id);
        let mut reusable: Option<GpuTextureEntry> = None;
        for old_key in old_keys {
            if let Some(entry) = self.textures.remove(&old_key)
                && reusable.is_none()
                && single_exact
                && entry.width == width
                && entry.height == height
                && entry.tiles.len() == 1
                && entry.tiles[0].rect.width == w
                && entry.tiles[0].rect.height == h
            {
                reusable = Some(entry);
            }
        }
        let Some(mut existing) = reusable else {
            return false;
        };
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &existing.tiles[0]._texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        existing.revision = self.allocate_texture_revision();
        let byte_size = existing.byte_size;
        let pin_frame = self.frame_generation;
        self.baked_filters.invalidate_texture(key);
        self.textures
            .insert(key.clone(), existing, byte_size, pin_frame);
        true
    }

    /// Evicts any cached GPU video texture belonging to `picture_id` in `O(log V)` time.
    pub fn remove_video_texture(&mut self, picture_id: i32) {
        for key in self.textures.video_keys_for_picture(picture_id) {
            self.textures.remove(&key);
            self.baked_filters.invalidate_texture(&key);
        }
    }

    /// Evicts all cached GPU video textures (e.g., on `ReturnToTitle`) in `O(V log N)` time.
    pub fn clear_video_textures(&mut self) {
        for key in self.textures.all_video_keys() {
            self.textures.remove(&key);
            self.baked_filters.invalidate_texture(&key);
        }
    }

    /// Synchronizes `TextureRef::DynamicRgba` GPU textures with `dynamic_images`:
    /// uploads new or modified dynamic images and evicts stale IDs no longer referenced.
    pub fn sync_dynamic_images(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), RenderError> {
        self.textures.retain(|k, _| {
            !matches!(k, TextureRef::DynamicRgba { image_id } if !dynamic_images.contains_key(image_id))
        });
        self.baked_filters.invalidate_matching(|k| {
            matches!(k, TextureRef::DynamicRgba { image_id } if !dynamic_images.contains_key(image_id))
        });
        self.dynamic_hashes
            .retain(|image_id, _| dynamic_images.contains_key(image_id));
        for (&image_id, img) in dynamic_images {
            let expected = (img.width as usize)
                .checked_mul(img.height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| {
                    RenderError::InvalidDimensions("dynamic image size overflow".into())
                })?;
            if img.width == 0 || img.height == 0 || img.rgba.len() != expected {
                return Err(RenderError::InvalidDimensions(format!(
                    "dynamic image {image_id} expected {expected} bytes for {}x{}, got {}",
                    img.width,
                    img.height,
                    img.rgba.len()
                )));
            }
            let hash = fnv1a_hash_bytes(&img.rgba);
            let sig = (img.width, img.height, hash);
            let key = TextureRef::DynamicRgba { image_id };
            if self.textures.contains_key(&key) && self.dynamic_hashes.get(&image_id) == Some(&sig)
            {
                continue;
            }
            self.upload_rgba_texture(device, queue, key, img.width, img.height, &img.rgba);
            self.dynamic_hashes.insert(image_id, sig);
        }
        Ok(())
    }

    /// Evicts all cached `TextureRef::DynamicRgba` GPU textures (e.g., on reset / `ReturnToTitle`).
    pub fn clear_dynamic_rgba_textures(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::DynamicRgba { .. }));
        self.baked_filters
            .invalidate_matching(|k| matches!(k, TextureRef::DynamicRgba { .. }));
        self.dynamic_hashes.clear();
    }

    /// Evicts all cached GPU `ScreenCapture` and `MapCapture` textures (e.g., on reset / `ReturnToTitle`).
    pub fn clear_capture_textures(&mut self) {
        self.textures.retain(|k, _| {
            !matches!(
                k,
                TextureRef::ScreenCapture { .. } | TextureRef::MapCapture { .. }
            )
        });
        self.baked_filters.invalidate_matching(|k| {
            matches!(
                k,
                TextureRef::ScreenCapture { .. } | TextureRef::MapCapture { .. }
            )
        });
    }

    /// Evicts all mounted-asset, dynamic text, capture, video, gradient, and dynamic RGBA GPU
    /// textures (preserving only the built-in `TextureRef::SolidWhite` texture), drops all dynamic
    /// shelf atlas pages, clears derived baked conversion filters, and invalidates cached screen
    /// mask state so a same-session VFS remount never reuses stale textures or pixels.
    pub fn clear_all_textures(&mut self) {
        self.textures
            .retain(|k, _| matches!(k, TextureRef::SolidWhite));
        self.atlas.clear_all_pages();
        self.textures
            .set_external_bytes(self.atlas.resident_bytes());
        self.baked_filters.clear();
        self.dynamic_hashes.clear();
        self.last_mask_ops.clear();
        self.mask_dirty = true;
        self.offscreen_holds_last_scene = false;
    }

    /// Pins every currently resident texture referenced by `scene` to the current frame generation
    /// so pre-frame texture uploads never evict assets needed by the upcoming render pass.
    pub fn pin_scene_textures(&mut self, scene: &RenderScene) {
        let pin_frame = self.frame_generation;
        self.touch_scene_textures(scene, pin_frame);
    }

    pub(super) fn touch_scene_textures(&mut self, scene: &RenderScene, frame_gen: u64) {
        for quad in &scene.quads {
            if quad.opacity != 0 {
                self.textures.touch_for_frame(&quad.texture, frame_gen);
            }
        }
        if let Some(transition) = &scene.transition {
            self.textures
                .touch_for_frame(&transition.captured, frame_gen);
            if let TransitionKind::Mask { texture } = &transition.kind {
                self.textures.touch_for_frame(texture, frame_gen);
            }
        }
        for op in &scene.screen_mask_ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
            {
                self.textures.touch_for_frame(texture, frame_gen);
            }
        }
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
    pub fn upload_screen_mask(
        &mut self,
        queue: &wgpu::Queue,
        mask_r8: &[u8],
    ) -> Result<(), RenderError> {
        let expected = self.viewport[0] as usize * self.viewport[1] as usize;
        if mask_r8.len() != expected {
            return Err(RenderError::InvalidDimensions(format!(
                "screen mask expected {expected} bytes, got {}",
                mask_r8.len()
            )));
        }
        let mut rgba = vec![0u8; expected * 4];
        for (dst, &m) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(mask_r8.iter()) {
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
        self.capture_current_offscreen_as(
            device,
            encoder,
            TextureRef::ScreenCapture { capture_id },
        );
    }

    /// Captures the current rendered offscreen map-only scene into `TextureRef::MapCapture { capture_id }`.
    ///
    /// Clears `offscreen_holds_last_scene` since the offscreen target now holds a map-only snapshot
    /// rather than the full pre-transition frame.
    pub fn capture_current_offscreen_map(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        capture_id: u64,
    ) {
        self.capture_current_offscreen_as(device, encoder, TextureRef::MapCapture { capture_id });
        self.offscreen_holds_last_scene = false;
    }

    fn capture_current_offscreen_as(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        key: TextureRef,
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
        let (bind_group, linear_bind_group) = create_texture_bind_groups(
            device,
            &self.layouts,
            &view,
            "wolf capture bind group",
            "wolf capture linear bind group",
        );
        let rect = TextureTileRect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        let bpp = self.target_format.block_copy_size(None).unwrap_or(4) as usize;
        let byte_size = compute_tiled_byte_size(std::slice::from_ref(&rect), bpp);
        let revision = self.allocate_texture_revision();
        let pin_frame = self.frame_generation.max(1);
        self.baked_filters.invalidate_texture(&key);
        if let Some(prev) = self.textures.insert(
            key,
            GpuTextureEntry {
                width: w,
                height: h,
                byte_size,
                revision,
                tile_rects: vec![rect],
                tiles: vec![GpuTextureTile {
                    rect,
                    _texture: tex,
                    view,
                    bind_group,
                    linear_bind_group,
                }],
                atlas: None,
            },
            byte_size,
            pin_frame,
        ) && let Some(old_placement) = prev.atlas
        {
            self.atlas.mark_slot_freed(old_placement);
        }
    }

    /// Resolves `key` from `textures`, falling back to the active uploaded frame for
    /// `TextureRef::Video { picture_id, .. }` when a newer decoded frame superseded `frame_index`
    /// in-place before `last_scene` / `<SCREENSHOT>` re-materialized (`時空王国クロナドミノ` P0).
    pub(super) fn lookup_texture_in<'a>(
        textures: &'a GpuTextureCache<GpuTextureEntry>,
        key: &TextureRef,
    ) -> Option<&'a GpuTextureEntry> {
        if let Some(entry) = textures.get(key) {
            return Some(entry);
        }
        if let TextureRef::Video { picture_id, .. } = key {
            return textures.get_video_for_picture(*picture_id);
        }
        None
    }

    pub(super) fn lookup_texture(&self, key: &TextureRef) -> Option<&GpuTextureEntry> {
        Self::lookup_texture_in(&self.textures, key)
    }

    /// Returns cached texture dimensions if uploaded.
    pub fn texture_dimensions(&self, key: &TextureRef) -> Option<[u32; 2]> {
        self.lookup_texture(key).map(|t| [t.width, t.height])
    }

    pub(super) fn encode_screen_mask_ops(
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
            self.mask_dirty = false;
            return Ok(());
        }

        // Only run GPU mask composition once every referenced mask image is uploaded.
        for op in ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
                && self.lookup_texture(texture).is_none()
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
                    let is_and = matches!(op, ScreenMaskOp::AndImage { .. });
                    self.encode_mask_image_op(
                        device,
                        encoder,
                        texture,
                        [*x, *y],
                        *centered,
                        is_and,
                        &mut initial_clear,
                    );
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
        self.mask_dirty = false;
        Ok(())
    }

    fn encode_mask_image_op(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &TextureRef,
        origin: [i32; 2],
        centered: bool,
        is_and: bool,
        initial_clear: &mut Option<wgpu::Color>,
    ) {
        let Some(tex) = self.lookup_texture(texture) else {
            return;
        };
        let ox = f64::from(origin[0])
            - if centered {
                f64::from(tex.width / 2)
            } else {
                0.0
            };
        let oy = f64::from(origin[1])
            - if centered {
                f64::from(tex.height / 2)
            } else {
                0.0
            };
        let pipeline = if is_and {
            &self.quad_pipelines.mask_and
        } else {
            &self.quad_pipelines.mask_or
        };
        if let Some(placement) = tex.atlas {
            let Some(page) = self.atlas.page(placement.page_index) else {
                return;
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
                uv_rect: placement.map_uv(UvRect::FULL),
                neg_tint_opacity: [1.0, 1.0, 1.0, 1.0],
                pos_tint_mask: [0.0, 0.0, 0.0, 0.0],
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
            pass.set_bind_group(1, &page.bind_group, &[]);
            pass.set_vertex_buffer(0, buf.slice(..));
            pass.draw(0..6, 0..1);
            return;
        }
        for tile in &tex.tiles {
            let corners = QuadGeometry::Rect {
                x: (ox + f64::from(tile.rect.x)) as f32,
                y: (oy + f64::from(tile.rect.y)) as f32,
                width: tile.rect.width as f32,
                height: tile.rect.height as f32,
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
            pass.set_bind_group(1, &tile.bind_group, &[]);
            pass.set_vertex_buffer(0, buf.slice(..));
            pass.draw(0..6, 0..1);
        }
    }
}
