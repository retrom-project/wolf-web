//! Pure-data [`RenderScene`] draw-list emission for [`PictureManager`].

use super::entry::PictureEntry;
use super::shapes::{ShapeDrawStyle, emit_shape_quads};
use super::tweens::{ColorEffect, ColorOverlay, FrameAnimation, SwingState};
use super::{PictureError, PictureManager, PictureSource, ShapeKind, anchor_factors};
use crate::render_scene::{
    BlendMode, DrawQuad, DynamicTextOverlay, NineSliceSpec, QuadGeometry, RenderLayer, RenderScene,
    TextureRef, TransitionKind, TransitionState, UvRect,
};
use crate::rich_text::{
    TextReveal, extract_visible_text, merge_visible_overlay_runs_with_shadows,
    resolve_rich_text_cursor_scale, snap_text_overlay_rect,
};

const NINE_SLICE_NATIVE_ORDER: [(usize, usize); 9] = [
    (0, 0), // 0: top-left
    (2, 0), // 2: top-right
    (0, 2), // 6: bottom-left
    (2, 2), // 8: bottom-right
    (0, 1), // 3: mid-left
    (2, 1), // 5: mid-right
    (1, 0), // 1: top-mid
    (1, 1), // 4: center
    (1, 2), // 7: bottom-mid
];

struct PictureEmitContext {
    layer: RenderLayer,
    opacity: u8,
    rgb_tint: [i16; 3],
    current_pos: [i32; 2],
    dims: [u32; 2],
    eff_scales: [f64; 2],
    attached_zoom: f64,
    zoom: [f32; 3],
    factor: f64,
    signed_size: [f64; 2],
    swing: (i32, i32),
    offset: [f32; 2],
    effective_rot: i32,
    rso: [f64; 2],
}

impl PictureManager {
    /// Emits a pure-data [`RenderScene`] combining `map_quads` with all active pictures,
    /// screen tone/flash, scene zoom, screen mask ops, and transition state.
    pub fn emit_render_scene(&self, map_quads: Vec<DrawQuad>) -> Result<RenderScene, PictureError> {
        let mut scene = RenderScene::new(self.width, self.height);
        scene.camera = [self.camera_offset[0] as f32, self.camera_offset[1] as f32];
        scene.screen_tone = [
            self.screen.current_tone[0],
            self.screen.current_tone[1],
            self.screen.current_tone[2],
            0,
        ];
        scene.screen_flash = self.screen.active_flash();
        scene.screen_shake = self.screen_shake;
        scene.scene_zoom = self.current_scene_zoom();
        scene.screen_mask_ops.clone_from(&self.screen_mask_ops);
        scene.map_hsb_filter = self.map_hsb_filter.current();
        scene.map_hsb_hue_lock = self.map_hsb_filter.hue_lock;
        scene.map_blur_radius = self.map_blur_filter.current_u8();
        scene.screen_hsb_filter = self.screen_hsb_filter.current();
        scene.screen_hsb_hue_lock = self.screen_hsb_filter.hue_lock;
        scene.screen_blur_radius = self.screen_blur_filter.current_u8();

        scene.quads = map_quads;

        for (&id, entry) in &self.pictures {
            if entry.pending || entry.deleted() {
                continue;
            }
            if !entry.conversion_filters.is_empty() {
                scene
                    .picture_conversion_filters
                    .insert(id, entry.conversion_filters.clone());
            }
            if entry.draw_priority != 0 {
                scene.picture_priorities.insert(id, entry.draw_priority);
            }
            if let PictureSource::DynamicRgba {
                image_id, image, ..
            } = &entry.source
            {
                scene.dynamic_images.insert(*image_id, image.clone());
            }
            self.emit_picture_quads(id, entry, &mut scene.quads, &mut scene.text_overlays)?;
        }

        scene.sort_quads();
        self.emit_transition_overlay(&mut scene)?;
        Ok(scene)
    }

