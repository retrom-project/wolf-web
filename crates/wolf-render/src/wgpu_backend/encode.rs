//! Scene quad partitioning, batch planning, staged pass orchestration, and quad pass recording.

use super::WgpuCompositor;
use super::atlas::uv_within_unit_bounds;
use super::batch::{BatchPlanOptions, PlannedBatch, QuadPipelineKind, plan_draw_batches_refs_into};
use super::pipelines::EncodeContext;
use super::uniforms::{QuadInstance, SceneUniforms};
use crate::RenderError;
use wolf_core::render_scene::{
    DrawQuad, QuadGeometry, RenderLayer, RenderScene, TextureRef, TransitionKind,
};

type QuadRef<'a> = (&'a DrawQuad, QuadGeometry);
pub(super) type PlannedMapSegments = Vec<(bool, Vec<PlannedBatch>)>;

struct PartitionedQuads<'a> {
    parallax: Vec<QuadRef<'a>>,
    bg: Vec<QuadRef<'a>>,
    floor_tile: Vec<QuadRef<'a>>,
    floor_pic: Vec<QuadRef<'a>>,
    upper_map: Vec<QuadRef<'a>>,
    pre_tone: Vec<QuadRef<'a>>,
    post_tone: Vec<QuadRef<'a>>,
}

impl<'a> PartitionedQuads<'a> {
    /// Partitions quad references into exact WOLF painter's order (`GamePro.exe` `0x47a590`,
    /// `0x4c10d0..0x4c12c3`) without cloning `DrawQuad` or `TextureRef::ImagePath` strings.
    fn from_scene(scene: &'a RenderScene) -> Self {
        let mut out = Self {
            parallax: Vec::new(),
            bg: Vec::new(),
            floor_tile: Vec::new(),
            floor_pic: Vec::new(),
            upper_map: Vec::new(),
            pre_tone: Vec::new(),
            post_tone: Vec::new(),
        };
        for quad in &scene.quads {
            match quad.layer {
                RenderLayer::MapParallax => {
                    if let Some(geom) = crate::transform_map_geometry(
                        quad.geometry,
                        scene.scene_zoom,
                        scene.screen_shake,
                    ) {
                        out.parallax.push((quad, geom));
                    }
                }
                RenderLayer::BackgroundPicture(_) => {
                    out.bg.push((quad, quad.geometry));
                }
                RenderLayer::MapTilePriority0 => {
                    if let Some(geom) = crate::transform_map_geometry(
                        quad.geometry,
                        scene.scene_zoom,
                        scene.screen_shake,
                    ) {
                        out.floor_tile.push((quad, geom));
                    }
                }
                RenderLayer::MapFloorPicture(_) => {
                    out.floor_pic.push((quad, quad.geometry));
                }
                layer if layer.is_map_pass() => {
                    if let Some(geom) = crate::transform_map_geometry(
                        quad.geometry,
                        scene.scene_zoom,
                        scene.screen_shake,
                    ) {
                        out.upper_map.push((quad, geom));
                    }
                }
                layer if layer.affected_by_screen_tone() => {
                    out.pre_tone.push((quad, quad.geometry));
                }
                _ => {
                    out.post_tone.push((quad, quad.geometry));
                }
            }
        }
        out
    }

