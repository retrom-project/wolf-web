//! GPU pre-baking of ordered `290[pic]` conversion filter stacks into cached textures.

use super::WgpuCompositor;
use super::filter_cache::BakedFilterKey;
use super::pipelines::{
    CompositorLayouts, EncodeContext, GpuTextureEntry, GpuTextureTile, PostPassParams,
    PostPipelines, create_baked_render_target, create_texture_bind_groups, record_post_pass_raw,
    write_post_uniform_buf,
};
use super::uniforms::PostUniforms;
use crate::RenderError;
use wolf_core::render_scene::{ConversionFilterOp, RenderScene};

struct BakePassStep {
    uniforms: PostUniforms,
    is_blur: bool,
}

fn build_bake_passes(ops: &[ConversionFilterOp]) -> Vec<BakePassStep> {
    let mut passes = Vec::with_capacity(ops.len());
    for &op in ops {
        match op.normalized() {
            ConversionFilterOp::HsbRelative {
                hue_deg,
                sat_delta,
                bright_delta,
            } => passes.push(BakePassStep {
                uniforms: PostUniforms::filter_hsb(
                    [hue_deg as f32, sat_delta as f32, bright_delta as f32],
                    false,
                ),
                is_blur: false,
            }),
            ConversionFilterOp::HsbAbsolute {
                hue_deg,
                sat_delta,
                bright_delta,
            } => passes.push(BakePassStep {
                uniforms: PostUniforms::filter_hsb(
                    [hue_deg as f32, sat_delta as f32, bright_delta as f32],
                    true,
                ),
                is_blur: false,
            }),
            ConversionFilterOp::Invert => passes.push(BakePassStep {
                uniforms: PostUniforms::filter_invert(),
                is_blur: false,
            }),
            ConversionFilterOp::Level {
                min,
                max,
                after_min,
                after_max,
            } => passes.push(BakePassStep {
                uniforms: PostUniforms::filter_level([min, max, after_min, after_max]),
                is_blur: false,
            }),
            ConversionFilterOp::GaussianBlur { radius } if radius > 0 => {
                // Separable 2-pass 1D Gaussian blur: Horizontal pass -> Vertical pass.
                for axis in [[1.0_f32, 0.0], [0.0, 1.0]] {
                    passes.push(BakePassStep {
                        uniforms: PostUniforms::blur_1d(radius, 1, axis),
                        is_blur: true,
                    });
                }
            }
            ConversionFilterOp::GaussianBlur { .. } => {}
        }
    }
    passes
}

struct BakeRunner<'a> {
    post_uniform_buffers: &'a mut Vec<wgpu::Buffer>,
    layouts: &'a CompositorLayouts,
    post_pipelines: &'a PostPipelines,
    mask_view: &'a wgpu::TextureView,
    post_slot: &'a mut usize,
}

impl BakeRunner<'_> {
    fn run_step(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        step: &BakePassStep,
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
    ) {
        let slot = *self.post_slot;
        *self.post_slot += 1;
        write_post_uniform_buf(
            self.post_uniform_buffers,
            ctx.device,
            ctx.queue,
            slot,
            &step.uniforms,
        );
        let (pipeline, sampler) = if step.is_blur {
            (&self.post_pipelines.bake_blur, &self.layouts.linear_sampler)
        } else {
            (
                &self.post_pipelines.bake_color,
                &self.layouts.nearest_sampler,
            )
        };
        record_post_pass_raw(
            ctx.device,
            ctx.encoder,
            &self.layouts.post_bind_group_layout,
            &PostPassParams {
                pipeline,
                uniform_buf: &self.post_uniform_buffers[slot],
                primary_view: src_view,
                secondary_view: src_view,
                mask_view: self.mask_view,
                sampler,
                output_view: dst_view,
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            },
        );
    }
}

impl WgpuCompositor {
    /// Ensures every filtered picture quad referenced by `scene` has an up-to-date GPU-baked
    /// texture in `self.baked_filters`, baking ordered `Vec<ConversionFilterOp>` stacks ONCE
    /// on cache miss (1-tap color passes + separable 2-pass 1D Gaussian blur).
    pub(super) fn prepare_baked_filters(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        scene: &RenderScene,
        post_slot: &mut usize,
    ) -> Result<(), RenderError> {
        if scene.picture_conversion_filters.is_empty()
            && scene.picture_filters.is_empty()
            && scene.picture_hsb_hue_lock.is_empty()
            && scene.picture_invert.is_empty()
            && scene.picture_level.is_empty()
        {
            return Ok(());
        }

        let frame_id = self.frame_generation;
        let mut to_bake: Vec<BakedFilterKey> = Vec::new();
        for quad in &scene.quads {
            if quad.opacity == 0 {
                continue;
            }
            let ops = scene.quad_conversion_ops(quad);
            if ops.is_empty() {
                continue;
            }
            let Some(src_entry) = self.lookup_texture(&quad.texture) else {
                return Err(RenderError::MissingTexture(format!("{:?}", quad.texture)));
            };
            let key = BakedFilterKey {
                texture: quad.texture.clone(),
                source_revision: src_entry.revision,
                ops: ops.into_owned(),
            };
            if self.baked_filters.touch_for_frame(&key, frame_id) {
                continue;
            }
            if !to_bake.contains(&key) {
                to_bake.push(key);
            }
        }

        for key in to_bake {
            let (baked_entry, byte_size) = self.bake_filtered_texture(ctx, &key, post_slot)?;
            self.baked_filters
                .insert_for_frame(key, baked_entry, byte_size, frame_id);
        }
        Ok(())
    }