    fn emit_transition_overlay(&self, scene: &mut RenderScene) -> Result<(), PictureError> {
        // Exact `964370` draw condition (`draw_timer >= 0`), plus single-frame emit for
        // `active_duration == 1` on its completion tick (`timer == 0, draw_timer == -1`).
        let one_tick_visible = self.transition.active
            && self.transition.active_duration == 1
            && self.transition.timer == 0
            && self.transition.draw_timer < 0;
        if self.transition.active
            && self.transition.active_duration > 0
            && (self.transition.draw_timer >= 0 || one_tick_visible)
        {
            if self.transition.fade_in_from_black {
                let opacity = if one_tick_visible {
                    127
                } else {
                    ((255_i64 * i64::from(self.transition.draw_timer))
                        / i64::from(self.transition.active_duration))
                    .clamp(0, 255) as u8
                };
                if opacity > 0 {
                    self.push_black_overlay_quad(&mut scene.quads, opacity);
                }
            } else {
                let capture_id = self.transition.prepared_capture.ok_or_else(|| {
                    PictureError::InvalidState("active transition without prepared capture".into())
                })?;
                let kind = match &self.transition.active_mask_path {
                    Some(path) => TransitionKind::Mask {
                        texture: TextureRef::ImagePath(path.clone()),
                    },
                    None => TransitionKind::Fade,
                };
                scene.transition = Some(if one_tick_visible {
                    TransitionState {
                        kind,
                        captured: TextureRef::ScreenCapture { capture_id },
                        progress: 0.5,
                        opacity: 127,
                        ink_offset: TransitionState::compute_ink_offset(127),
                        black_backdrop: self.transition.black_backdrop,
                    }
                } else {
                    TransitionState::from_timers(
                        kind,
                        TextureRef::ScreenCapture { capture_id },
                        self.transition.draw_timer,
                        self.transition.active_duration,
                        self.transition.black_backdrop,
                    )
                });
            }
        } else if self.transition.active
            && self.transition.black_backdrop
            && !self.transition.fade_in_from_black
            && self.transition.active_duration > 0
        {
            // Phase 1 -> Phase 2 handoff frame of `130` mode 2 black fade.
            self.push_black_overlay_quad(&mut scene.quads, 255);
        } else if !self.transition.active
            && let Some(capture_id) = self.transition.prepared_capture
        {
            // GamePro.exe `0x4c2376`: `161` prepared capture freezes the old framebuffer on screen.
            scene.transition = Some(TransitionState {
                kind: TransitionKind::Fade,
                captured: TextureRef::ScreenCapture { capture_id },
                progress: 0.0,
                opacity: 255,
                ink_offset: TransitionState::compute_ink_offset(255),
                black_backdrop: false,
            });
        }
        Ok(())
    }