    fn into_all_combined(self) -> Vec<QuadRef<'a>> {
        let total = self.parallax.len()
            + self.bg.len()
            + self.floor_tile.len()
            + self.floor_pic.len()
            + self.upper_map.len()
            + self.pre_tone.len()
            + self.post_tone.len();
        let mut combined = Vec::with_capacity(total);
        combined.extend(self.parallax);
        combined.extend(self.bg);
        combined.extend(self.floor_tile);
        combined.extend(self.floor_pic);
        combined.extend(self.upper_map);
        combined.extend(self.pre_tone);
        combined.extend(self.post_tone);
        combined
    }

    fn into_map_segments(
        mut self,
        coalesce_post: bool,
    ) -> (Vec<(bool, Vec<QuadRef<'a>>)>, Vec<QuadRef<'a>>) {
        let mut raw_segs = vec![
            (true, self.parallax),
            (false, self.bg),
            (true, self.floor_tile),
            (false, self.floor_pic),
            (true, self.upper_map),
            (false, self.pre_tone),
        ];
        if coalesce_post {
            raw_segs.push((false, std::mem::take(&mut self.post_tone)));
        }
        let mut segments: Vec<(bool, Vec<QuadRef<'a>>)> = Vec::with_capacity(7);
        for (is_map, quads) in raw_segs {
            if quads.is_empty() {
                continue;
            }
            if let Some((prev_is_map, prev_quads)) = segments.last_mut()
                && *prev_is_map == is_map
            {
                prev_quads.extend(quads);
            } else {
                segments.push((is_map, quads));
            }
        }
        (segments, self.post_tone)
    }

    fn into_stage1_combined(mut self, coalesce_post: bool) -> (Vec<QuadRef<'a>>, Vec<QuadRef<'a>>) {
        let mut combined = self.parallax;
        combined.extend(self.bg);
        combined.extend(self.floor_tile);
        combined.extend(self.floor_pic);
        combined.extend(self.upper_map);
        combined.extend(self.pre_tone);
        if coalesce_post {
            combined.extend(std::mem::take(&mut self.post_tone));
        }
        (combined, self.post_tone)
    }
}

struct ScenePostFlags {
    has_map_filter: bool,
    has_tone: bool,
    has_flash: bool,
    has_screen_filter: bool,
    has_transition: bool,
}

impl ScenePostFlags {
    fn from_scene(scene: &RenderScene, has_output_view: bool) -> Self {
        let has_map_filter = scene.has_map_hsb_filter() || scene.has_map_blur_filter();
        let has_tone =
            scene.screen_tone[0] != 0 || scene.screen_tone[1] != 0 || scene.screen_tone[2] != 0;
        let has_flash = scene.screen_flash.is_some_and(|f| f.alpha > 0);
        let has_screen_filter = scene.has_screen_hsb_filter() || scene.has_screen_blur_filter();
        let has_transition = has_output_view && scene.transition.is_some();
        Self {
            has_map_filter,
            has_tone,
            has_flash,
            has_screen_filter,
            has_transition,
        }
    }

    const fn can_direct_fast_path(&self) -> bool {
        !self.has_map_filter
            && !self.has_tone
            && !self.has_flash
            && !self.has_screen_filter
            && !self.has_transition
    }
}

enum Stage1Plan {
    MapSegments(PlannedMapSegments),
    Combined(Vec<PlannedBatch>),
}

impl WgpuCompositor {
    /// Encodes a complete [`RenderScene`] onto `output_view`.
    ///
    /// Uses a single-pass direct-to-surface fast path whenever no full-screen post-processing
    /// (map filter, tone, flash, HSB/blur, transition) is active, and eliminates redundant
    /// identity copy passes on post-processed frames.
    pub fn encode_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        output_view: &wgpu::TextureView,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        let mut ctx = EncodeContext {
            device,
            queue,
            encoder,
        };
        self.encode_scene_impl(&mut ctx, Some(output_view), scene)
    }

    /// Encodes `scene` strictly into the compositor's offscreen targets (`offscreen_a`/`offscreen_b`)
    /// so [`Self::capture_current_offscreen`] can snapshot it cleanly after a direct-to-surface frame.
    pub fn encode_scene_offscreen_only(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        let mut ctx = EncodeContext {
            device,
            queue,
            encoder,
        };
        self.encode_scene_impl(&mut ctx, None, scene)
    }

    fn plan_batches_into(
        &self,
        quads: &[QuadRef<'_>],
        scene: &RenderScene,
        all_instances: &mut Vec<QuadInstance>,
    ) -> Result<Vec<PlannedBatch>, RenderError> {
        let opts = BatchPlanOptions::from_scene(scene);
        let batches = plan_draw_batches_refs_into(
            quads,
            &opts,
            |key| {
                self.lookup_texture(key).map(|t| {
                    (
                        [t.width, t.height],
                        t.tile_rects.as_slice(),
                        t.revision,
                        t.atlas,
                    )
                })
            },
            all_instances,
        );
        for batch in &batches {
            if batch.atlas_page.is_none() && self.lookup_texture(&batch.texture).is_none() {
                return Err(RenderError::MissingTexture(format!("{:?}", batch.texture)));
            }
        }
        Ok(batches)
    }

    fn record_planned_batch_metrics(&mut self, batches: &[PlannedBatch]) {
        let mut atlas_batches = 0usize;
        let mut atlas_instances = 0u32;
        for b in batches {
            if b.atlas_page.is_some() {
                atlas_batches += 1;
                atlas_instances = atlas_instances.saturating_add(b.instance_count);
            }
        }
        self.atlas
            .record_batch_metrics(batches.len(), atlas_batches, atlas_instances);
    }

    fn encode_scene_impl(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        output_view: Option<&wgpu::TextureView>,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        let result = self.encode_scene_passes(ctx, output_view, scene);
        // Reclaim cold atlas pages and cold standalone textures at the end of every presented
        // frame so active-frame textures stay resident while total VRAM stays within budget.
        // Offscreen-only helper renders (e.g. map-only `<MAP_SCREENSHOT>`) skip eviction so UI
        // textures used moments later in the same frame are not thrashed.
        if result.is_ok() && output_view.is_some() {
            let min_pinned = self.frame_generation;
            self.reclaim_cold_atlas_pages(ctx, min_pinned);
            self.evict_cold_textures();
        }
        result
    }

    fn encode_scene_passes(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        output_view: Option<&wgpu::TextureView>,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        let mut post_slot = 0usize;
        if output_view.is_some() {
            self.atlas.begin_frame_batch_metrics();
        }
        self.prepare_frame_resources(ctx, scene, output_view.is_some(), &mut post_slot)?;

        let partitioned = PartitionedQuads::from_scene(scene);
        let flags = ScenePostFlags::from_scene(scene, output_view.is_some());
        let clear = wgpu::Color {
            r: f64::from(scene.clear_color[0]),
            g: f64::from(scene.clear_color[1]),
            b: f64::from(scene.clear_color[2]),
            a: f64::from(scene.clear_color[3]),
        };

        // Fast path A (95%+ of gameplay frames): no map/screen post-processing or transition.
        // Render all quads directly into `output_view` in ONE single render pass (zero FBO
        // switches, zero post passes, zero buffer/bind-group allocations).
        if let Some(out_view) = output_view
            && flags.can_direct_fast_path()
        {
            let combined = partitioned.into_all_combined();
            let mut all_instances = Vec::with_capacity(combined.len());
            let batches = self.plan_batches_into(&combined, scene, &mut all_instances)?;
            self.record_planned_batch_metrics(&batches);
            self.ensure_instance_buffer(ctx.device, ctx.queue, &all_instances);
            self.record_quad_pass(ctx.encoder, out_view, Some(clear), &batches);
            self.offscreen_holds_last_scene = false;
            return Ok(());
        }

        // Plan all quad passes upfront into ONE shared `all_instances` upload so the persistent
        // vertex buffer is written at most once per frame with non-overlapping per-pass offsets.
        let mut all_instances = Vec::with_capacity(scene.quads.len());
        let (stage1_plan, planned_post_tone) = self.plan_staged_passes(
            partitioned,
            scene,
            flags.has_map_filter,
            !flags.has_tone,
            &mut all_instances,
        )?;
        if output_view.is_some() {
            match &stage1_plan {
                Stage1Plan::MapSegments(segments) => {
                    for (_, seg_batches) in segments {
                        self.record_planned_batch_metrics(seg_batches);
                    }
                }
                Stage1Plan::Combined(batches) => self.record_planned_batch_metrics(batches),
            }
            self.record_planned_batch_metrics(&planned_post_tone);
        }
        self.ensure_instance_buffer(ctx.device, ctx.queue, &all_instances);

        // Stage 1: render map + pre-tone (+ coalesced post-tone when `!has_tone`).
        let stage1_direct_output = output_view.filter(|_| {
            !flags.has_tone && !flags.has_flash && !flags.has_screen_filter && !flags.has_transition
        });
        match stage1_plan {
            Stage1Plan::MapSegments(segments) => {
                self.encode_stage1_map_segments(
                    ctx,
                    scene,
                    segments,
                    stage1_direct_output,
                    clear,
                    &mut post_slot,
                );
                if stage1_direct_output.is_some() {
                    self.offscreen_holds_last_scene = false;
                    return Ok(());
                }
            }
            Stage1Plan::Combined(batches) => {
                self.record_quad_pass(ctx.encoder, &self.offscreen_a.view, Some(clear), &batches);
            }
        }

        // Stage 2 & 3: screen tone (between pre-tone & post-tone UI pictures) + post-tone UI quads.
        let mut active_is_a = true;
        if flags.has_tone {
            let tone_direct_output = output_view
                .filter(|_| !flags.has_flash && !flags.has_screen_filter && !flags.has_transition);
            if self.encode_stage2_tone(
                ctx,
                scene,
                &planned_post_tone,
                tone_direct_output,
                &mut post_slot,
            ) {
                self.offscreen_holds_last_scene = false;
                return Ok(());
            }
            active_is_a = false;
        }
        if !planned_post_tone.is_empty() {
            let target_view = self.offscreen_view(active_is_a);
            self.record_quad_pass(ctx.encoder, target_view, None, &planned_post_tone);
        }

        // Stage 4: screen flash.
        if let Some(flash) = scene.screen_flash.filter(|_| flags.has_flash) {
            let flash_direct_output =
                output_view.filter(|_| !flags.has_screen_filter && !flags.has_transition);
            if self.encode_stage4_flash(
                ctx,
                flash,
                flash_direct_output,
                &mut active_is_a,
                &mut post_slot,
            ) {
                self.offscreen_holds_last_scene = false;
                return Ok(());
            }
        }

        // Stage 5: full-screen HSB (`290` `0x102`/`0x112`) and/or separable 2-pass blur (`290` `0x122`).
        if flags.has_screen_filter {
            let filter_direct_output = output_view.filter(|_| !flags.has_transition);
            if self.encode_stage5_screen_filter(
                ctx,
                scene,
                filter_direct_output,
                &mut active_is_a,
                &mut post_slot,
            ) {
                self.offscreen_holds_last_scene = false;
                return Ok(());
            }
        }

        // Pre-transition composite is now materialized in `offscreen_a`/`offscreen_b`.
        self.last_active_is_a = active_is_a;
        self.offscreen_holds_last_scene = true;

        let Some(out_view) = output_view else {
            return Ok(());
        };
        self.encode_final_present(
            ctx,
            scene,
            out_view,
            active_is_a,
            flags.has_transition,
            post_slot,
        )
    }

    fn prepare_frame_resources(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        scene: &RenderScene,
        advance_generation: bool,
        post_slot: &mut usize,
    ) -> Result<(), RenderError> {
        let logical_w = scene.viewport[0].max(1) as f32;
        let logical_h = scene.viewport[1].max(1) as f32;
        self.resize(ctx.device, ctx.queue, scene.backing_dimensions());

        // Advance `frame_generation` on presented frames and pin every already-resident texture
        // referenced by `scene` BEFORE gradient/dynamic uploads or filter baking so active-frame
        // assets can never be evicted mid-frame.
        if advance_generation || self.frame_generation == 0 {
            self.frame_generation = self.frame_generation.wrapping_add(1).max(1);
        }
        let frame_gen = self.frame_generation;
        self.touch_scene_textures(scene, frame_gen);

        // Ensure procedural gradients and dynamic RGBA images exist on the GPU.
        for quad in &scene.quads {
            if let TextureRef::Gradient(spec) = &quad.texture {
                self.ensure_gradient_texture(ctx.device, ctx.queue, spec)?;
            }
        }
        if !scene.dynamic_images.is_empty() || !self.dynamic_hashes.is_empty() {
            self.sync_dynamic_images(ctx.device, ctx.queue, &scene.dynamic_images)?;
        }

        // Promote any atlas-backed texture used as a full-screen `TransitionKind::Mask` or
        // sampled with out-of-unit UVs (relying on hardware `ClampToEdge` beyond `[0, 1]`) to
        // a standalone GPU texture via zero-readback GPU copy so edge semantics stay exact.
        let mut to_promote: Vec<TextureRef> = Vec::new();
        if let Some(tr) = &scene.transition
            && let TransitionKind::Mask { texture } = &tr.kind
            && self
                .lookup_texture(texture)
                .is_some_and(|e| e.atlas.is_some())
        {
            to_promote.push(texture.clone());
        }
        for quad in &scene.quads {
            if quad.opacity != 0
                && !uv_within_unit_bounds(quad.uv)
                && self
                    .lookup_texture(&quad.texture)
                    .is_some_and(|e| e.atlas.is_some())
                && !to_promote.contains(&quad.texture)
            {
                to_promote.push(quad.texture.clone());
            }
        }
        for key in to_promote {
            self.promote_atlas_texture_to_standalone(ctx, &key);
        }

        // Bake any uncached ordered `290[pic]` conversion filter stacks ONCE on GPU before
        // drawing quads so filtered pictures hit the 1-tap `fs_normal_fast` path every frame.
        self.prepare_baked_filters(ctx, scene, post_slot)?;

        ctx.queue.write_buffer(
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

        // Update GPU screen mask buffer whenever `screen_mask_ops` changes or was invalidated
        // (e.g., on same-session VFS remount when a mask image path may resolve to new pixels).
        if self.mask_dirty || scene.screen_mask_ops != self.last_mask_ops {
            self.encode_screen_mask_ops(
                ctx.device,
                ctx.queue,
                ctx.encoder,
                &scene.screen_mask_ops,
            )?;
        }
        Ok(())
    }

    fn plan_staged_passes(
        &self,
        partitioned: PartitionedQuads<'_>,
        scene: &RenderScene,
        has_map_filter: bool,
        coalesce_post: bool,
        all_instances: &mut Vec<QuadInstance>,
    ) -> Result<(Stage1Plan, Vec<PlannedBatch>), RenderError> {
        let (stage1_plan, post_tone_quads) = if has_map_filter {
            let (segments, post_quads) = partitioned.into_map_segments(coalesce_post);
            let mut planned = Vec::with_capacity(segments.len());
            for (is_map, seg_quads) in segments {
                let batches = self.plan_batches_into(&seg_quads, scene, all_instances)?;
                planned.push((is_map, batches));
            }
            (Stage1Plan::MapSegments(planned), post_quads)
        } else {
            let (combined, post_quads) = partitioned.into_stage1_combined(coalesce_post);
            let batches = self.plan_batches_into(&combined, scene, all_instances)?;
            (Stage1Plan::Combined(batches), post_quads)
        };

        let planned_post_tone = if !post_tone_quads.is_empty() {
            self.plan_batches_into(&post_tone_quads, scene, all_instances)?
        } else {
            Vec::new()
        };
        Ok((stage1_plan, planned_post_tone))
    }

    pub(super) fn record_quad_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        clear: Option<wgpu::Color>,
        batches: &[PlannedBatch],
    ) {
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

        if !batches.is_empty() {
            let full_scissor = [0, 0, self.viewport[0].max(1), self.viewport[1].max(1)];
            let mut last_scissor: Option<[u32; 4]> = None;
            pass.set_bind_group(0, &self.scene_bind_group, &[]);
            pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
            let mut last_pipeline: Option<(QuadPipelineKind, bool)> = None;
            for batch in batches {
                let scissor = batch.clip_rect.unwrap_or(full_scissor);
                if scissor[2] == 0 || scissor[3] == 0 {
                    continue;
                }
                if last_scissor != Some(scissor) {
                    pass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
                    last_scissor = Some(scissor);
                }
                let pipe_key = (batch.pipeline, batch.fast_shader);
                if last_pipeline != Some(pipe_key) {
                    let pipeline = match batch.pipeline {
                        QuadPipelineKind::Normal if batch.fast_shader => {
                            &self.quad_pipelines.normal_fast
                        }
                        QuadPipelineKind::Normal => &self.quad_pipelines.normal,
                        QuadPipelineKind::Add => &self.quad_pipelines.add,
                        QuadPipelineKind::Sub => &self.quad_pipelines.sub,
                        QuadPipelineKind::Multiply => &self.quad_pipelines.multiply,
                        QuadPipelineKind::PositiveTint => &self.quad_pipelines.positive_tint,
                    };
                    pass.set_pipeline(pipeline);
                    last_pipeline = Some(pipe_key);
                }
                let tex_bg = if let Some(page_idx) = batch.atlas_page {
                    let Some(page) = self.atlas.page(page_idx) else {
                        continue;
                    };
                    if batch.linear_filter {
                        &page.linear_bind_group
                    } else {
                        &page.bind_group
                    }
                } else {
                    let Some(entry) = batch
                        .baked_key
                        .as_ref()
                        .and_then(|bk| self.baked_filters.get(bk))
                        .or_else(|| self.lookup_texture(&batch.texture))
                    else {
                        continue;
                    };
                    let Some(tile) = entry.tiles.get(batch.tile_index) else {
                        continue;
                    };
                    if batch.linear_filter {
                        &tile.linear_bind_group
                    } else {
                        &tile.bind_group
                    }
                };
                pass.set_bind_group(1, tex_bg, &[]);
                pass.draw(
                    0..6,
                    batch.instance_start..batch.instance_start + batch.instance_count,
                );
            }
        }
    }
}
