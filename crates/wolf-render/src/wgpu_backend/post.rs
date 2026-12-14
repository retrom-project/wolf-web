//! Full-screen post-processing stages: map blur/HSB composite, screen tone, flash, screen blur/HSB, and transitions.

use super::WgpuCompositor;
use super::batch::PlannedBatch;
use super::encode::PlannedMapSegments;
use super::pipelines::{EncodeContext, PostPassParams, create_render_target};
use super::uniforms::PostUniforms;
use crate::RenderError;
use wolf_core::render_scene::{RenderScene, ScreenFlash, TransitionKind};

impl WgpuCompositor {
    pub(super) fn encode_stage1_map_segments(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        scene: &RenderScene,
        segments: PlannedMapSegments,
        direct_output: Option<&wgpu::TextureView>,
        clear: wgpu::Color,
        post_slot: &mut usize,
    ) {
        let render_scale = scene.effective_render_scale();
        let has_map_hsb = scene.has_map_hsb_filter();
        let has_map_blur = scene.has_map_blur_filter();
        let map_hsb_mode = if !has_map_hsb {
            0.0
        } else if scene.map_hsb_hue_lock {
            2.0
        } else {
            1.0
        };
        let has_any_map_seg = segments.iter().any(|(is_map, _)| *is_map);
        let map_h_slot = if has_any_map_seg && has_map_blur {
            if self.map_blur_target.is_none() {
                self.map_blur_target = Some(create_render_target(
                    ctx.device,
                    self.target_format,
                    self.viewport,
                    "wolf map blur target",
                ));
            }
            let slot = *post_slot;
            let h_uniforms = PostUniforms::blur_1d(scene.map_blur_radius, render_scale, [1.0, 0.0]);
            self.write_post_uniform(ctx.device, ctx.queue, slot, &h_uniforms);
            *post_slot += 1;
            Some(slot)
        } else {
            None
        };
        let map_v_slot = if has_any_map_seg {
            let slot = *post_slot;
            let v_uniforms = PostUniforms::blur_1d_with_hsb(
                if has_map_blur {
                    scene.map_blur_radius
                } else {
                    0
                },
                render_scale,
                [0.0, 1.0],
                scene.map_hsb_filter,
                map_hsb_mode,
            );
            self.write_post_uniform(ctx.device, ctx.queue, slot, &v_uniforms);
            *post_slot += 1;
            slot
        } else {
            0
        };
        let stage1_target = direct_output.unwrap_or(&self.offscreen_a.view);
        let mut target_cleared = false;
        for (is_map, seg_batches) in segments {
            if is_map {
                self.record_quad_pass(
                    ctx.encoder,
                    &self.map_target.view,
                    Some(wgpu::Color::TRANSPARENT),
                    &seg_batches,
                );
                let load_op = if target_cleared {
                    wgpu::LoadOp::Load
                } else {
                    target_cleared = true;
                    wgpu::LoadOp::Clear(clear)
                };
                if let (Some(h_slot), Some(blur_target)) =
                    (map_h_slot, self.map_blur_target.as_ref())
                {
                    // Separable 2-pass 1D Gaussian blur: H-pass `map_target -> map_blur_target`,
                    // then V-pass + optional HSB + premul composite `map_blur_target -> stage1_target`.
                    self.record_post_pass(
                        ctx.device,
                        ctx.encoder,
                        &PostPassParams {
                            pipeline: &self.post_pipelines.screen_blur,
                            uniform_buf: &self.post_uniform_buffers[h_slot],
                            primary_view: &self.map_target.view,
                            secondary_view: &self.map_target.view,
                            mask_view: &self.mask_view,
                            sampler: &self.layouts.linear_sampler,
                            output_view: &blur_target.view,
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        },
                    );
                    self.record_post_pass(
                        ctx.device,
                        ctx.encoder,
                        &PostPassParams {
                            pipeline: &self.post_pipelines.zoom_blit,
                            uniform_buf: &self.post_uniform_buffers[map_v_slot],
                            primary_view: &blur_target.view,
                            secondary_view: &blur_target.view,
                            mask_view: &self.mask_view,
                            sampler: &self.layouts.linear_sampler,
                            output_view: stage1_target,
                            load: load_op,
                        },
                    );
                } else {
                    self.record_post_pass(
                        ctx.device,
                        ctx.encoder,
                        &PostPassParams {
                            pipeline: &self.post_pipelines.zoom_blit,
                            uniform_buf: &self.post_uniform_buffers[map_v_slot],
                            primary_view: &self.map_target.view,
                            secondary_view: &self.map_target.view,
                            mask_view: &self.mask_view,
                            sampler: &self.layouts.nearest_sampler,
                            output_view: stage1_target,
                            load: load_op,
                        },
                    );
                }
            } else {
                let clear_opt = (!target_cleared).then_some(clear);
                target_cleared = true;
                self.record_quad_pass(ctx.encoder, stage1_target, clear_opt, &seg_batches);
            }
        }
        if !target_cleared {
            self.record_quad_pass(ctx.encoder, stage1_target, Some(clear), &[]);
        }
    }