    fn push_black_overlay_quad(&self, quads: &mut Vec<DrawQuad>, opacity: u8) {
        quads.push(DrawQuad {
            layer: RenderLayer::ScreenOverlay(i32::MAX),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: self.width as f32,
                height: self.height as f32,
            },
            rotation: 0.0,
            opacity,
            rgb_tint: [-255, -255, -255],
            blend: BlendMode::Normal,
            masked: false,
        });
    }

    fn emit_picture_quads(
        &self,
        id: i32,
        entry: &PictureEntry,
        out: &mut Vec<DrawQuad>,
        text_overlays: &mut Vec<DynamicTextOverlay>,
    ) -> Result<(), PictureError> {
        let Some(ctx) = self.prepare_picture_emit_context(id, entry)? else {
            return Ok(());
        };
        if let Some(corners) = entry.current_corners() {
            self.emit_free_corners_quad(entry, corners, &ctx, out, text_overlays);
            return Ok(());
        }
        if let PictureSource::Shape {
            kind: ShapeKind::Line,
            thickness,
            signed_delta,
            width,
            height,
        } = &entry.source
        {
            let draw_scale =
                resolve_rich_text_cursor_scale([self.width, self.height], self.base_screen_scale)
                    .max(1) as u32;
            emit_line_shape_quad(
                entry,
                *thickness,
                *signed_delta,
                [*width, *height],
                draw_scale,
                &ctx,
                out,
            );
            return Ok(());
        }

        let transformed =
            ctx.signed_size[0] <= 0.0 || ctx.signed_size[1] <= 0.0 || ctx.effective_rot != 0;
        if transformed && (ctx.signed_size[0].abs() < 0.0001 || ctx.signed_size[1].abs() < 0.0001) {
            return Ok(());
        }
        let (rect, rotation) = compute_picture_rect(entry, &ctx, transformed)?;

        if let PictureSource::NineSlice(spec) = &entry.source {
            emit_nine_slice_picture_quads(spec, entry, &ctx, rect, rotation, out);
            return Ok(());
        }
        if let PictureSource::Shape { kind, .. } = &entry.source {
            emit_shape_quads(
                *kind,
                &ShapeDrawStyle {
                    layer: ctx.layer,
                    rect,
                    rotation,
                    opacity: ctx.opacity,
                    rgb_tint: ctx.rgb_tint,
                    blend: entry.blend,
                    masked: entry.masked,
                },
                out,
            );
            return Ok(());
        }

        self.emit_standard_picture_quad(entry, &ctx, rect, rotation, out, text_overlays);
        Ok(())
    }

    fn prepare_picture_emit_context(
        &self,
        id: i32,
        entry: &PictureEntry,
    ) -> Result<Option<PictureEmitContext>, PictureError> {
        let mut current = entry.current();
        current.opacity = (current.opacity as f32 + entry.opacity_effect.current()[0]) as i32;
        if current.opacity <= 0 {
            return Ok(None);
        }
        if entry.attached_actor.is_some() && !entry.attached_actor_present {
            return Ok(None);
        }
        if matches!(&entry.source, PictureSource::Gradient(spec) if spec.is_empty()) {
            return Ok(None);
        }
        if let Some(frames) = entry.frames.as_ref() {
            if !frames.is_cell_visible() {
                return Ok(None);
            }
        } else if entry.pattern == 0 && entry.source.hides_on_zero_pattern() {
            return Ok(None);
        }
        current.rotation = current
            .rotation
            .wrapping_add(entry.rotation_effect.current()[0] as i32);
        if entry.map_relative {
            current.x = current
                .x
                .checked_sub(self.camera_offset[0])
                .ok_or_else(|| PictureError::Overflow("map-relative picture X overflow".into()))?;
            current.y = current
                .y
                .checked_sub(self.camera_offset[1])
                .ok_or_else(|| PictureError::Overflow("map-relative picture Y overflow".into()))?;
        }
        let (ax, ay, attached_zoom) = self.apply_attached_actor_xy(entry, current.x, current.y);
        current.x = ax;
        current.y = ay;

        let dims = entry.logical_dimensions();
        let eff_scales = Self::entry_effective_scales(entry);
        let zoom = entry.zoom.current();
        let factor = f64::from(zoom[2]) / 100.0;
        let current_pos = [
            (f64::from(zoom[0]) + (f64::from(current.x) - f64::from(zoom[0])) * factor) as i32,
            (f64::from(zoom[1]) + (f64::from(current.y) - f64::from(zoom[1])) * factor) as i32,
        ];
        let signed_size = [
            (f64::from(dims[0]) * eff_scales[0] / 100.0 * attached_zoom * factor)
                .clamp(-32768.0, 32768.0),
            (f64::from(dims[1]) * eff_scales[1] / 100.0 * attached_zoom * factor)
                .clamp(-32768.0, 32768.0),
        ];

        let swing = entry.swing.map_or((0, 0), SwingState::offset);
        let offset = entry.offset_effect.current();
        let effective_rot = self.effective_rotation(entry, current.rotation);
        let rso = self.rot_scale_offset_delta(
            entry,
            effective_rot,
            [eff_scales[0] * attached_zoom, eff_scales[1] * attached_zoom],
        );

        let color_pulse = entry.color_effect.map_or([0; 3], ColorEffect::current);
        let overlay = entry.color_overlay.map_or([0; 3], ColorOverlay::current);
        let tint = std::array::from_fn(|i| current.color[i] + color_pulse[i] + overlay[i]);
        let tint = entry.color_flash.map_or(tint, |flash| flash.apply(tint));
        let transition_tint = entry.color_transition.current();
        let rgb_tint: [i16; 3] = std::array::from_fn(|i| {
            (tint[i] + transition_tint[i]).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        });

        let opacity = current.opacity.clamp(0, 255) as u8;
        let layer = match entry.attached_actor {
            Some((_, layer_mode)) if layer_mode < 0 => RenderLayer::MapFloorPicture(id),
            Some(_) => RenderLayer::MapAttachedPicture(id),
            None => RenderLayer::for_picture_id(id),
        };
        Ok(Some(PictureEmitContext {
            layer,
            opacity,
            rgb_tint,
            current_pos,
            dims,
            eff_scales,
            attached_zoom,
            zoom,
            factor,
            signed_size,
            swing,
            offset,
            effective_rot,
            rso,
        }))
    }

    fn emit_free_corners_quad(
        &self,
        entry: &PictureEntry,
        corners: [[i32; 2]; 4],
        ctx: &PictureEmitContext,
        out: &mut Vec<DrawQuad>,
        text_overlays: &mut Vec<DynamicTextOverlay>,
    ) {
        if ctx.factor.abs() < 0.0001 {
            return;
        }
        let screen_shift = [
            f64::from(ctx.swing.0) + f64::from(ctx.offset[0]) + ctx.rso[0],
            f64::from(ctx.swing.1) + f64::from(ctx.offset[1]) + ctx.rso[1],
        ];
        let pts = self.transform_free_corners(entry, corners, ctx.zoom, ctx.factor, screen_shift);
        let f_corners = pts.map(|[x, y]| [x as f32, y as f32]);
        let texture = match &entry.source {
            PictureSource::Image { path, .. } => TextureRef::ImagePath(path.clone()),
            PictureSource::Gradient(spec) => TextureRef::Gradient(*spec),
            PictureSource::Shape { .. } => TextureRef::SolidWhite,
            PictureSource::NineSlice(spec) => TextureRef::ImagePath(spec.skin_path.clone()),
            PictureSource::DynamicText {
                picture_id,
                source_text,
                revision,
                ..
            } => {
                let min_x = f_corners.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
                let max_x = f_corners
                    .iter()
                    .map(|p| p[0])
                    .fold(f32::NEG_INFINITY, f32::max);
                let min_y = f_corners.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
                let max_y = f_corners
                    .iter()
                    .map(|p| p[1])
                    .fold(f32::NEG_INFINITY, f32::max);
                text_overlays.push(build_dynamic_text_overlay(
                    *picture_id,
                    *revision,
                    source_text,
                    entry.text_reveal.as_ref(),
                    [
                        min_x,
                        min_y,
                        (max_x - min_x).max(1.0),
                        (max_y - min_y).max(1.0),
                    ],
                    tint_to_rgba(ctx.rgb_tint, ctx.opacity),
                ));
                TextureRef::DynamicText {
                    picture_id: *picture_id,
                    revision: *revision,
                }
            }
            PictureSource::Video {
                picture_id,
                frame_index,
                ..
            } => TextureRef::Video {
                picture_id: *picture_id,
                frame_index: *frame_index,
            },
            PictureSource::Screenshot {
                capture_id,
                map_only,
                ..
            } => {
                if *map_only {
                    TextureRef::MapCapture {
                        capture_id: *capture_id,
                    }
                } else {
                    TextureRef::ScreenCapture {
                        capture_id: *capture_id,
                    }
                }
            }
            PictureSource::DynamicRgba { image_id, .. } => TextureRef::DynamicRgba {
                image_id: *image_id,
            },
        };
        let frame_uv = entry
            .frames
            .as_ref()
            .map_or(UvRect::FULL, FrameAnimation::uv_rect);
        let uv = entry.source.source_uv(frame_uv);
        out.push(DrawQuad {
            layer: ctx.layer,
            texture,
            uv,
            geometry: QuadGeometry::FreeCorners(f_corners),
            rotation: 0.0,
            opacity: ctx.opacity,
            rgb_tint: ctx.rgb_tint,
            blend: entry.blend,
            masked: entry.masked,
        });
    }

    fn emit_standard_picture_quad(
        &self,
        entry: &PictureEntry,
        ctx: &PictureEmitContext,
        rect: [f32; 4],
        rotation: f32,
        out: &mut Vec<DrawQuad>,
        text_overlays: &mut Vec<DynamicTextOverlay>,
    ) {
        let [rect_x, rect_y, rect_w, rect_h] = rect;
        let [w, h] = ctx.dims;
        let (mut quad_x, mut quad_y, mut quad_w, mut quad_h) = (rect_x, rect_y, rect_w, rect_h);
        let texture = match &entry.source {
            PictureSource::Image { path, .. } => TextureRef::ImagePath(path.clone()),
            PictureSource::Gradient(spec) => TextureRef::Gradient(*spec),
            PictureSource::DynamicText {
                picture_id,
                source_text,
                revision,
                ..
            } => {
                if let Some(reveal) = entry.text_reveal.as_ref()
                    && reveal.canvas_size[0] > 0
                    && reveal.canvas_size[1] > 0
                {
                    let [cw, ch] = reveal.canvas_size;
                    let [pad_x, pad_y] = reveal.pad;
                    let sx_ratio = rect_w / (w.max(1) as f32);
                    let sy_ratio = rect_h / (h.max(1) as f32);
                    quad_w = (cw as f32) * sx_ratio;
                    quad_h = (ch as f32) * sy_ratio;
                    if rotation == 0.0 {
                        quad_x = rect_x - (pad_x as f32) * sx_ratio;
                        quad_y = rect_y - (pad_y as f32) * sy_ratio;
                    } else {
                        let lcx = rect_x + rect_w * 0.5;
                        let lcy = rect_y + rect_h * 0.5;
                        let dx_local = (cw as f32 * 0.5 - pad_x as f32 - w as f32 * 0.5) * sx_ratio;
                        let dy_local = (ch as f32 * 0.5 - pad_y as f32 - h as f32 * 0.5) * sy_ratio;
                        let (sin_r, cos_r) = rotation.sin_cos();
                        let dcx = lcx + dx_local * cos_r - dy_local * sin_r;
                        let dcy = lcy + dx_local * sin_r + dy_local * cos_r;
                        quad_x = dcx - quad_w * 0.5;
                        quad_y = dcy - quad_h * 0.5;
                    }
                }
                if (self.snap_text_coords || entry.sharp) && rotation == 0.0 {
                    let snapped = snap_text_overlay_rect(
                        [quad_x, quad_y, quad_w.abs().max(1.0), quad_h.abs().max(1.0)],
                        true,
                    );
                    quad_x = snapped[0];
                    quad_y = snapped[1];
                }
                text_overlays.push(build_dynamic_text_overlay(
                    *picture_id,
                    *revision,
                    source_text,
                    entry.text_reveal.as_ref(),
                    [quad_x, quad_y, quad_w.abs().max(1.0), quad_h.abs().max(1.0)],
                    tint_to_rgba(ctx.rgb_tint, ctx.opacity),
                ));
                TextureRef::DynamicText {
                    picture_id: *picture_id,
                    revision: *revision,
                }
            }
            PictureSource::Video {
                picture_id,
                frame_index,
                ..
            } => TextureRef::Video {
                picture_id: *picture_id,
                frame_index: *frame_index,
            },
            PictureSource::Screenshot {
                capture_id,
                map_only,
                ..
            } => {
                if *map_only {
                    TextureRef::MapCapture {
                        capture_id: *capture_id,
                    }
                } else {
                    TextureRef::ScreenCapture {
                        capture_id: *capture_id,
                    }
                }
            }
            PictureSource::DynamicRgba { image_id, .. } => TextureRef::DynamicRgba {
                image_id: *image_id,
            },
            PictureSource::NineSlice(_) | PictureSource::Shape { .. } => unreachable!(),
        };
        let frame_uv = entry
            .frames
            .as_ref()
            .map_or(UvRect::FULL, FrameAnimation::uv_rect);
        let uv = entry.source.source_uv(frame_uv);

        out.push(DrawQuad {
            layer: ctx.layer,
            texture,
            uv,
            geometry: QuadGeometry::Rect {
                x: quad_x,
                y: quad_y,
                width: quad_w,
                height: quad_h,
            },
            rotation,
            opacity: ctx.opacity,
            rgb_tint: ctx.rgb_tint,
            blend: entry.blend,
            masked: entry.masked,
        });
    }
}