    fn bake_filtered_texture(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        key: &BakedFilterKey,
        post_slot: &mut usize,
    ) -> Result<(GpuTextureEntry, usize), RenderError> {
        let Some(src_entry) = Self::lookup_texture_in(&self.textures, &key.texture) else {
            return Err(RenderError::MissingTexture(format!("{:?}", key.texture)));
        };
        let width = src_entry.width;
        let height = src_entry.height;
        let tile_rects = src_entry.tile_rects.clone();
        let passes = build_bake_passes(&key.ops);
        debug_assert!(!passes.is_empty());

        // When the source texture lives inside a dynamic atlas page, extract its exact `[w × h]`
        // sub-rect via GPU-to-GPU copy first so fullscreen filter/blur passes clamp cleanly to
        // the source texture's own bounds and never sample neighboring atlas slots.
        let extracted_atlas_src = if let Some(placement) = src_entry.atlas {
            let Some(page) = self.atlas.page(placement.page_index) else {
                return Err(RenderError::MissingTexture(format!("{:?}", key.texture)));
            };
            let w = placement.width.max(1);
            let h = placement.height.max(1);
            let temp_tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("wolf bake atlas extract"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            ctx.encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &page.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: placement.content_x,
                        y: placement.content_y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &temp_tex,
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
            let temp_view = temp_tex.create_view(&wgpu::TextureViewDescriptor::default());
            Some((
                temp_tex,
                temp_view,
                super::tiling::TextureTileRect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
            ))
        } else {
            None
        };

        let mut runner = BakeRunner {
            post_uniform_buffers: &mut self.post_uniform_buffers,
            layouts: &self.layouts,
            post_pipelines: &self.post_pipelines,
            mask_view: &self.mask_view,
            post_slot,
        };

        let mut bake_one_tile = |rect: super::tiling::TextureTileRect,
                                 src_view_0: &wgpu::TextureView|
         -> (GpuTextureTile, usize) {
            let tw = rect.width.max(1);
            let th = rect.height.max(1);
            let tile_bytes = (tw as usize).saturating_mul(th as usize).saturating_mul(4);

            let target_a =
                create_baked_render_target(ctx.device, tw, th, "wolf baked filter target A");
            if passes.len() <= 1 {
                if let Some(step) = passes.first() {
                    runner.run_step(ctx, step, src_view_0, &target_a.view);
                }
            } else {
                let target_b =
                    create_baked_render_target(ctx.device, tw, th, "wolf baked filter target B");
                // Parity guarantees the final pass always lands in `target_a`.
                let mut dst_is_a = (passes.len() % 2) == 1;
                for (pass_idx, step) in passes.iter().enumerate() {
                    let src_view = if pass_idx == 0 {
                        src_view_0
                    } else if dst_is_a {
                        &target_b.view
                    } else {
                        &target_a.view
                    };
                    let dst_view = if dst_is_a {
                        &target_a.view
                    } else {
                        &target_b.view
                    };
                    runner.run_step(ctx, step, src_view, dst_view);
                    dst_is_a = !dst_is_a;
                }
            }

            let (bind_group, linear_bind_group) = create_texture_bind_groups(
                ctx.device,
                runner.layouts,
                &target_a.view,
                "wolf baked filter bind group",
                "wolf baked filter linear bind group",
            );
            (
                GpuTextureTile {
                    rect,
                    _texture: target_a.texture,
                    view: target_a.view,
                    bind_group,
                    linear_bind_group,
                },
                tile_bytes,
            )
        };

        let mut baked_tiles = Vec::with_capacity(tile_rects.len().max(1));
        let mut total_bytes = 0usize;
        if let Some((_temp_tex, ref temp_view, rect)) = extracted_atlas_src {
            let (tile, bytes) = bake_one_tile(rect, temp_view);
            total_bytes = total_bytes.saturating_add(bytes);
            baked_tiles.push(tile);
        } else {
            for src_tile in &src_entry.tiles {
                let (tile, bytes) = bake_one_tile(src_tile.rect, &src_tile.view);
                total_bytes = total_bytes.saturating_add(bytes);
                baked_tiles.push(tile);
            }
        }

        Ok((
            GpuTextureEntry {
                width,
                height,
                byte_size: total_bytes,
                revision: key.source_revision,
                tile_rects,
                tiles: baked_tiles,
                atlas: None,
            },
            total_bytes,
        ))
    }
}