    pub(super) fn encode_stage2_tone(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        scene: &RenderScene,
        planned_post_tone: &[PlannedBatch],
        direct_output: Option<&wgpu::TextureView>,
        post_slot: &mut usize,
    ) -> bool {
        let tone_uniforms = PostUniforms {
            tone_rgb: [
                f32::from(scene.screen_tone[0]) / 255.0,
                f32::from(scene.screen_tone[1]) / 255.0,
                f32::from(scene.screen_tone[2]) / 255.0,
                0.0,
            ],
            ..PostUniforms::ZERO
        };
        let slot = *post_slot;
        self.write_post_uniform(ctx.device, ctx.queue, slot, &tone_uniforms);
        *post_slot += 1;

        if let Some(out_view) = direct_output {
            // Write screen tone directly to `output_view`, then overlay post-tone UI quads
            // directly on top (eliminating an entire offscreen target + final copy pass).
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline: &self.post_pipelines.screen_tone,
                    uniform_buf: &self.post_uniform_buffers[slot],
                    primary_view: &self.offscreen_a.view,
                    secondary_view: &self.offscreen_a.view,
                    mask_view: &self.mask_view,
                    sampler: &self.layouts.nearest_sampler,
                    output_view: out_view,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
            if !planned_post_tone.is_empty() {
                self.record_quad_pass(ctx.encoder, out_view, None, planned_post_tone);
            }
            return true;
        }

        self.record_post_pass(
            ctx.device,
            ctx.encoder,
            &PostPassParams {
                pipeline: &self.post_pipelines.screen_tone,
                uniform_buf: &self.post_uniform_buffers[slot],
                primary_view: &self.offscreen_a.view,
                secondary_view: &self.offscreen_a.view,
                mask_view: &self.mask_view,
                sampler: &self.layouts.nearest_sampler,
                output_view: &self.offscreen_b.view,
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            },
        );
        false
    }

    pub(super) fn encode_stage4_flash(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        flash: ScreenFlash,
        direct_output: Option<&wgpu::TextureView>,
        active_is_a: &mut bool,
        post_slot: &mut usize,
    ) -> bool {
        let flash_uniforms = PostUniforms {
            flash_rgba: [
                f32::from(flash.rgb[0]) / 255.0,
                f32::from(flash.rgb[1]) / 255.0,
                f32::from(flash.rgb[2]) / 255.0,
                f32::from(flash.alpha) / 255.0,
            ],
            ..PostUniforms::ZERO
        };
        let slot = *post_slot;
        self.write_post_uniform(ctx.device, ctx.queue, slot, &flash_uniforms);
        *post_slot += 1;

        if let Some(out_view) = direct_output {
            let src = self.offscreen_view(*active_is_a);
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline: &self.post_pipelines.screen_flash,
                    uniform_buf: &self.post_uniform_buffers[slot],
                    primary_view: src,
                    secondary_view: src,
                    mask_view: &self.mask_view,
                    sampler: &self.layouts.nearest_sampler,
                    output_view: out_view,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
            return true;
        }

        let (src, dst) = self.offscreen_pair(*active_is_a);
        self.record_post_pass(
            ctx.device,
            ctx.encoder,
            &PostPassParams {
                pipeline: &self.post_pipelines.screen_flash,
                uniform_buf: &self.post_uniform_buffers[slot],
                primary_view: src,
                secondary_view: src,
                mask_view: &self.mask_view,
                sampler: &self.layouts.nearest_sampler,
                output_view: dst,
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            },
        );
        *active_is_a = !*active_is_a;
        false
    }