fn emit_line_shape_quad(
    entry: &PictureEntry,
    thickness: u32,
    signed_delta: Option<[i32; 2]>,
    dims: [u32; 2],
    base_screen_scale: u32,
    ctx: &PictureEmitContext,
    out: &mut Vec<DrawQuad>,
) {
    let [dx_raw, dy_raw] = signed_delta.unwrap_or([dims[0] as i32, dims[1] as i32]);
    let sx_fac = ctx.eff_scales[0] / 100.0 * ctx.attached_zoom * ctx.factor;
    let sy_fac = ctx.eff_scales[1] / 100.0 * ctx.attached_zoom * ctx.factor;
    let vx = f64::from(dx_raw) * sx_fac;
    let vy = f64::from(dy_raw) * sy_fac;
    let pos_x = f64::from(ctx.current_pos[0])
        + f64::from(ctx.swing.0)
        + f64::from(ctx.offset[0])
        + ctx.rso[0];
    let pos_y = f64::from(ctx.current_pos[1])
        + f64::from(ctx.swing.1)
        + f64::from(ctx.offset[1])
        + ctx.rso[1];
    let (fx, fy) = anchor_factors(entry.anchor);
    let mut p0 = [pos_x - fx * vx, pos_y - fy * vy];
    let mut p1 = [p0[0] + vx, p0[1] + vy];
    if ctx.effective_rot != 0 {
        let rad = f64::from(DrawQuad::wolf_tenths_to_radians(ctx.effective_rot));
        let (sin_r, cos_r) = rad.sin_cos();
        let rot_around = |p: [f64; 2]| -> [f64; 2] {
            let lx = p[0] - pos_x;
            let ly = p[1] - pos_y;
            [
                pos_x + lx * cos_r - ly * sin_r,
                pos_y + lx * sin_r + ly * cos_r,
            ]
        };
        p0 = rot_around(p0);
        p1 = rot_around(p1);
    }
    // Native WOLF (`Game.exe` `sub_488310` `0x4909c6`): calls DxLib `DrawLine(x1*scale, y1*scale,
    // x2*scale, y2*scale, color, thickness)` so `thickness` is specified in physical backbuffer
    // pixels rather than multiplied by `base_screen_scale` (`dword_84B248`). Dividing logical
    // thickness by `base_screen_scale` renders crisp 1px lines at 2x/3x scale (`320x240` -> `640x480`).
    let t = (f64::from(thickness.max(1)) / f64::from(base_screen_scale.max(1)))
        * ctx.factor.abs().max(0.01);
    let half_t = t * 0.5;
    let seg_dx = p1[0] - p0[0];
    let seg_dy = p1[1] - p0[1];
    let len = seg_dx.hypot(seg_dy);
    let corners = if len < 0.001 {
        [
            [(p0[0] - half_t) as f32, (p0[1] - half_t) as f32],
            [(p0[0] + half_t) as f32, (p0[1] - half_t) as f32],
            [(p0[0] + half_t) as f32, (p0[1] + half_t) as f32],
            [(p0[0] - half_t) as f32, (p0[1] + half_t) as f32],
        ]
    } else {
        let nx = -seg_dy / len * half_t;
        let ny = seg_dx / len * half_t;
        [
            [(p0[0] + nx) as f32, (p0[1] + ny) as f32],
            [(p1[0] + nx) as f32, (p1[1] + ny) as f32],
            [(p1[0] - nx) as f32, (p1[1] - ny) as f32],
            [(p0[0] - nx) as f32, (p0[1] - ny) as f32],
        ]
    };
    out.push(DrawQuad {
        layer: ctx.layer,
        texture: TextureRef::SolidWhite,
        uv: UvRect::FULL,
        geometry: QuadGeometry::FreeCorners(corners),
        rotation: 0.0,
        opacity: ctx.opacity,
        rgb_tint: ctx.rgb_tint,
        blend: entry.blend,
        masked: entry.masked,
    });
}

fn compute_picture_rect(
    entry: &PictureEntry,
    ctx: &PictureEmitContext,
    transformed: bool,
) -> Result<([f32; 4], f32), PictureError> {
    let (sx, sy) = ctx.swing;
    let (fx, fy) = anchor_factors(entry.anchor);
    let base_x = ctx.current_pos[0]
        .checked_add(sx)
        .ok_or_else(|| PictureError::Overflow("picture X overflow".into()))?;
    let base_y = ctx.current_pos[1]
        .checked_add(sy)
        .ok_or_else(|| PictureError::Overflow("picture Y overflow".into()))?;
    let pos_x = f64::from(base_x) + f64::from(ctx.offset[0]) + ctx.rso[0];
    let pos_y = f64::from(base_y) + f64::from(ctx.offset[1]) + ctx.rso[1];
    if transformed {
        let cx = pos_x + (0.5 - fx) * ctx.signed_size[0];
        let cy = pos_y + (0.5 - fy) * ctx.signed_size[1];
        Ok((
            [
                (cx - ctx.signed_size[0] * 0.5) as f32,
                (cy - ctx.signed_size[1] * 0.5) as f32,
                ctx.signed_size[0] as f32,
                ctx.signed_size[1] as f32,
            ],
            DrawQuad::wolf_tenths_to_radians(ctx.effective_rot),
        ))
    } else {
        // Native WOLF (`Game.exe` `sub_48FE00` `0x490986..0x490b48`, `0x491358..0x4913f7`,
        // `0x491570..0x491758`) computes `floor(pos - size * f)` and
        // `floor(pos - size * f + size)` using a `+10000` positive-truncation bias.
        let size_x = ctx.signed_size[0].clamp(1.0, 32768.0);
        let size_y = ctx.signed_size[1].clamp(1.0, 32768.0);
        let left_f = pos_x - size_x * fx;
        let top_f = pos_y - size_y * fy;
        let x0_f = left_f.floor();
        let y0_f = top_f.floor();
        let x1_f = (left_f + size_x).floor();
        let y1_f = (top_f + size_y).floor();
        if x0_f < f64::from(i32::MIN)
            || x1_f > f64::from(i32::MAX)
            || y0_f < f64::from(i32::MIN)
            || y1_f > f64::from(i32::MAX)
        {
            return Err(PictureError::Overflow("picture rect overflow".into()));
        }
        let x0 = x0_f as i32;
        let y0 = y0_f as i32;
        let width = (x1_f as i32 - x0).max(1) as f32;
        let height = (y1_f as i32 - y0).max(1) as f32;
        Ok(([x0 as f32, y0 as f32, width, height], 0.0))
    }
}