    pub(super) fn encode_stage5_screen_filter(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        scene: &RenderScene,
        direct_output: Option<&wgpu::TextureView>,
        active_is_a: &mut bool,
        post_slot: &mut usize,
    ) -> bool {
        let render_scale = scene.effective_render_scale();
        let has_screen_hsb = scene.has_screen_hsb_filter();
        let screen_hsb_mode = if !has_screen_hsb {
            0.0
        } else if scene.screen_hsb_hue_lock {
            2.0
        } else {
            1.0
        };
        if scene.has_screen_blur_filter() {
            let h_slot = *post_slot;
            let h_uniforms =
                PostUniforms::blur_1d(scene.screen_blur_radius, render_scale, [1.0, 0.0]);
            self.write_post_uniform(ctx.device, ctx.queue, h_slot, &h_uniforms);
            *post_slot += 1;

            let v_slot = *post_slot;
            let v_uniforms = PostUniforms::blur_1d_with_hsb(
                scene.screen_blur_radius,
                render_scale,
                [0.0, 1.0],
                scene.screen_hsb_filter,
                screen_hsb_mode,
            );
            self.write_post_uniform(ctx.device, ctx.queue, v_slot, &v_uniforms);
            *post_slot += 1;

            let (src, scratch) = self.offscreen_pair(*active_is_a);
            // Pass 1 (H-blur): src -> scratch
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline: &self.post_pipelines.screen_blur,
                    uniform_buf: &self.post_uniform_buffers[h_slot],
                    primary_view: src,
                    secondary_view: src,
                    mask_view: &self.mask_view,
                    sampler: &self.layouts.linear_sampler,
                    output_view: scratch,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
            let final_dst = direct_output.unwrap_or(src);
            // Pass 2 (V-blur + optional HSB): scratch -> output_view directly or back to src
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline: &self.post_pipelines.screen_hsb,
                    uniform_buf: &self.post_uniform_buffers[v_slot],
                    primary_view: scratch,
                    secondary_view: scratch,
                    mask_view: &self.mask_view,
                    sampler: &self.layouts.linear_sampler,
                    output_view: final_dst,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
            return direct_output.is_some();
        }

        let hsb_uniforms = PostUniforms::blur_1d_with_hsb(
            0,
            render_scale,
            [0.0, 0.0],
            scene.screen_hsb_filter,
            screen_hsb_mode,
        );
        let slot = *post_slot;
        self.write_post_uniform(ctx.device, ctx.queue, slot, &hsb_uniforms);
        *post_slot += 1;

        if let Some(out_view) = direct_output {
            let src = self.offscreen_view(*active_is_a);
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline: &self.post_pipelines.screen_hsb,
                    uniform_buf: &self.post_uniform_buffers[slot],
                    primary_view: src,
                    secondary_view: src,
                    mask_view: &self.mask_view,
                    sampler: &self.layouts.nearest_sampler,
                    output_view: out_view,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
            return true;
        }

        let (src, dst) = self.offscreen_pair(*active_is_a);
        self.record_post_pass(
            ctx.device,
            ctx.encoder,
            &PostPassParams {
                pipeline: &self.post_pipelines.screen_hsb,
                uniform_buf: &self.post_uniform_buffers[slot],
                primary_view: src,
                secondary_view: src,
                mask_view: &self.mask_view,
                sampler: &self.layouts.nearest_sampler,
                output_view: dst,
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            },
        );
        *active_is_a = !*active_is_a;
        false
    }

    pub(super) fn encode_final_present(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        scene: &RenderScene,
        out_view: &wgpu::TextureView,
        active_is_a: bool,
        has_transition: bool,
        post_slot: usize,
    ) -> Result<(), RenderError> {
        if let Some(tr) = scene.transition.as_ref().filter(|_| has_transition) {
            if !self.textures.contains_key(&tr.captured) {
                return Err(RenderError::MissingTexture(format!("{:?}", tr.captured)));
            }
            if let TransitionKind::Mask { texture } = &tr.kind
                && !self.textures.contains_key(texture)
            {
                return Err(RenderError::MissingTexture(format!("{texture:?}")));
            }
            let tr_uniforms = PostUniforms {
                params: [
                    f32::from(tr.opacity) / 255.0,
                    tr.ink_offset,
                    if tr.black_backdrop { 1.0 } else { 0.0 },
                    1.0,
                ],
                ..PostUniforms::ZERO
            };
            self.write_post_uniform(ctx.device, ctx.queue, post_slot, &tr_uniforms);
            let final_src = self.offscreen_view(active_is_a);
            let captured = &self.textures[&tr.captured];
            let (pipeline, mask_view) = match &tr.kind {
                TransitionKind::Fade => (&self.post_pipelines.transition_fade, &self.mask_view),
                TransitionKind::Mask { texture } => (
                    &self.post_pipelines.transition_mask,
                    &self.textures[texture].tiles[0].view,
                ),
            };
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline,
                    uniform_buf: &self.post_uniform_buffers[post_slot],
                    primary_view: final_src,
                    secondary_view: &captured.tiles[0].view,
                    mask_view,
                    sampler: &self.layouts.nearest_sampler,
                    output_view: out_view,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
        } else {
            let id_uniforms = PostUniforms::ZERO;
            self.write_post_uniform(ctx.device, ctx.queue, post_slot, &id_uniforms);
            let final_src = self.offscreen_view(active_is_a);
            self.record_post_pass(
                ctx.device,
                ctx.encoder,
                &PostPassParams {
                    pipeline: &self.post_pipelines.screen_tone,
                    uniform_buf: &self.post_uniform_buffers[post_slot],
                    primary_view: final_src,
                    secondary_view: final_src,
                    mask_view: &self.mask_view,
                    sampler: &self.layouts.nearest_sampler,
                    output_view: out_view,
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                },
            );
        }
        Ok(())
    }

    pub(super) fn offscreen_view(&self, active_is_a: bool) -> &wgpu::TextureView {
        if active_is_a {
            &self.offscreen_a.view
        } else {
            &self.offscreen_b.view
        }
    }

    fn offscreen_pair(&self, active_is_a: bool) -> (&wgpu::TextureView, &wgpu::TextureView) {
        if active_is_a {
            (&self.offscreen_a.view, &self.offscreen_b.view)
        } else {
            (&self.offscreen_b.view, &self.offscreen_a.view)
        }
    }
}