fn emit_nine_slice_picture_quads(
    spec: &NineSliceSpec,
    entry: &PictureEntry,
    ctx: &PictureEmitContext,
    rect: [f32; 4],
    rotation: f32,
    out: &mut Vec<DrawQuad>,
) {
    let [rect_x, rect_y, rect_w, rect_h] = rect;
    let [cw, ch] = spec.corner_size();
    let full_w = spec.width.max(1) as f64;
    let full_h = spec.height.max(1) as f64;
    let eff_cw = f64::from(cw).min(full_w);
    let eff_ch = f64::from(ch).min(full_h);
    let x_ranges = [
        (0.0, eff_cw / full_w),
        (eff_cw / full_w, 1.0 - eff_cw / full_w),
        (1.0 - eff_cw / full_w, 1.0),
    ];
    let y_ranges = [
        (0.0, eff_ch / full_h),
        (eff_ch / full_h, 1.0 - eff_ch / full_h),
        (1.0 - eff_ch / full_h, 1.0),
    ];
    let u_edges = spec.u_steps();
    let v_edges = spec.v_steps();
    let cx = f64::from(rect_x) + f64::from(rect_w) * 0.5;
    let cy = f64::from(rect_y) + f64::from(rect_h) * 0.5;
    let (sin, cos) = f64::from(rotation).sin_cos();

    for (col, row) in NINE_SLICE_NATIVE_ORDER {
        let (x0, x1) = x_ranges[col];
        let (y0, y1) = y_ranges[row];
        if x1 - x0 <= f64::EPSILON || y1 - y0 <= f64::EPSILON {
            continue;
        }
        let geometry = if rotation == 0.0 {
            let sx0 = f64::from(rect_x) + x0 * f64::from(rect_w);
            let sx1 = f64::from(rect_x) + x1 * f64::from(rect_w);
            let sy0 = f64::from(rect_y) + y0 * f64::from(rect_h);
            let sy1 = f64::from(rect_y) + y1 * f64::from(rect_h);
            QuadGeometry::Rect {
                x: sx0 as f32,
                y: sy0 as f32,
                width: (sx1 - sx0) as f32,
                height: (sy1 - sy0) as f32,
            }
        } else {
            let map_pt = |nx: f64, ny: f64| -> [f32; 2] {
                let lx = (nx - 0.5) * f64::from(rect_w);
                let ly = (ny - 0.5) * f64::from(rect_h);
                [
                    (cx + lx * cos - ly * sin) as f32,
                    (cy + lx * sin + ly * cos) as f32,
                ]
            };
            QuadGeometry::FreeCorners([
                map_pt(x0, y0),
                map_pt(x1, y0),
                map_pt(x1, y1),
                map_pt(x0, y1),
            ])
        };
        out.push(DrawQuad {
            layer: ctx.layer,
            texture: TextureRef::ImagePath(spec.skin_path.clone()),
            uv: UvRect {
                u_min: u_edges[col],
                v_min: v_edges[row],
                u_max: u_edges[col + 1],
                v_max: v_edges[row + 1],
            },
            geometry,
            rotation: 0.0,
            opacity: ctx.opacity,
            rgb_tint: ctx.rgb_tint,
            blend: entry.blend,
            masked: entry.masked,
        });
    }
}

fn build_dynamic_text_overlay(
    picture_id: i32,
    revision: u64,
    source_text: &str,
    text_reveal: Option<&TextReveal>,
    rect: [f32; 4],
    color: [u8; 4],
) -> DynamicTextOverlay {
    if let Some(reveal) = text_reveal
        && !reveal.runs.is_empty()
    {
        let (runs, plain, font_size) = merge_visible_overlay_runs_with_shadows(
            &reveal.runs,
            &reveal.run_shadows,
            Some(reveal.visible),
            18,
            reveal.shadow_offset,
        );
        return DynamicTextOverlay {
            picture_id,
            revision,
            text: plain,
            rect,
            canvas_size: reveal.effective_canvas_size(),
            font_size,
            color,
            runs,
        };
    }
    let max_runs = text_reveal.map(|r| r.visible);
    let (visible_text, font_size) = extract_visible_text(source_text, max_runs, 18);
    DynamicTextOverlay::plain(picture_id, revision, visible_text, rect, font_size, color)
}

fn tint_to_rgba(rgb_tint: [i16; 3], opacity: u8) -> [u8; 4] {
    [
        (255 + i32::from(rgb_tint[0])).clamp(0, 255) as u8,
        (255 + i32::from(rgb_tint[1])).clamp(0, 255) as u8,
        (255 + i32::from(rgb_tint[2])).clamp(0, 255) as u8,
        opacity,
    ]
}
