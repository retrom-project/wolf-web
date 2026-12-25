//! Minimal read-only `pub(crate)` export hooks for PC native `.sav` Section 2/6
//! (`PictureManager` -> [`crate::native_sav::NativePicture`] / [`NativeZoomTween`] /
//! [`NativeScreenMaskEntry`]).

use super::entry::PictureEntry;
use super::tweens::{AxisTween, FrameAnimation};
use super::{PictureManager, PictureSource, ShapeKind};
use crate::native_sav::{
    NativeAttachedPicture, NativeAxisTween, NativeBlurTween, NativeColorEffect, NativeColorFlash,
    NativeColorTransition, NativeFreeDeform, NativeHsbTween, NativePatternAnim, NativePicture,
    NativeSavPath, NativeScalarTween, NativeScalePulse, NativeScreenFilters, NativeScreenMaskEntry,
    NativeSwing, NativeVideoState, NativeZoomTween,
};
use crate::render_scene::{
    BlendMode, ConversionFilterOp, GradientAxis, PictureFilter, ScreenMaskOp, TextureRef,
};
use std::collections::BTreeMap;

fn encode_conversion_filters(filter: &PictureFilter) -> Vec<Vec<i32>> {
    filter
        .ops
        .iter()
        .map(|op| match *op {
            ConversionFilterOp::HsbRelative {
                hue_deg,
                sat_delta,
                bright_delta,
            } => vec![21, hue_deg, sat_delta, bright_delta, 0],
            ConversionFilterOp::HsbAbsolute {
                hue_deg,
                sat_delta,
                bright_delta,
            } => vec![22, hue_deg, sat_delta, bright_delta, 0],
            ConversionFilterOp::GaussianBlur { radius } => vec![23, i32::from(radius), 0, 0, 0],
            ConversionFilterOp::Invert => vec![24, 0, 0, 0, 0],
            ConversionFilterOp::Level {
                min,
                max,
                after_min,
                after_max,
            } => vec![
                26,
                i32::from(min),
                i32::from(max),
                i32::from(after_min),
                i32::from(after_max),
            ],
        })
        .collect()
}

const fn blend_to_native(blend: BlendMode) -> i32 {
    match blend {
        BlendMode::Normal => 0,
        BlendMode::Add => 1,
        BlendMode::Sub => 2,
        BlendMode::Multiply => 3,
    }
}

const fn axis_to_native(t: AxisTween) -> NativeAxisTween {
    NativeAxisTween {
        from: t.from,
        to: t.to,
        duration: t.duration,
        remaining: t.remaining,
    }
}

const fn shape_kind_to_spec(kind: ShapeKind) -> &'static str {
    match kind {
        ShapeKind::Square => "<SQUARE>",
        ShapeKind::SquareFrame => "<SQUARE>FRAME",
        ShapeKind::Circle => "<CIRCLE>",
        ShapeKind::CircleFrame => "<CIRCLE>FRAME",
        ShapeKind::TriUp => "<TRI-UP>",
        ShapeKind::TriUpFrame => "<TRI-UP>FRAME",
        ShapeKind::TriDown => "<TRI-DOWN>",
        ShapeKind::TriDownFrame => "<TRI-DOWN>FRAME",
        ShapeKind::TriLeft => "<TRI-LEFT>",
        ShapeKind::TriLeftFrame => "<TRI-LEFT>FRAME",
        ShapeKind::TriRight => "<TRI-RIGHT>",
        ShapeKind::TriRightFrame => "<TRI-RIGHT>FRAME",
        ShapeKind::Line => "<LINE>",
    }
}

fn format_gradient_spec(g: &crate::render_scene::GradientSpec) -> String {
    let axis = match g.axis {
        GradientAxis::Horizontal => 'X',
        GradientAxis::Vertical => 'Y',
    };
    let d = |c: u8| ((u32::from(c) + 14) / 29).min(9);
    format!(
        "<GRAD{axis}-{}{}{}-{}{}{}>",
        d(g.start_rgb[0]),
        d(g.start_rgb[1]),
        d(g.start_rgb[2]),
        d(g.end_rgb[0]),
        d(g.end_rgb[1]),
        d(g.end_rgb[2]),
    )
}

const fn shape_kind_to_native_meta(kind: ShapeKind) -> [i32; 3] {
    // Verified `GamePro.exe` `0x993a26..0x993c71`: `[Pic+0x4e0, +0x4e4, +0x4e8]`.
    match kind {
        ShapeKind::Square => [0, -1, 1],
        ShapeKind::SquareFrame => [0, -1, 0],
        ShapeKind::Line => [1, -1, 1],
        ShapeKind::Circle => [2, -1, 1],
        ShapeKind::CircleFrame => [2, -1, 0],
        ShapeKind::TriUp => [3, 1, 1],
        ShapeKind::TriUpFrame => [3, 1, 0],
        ShapeKind::TriDown => [3, 2, 1],
        ShapeKind::TriDownFrame => [3, 2, 0],
        ShapeKind::TriLeft => [3, 3, 1],
        ShapeKind::TriLeftFrame => [3, 3, 0],
        ShapeKind::TriRight => [3, 4, 1],
        ShapeKind::TriRightFrame => [3, 4, 0],
    }
}

struct ExportedSourceMeta {
    pic_type: u8,
    special_flag: u8,
    content_text: String,
    div_x: i32,
    div_y: i32,
    shape_meta: [i32; 3],
    special_source_kind: i32,
    crop_rect: Option<[i32; 4]>,
    video: Option<NativeVideoState>,
    line_thickness: i32,
}

fn export_source_meta(entry: &PictureEntry) -> Option<ExportedSourceMeta> {
    let meta = match &entry.source {
        PictureSource::Image { path, crop, .. } => {
            let (div_x, div_y) = entry
                .frames
                .as_ref()
                .map_or((1, 1), |f| (f.columns, f.rows));
            let content_text = if let Some([cx, cy, cw, ch]) = crop {
                format!("<CUT/X{cx}-{}/Y{cy}-{}>{path}", cx + cw, cy + ch)
            } else {
                path.clone()
            };
            let crop_rect =
                crop.map(|[cx, cy, cw, ch]| [cx as i32, cy as i32, cw as i32, ch as i32]);
            ExportedSourceMeta {
                pic_type: 0,
                special_flag: 0,
                content_text,
                div_x,
                div_y,
                shape_meta: [-1, -1, 1],
                special_source_kind: 0,
                crop_rect,
                video: None,
                line_thickness: 1,
            }
        }
        PictureSource::DynamicText { source_text, .. } => ExportedSourceMeta {
            pic_type: 1,
            special_flag: 0,
            content_text: source_text.clone(),
            div_x: 1,
            div_y: 1,
            shape_meta: [-1, -1, 1],
            special_source_kind: 0,
            crop_rect: None,
            video: None,
            line_thickness: 1,
        },
        PictureSource::NineSlice(ns) => ExportedSourceMeta {
            pic_type: 0,
            special_flag: 1,
            content_text: ns.skin_path.clone(),
            div_x: ns.width as i32,
            div_y: ns.height as i32,
            shape_meta: [-1, -1, 1],
            special_source_kind: 0,
            crop_rect: None,
            video: None,
            line_thickness: 1,
        },
        PictureSource::Shape {
            kind,
            width,
            height,
            thickness,
            signed_delta,
        } => {
            let content_text = if entry.path.trim_start().starts_with('<') {
                entry.path.clone()
            } else if *kind == ShapeKind::Line && *thickness > 1 {
                format!("<LINE-{thickness}>")
            } else {
                shape_kind_to_spec(*kind).to_owned()
            };
            let [div_x, div_y] = if *kind == ShapeKind::Line {
                signed_delta.unwrap_or([*width as i32, *height as i32])
            } else {
                [*width as i32, *height as i32]
            };
            ExportedSourceMeta {
                pic_type: 0,
                special_flag: 1,
                content_text,
                div_x,
                div_y,
                shape_meta: shape_kind_to_native_meta(*kind),
                special_source_kind: 0,
                crop_rect: None,
                video: None,
                line_thickness: (*thickness).max(1) as i32,
            }
        }
        PictureSource::Gradient(g) => {
            let content_text = if entry.path.trim_start().starts_with('<') {
                entry.path.clone()
            } else {
                format_gradient_spec(g)
            };
            ExportedSourceMeta {
                pic_type: 0,
                special_flag: 1,
                content_text,
                div_x: g.width as i32,
                div_y: g.height as i32,
                shape_meta: [-1, -1, 1],
                special_source_kind: 0,
                crop_rect: None,
                video: None,
                line_thickness: 1,
            }
        }
        PictureSource::Video {
            path,
            looping,
            speed_pct,
            paused,
            volume_pct,
            position_ms,
            ..
        } => ExportedSourceMeta {
            pic_type: 0,
            special_flag: 0,
            content_text: path.clone(),
            div_x: 1,
            div_y: 1,
            shape_meta: [-1, -1, 1],
            special_source_kind: 0,
            crop_rect: None,
            video: Some(NativeVideoState {
                position_ms: *position_ms,
                playing: i32::from(!*paused),
                looping: i32::from(*looping),
                volume_pct: *volume_pct,
                speed_pct: *speed_pct,
            }),
            line_thickness: 1,
        },
        PictureSource::DynamicRgba { crop, .. } => {
            let trimmed = entry.path.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (div_x, div_y) = entry
                .frames
                .as_ref()
                .map_or((1, 1), |f| (f.columns, f.rows));
            let content_text = if let Some([cx, cy, cw, ch]) = crop
                && !trimmed.starts_with("<CUT/")
            {
                format!("<CUT/X{cx}-{}/Y{cy}-{}>{trimmed}", cx + cw, cy + ch)
            } else {
                trimmed.to_owned()
            };
            let crop_rect =
                crop.map(|[cx, cy, cw, ch]| [cx as i32, cy as i32, cw as i32, ch as i32]);
            // GamePro.exe `0x9935e6` / `0x98c8e0`: `[Pic+0x55c] == 3` marks `<XY_IMAGE>`/`<XYN_IMAGE>`,
            // which reloads deterministically from Section 1 XY arrays without deleting the slot.
            ExportedSourceMeta {
                pic_type: 0,
                special_flag: 0,
                content_text,
                div_x,
                div_y,
                shape_meta: [-1, -1, 1],
                special_source_kind: 3,
                crop_rect,
                video: None,
                line_thickness: 1,
            }
        }
        // GamePro.exe `0x98c8d5..0x98c8ef`: native `Pic::Load` unconditionally deletes `<SCREENSHOT>`
        // (`[Pic+0x55c] == 1`) and `<MAP_SCREENSHOT>` (`2`) slots because raw framebuffer pixels are
        // never serialized into PC `.sav` binaries.
        PictureSource::Screenshot { .. } => {
            return None;
        }
    };
    Some(meta)
}

fn export_single_picture(
    id: i32,
    entry: &PictureEntry,
    encode_str: &dyn Fn(&str) -> Vec<u8>,
    encode_pic_text: &dyn Fn(&str) -> Vec<u8>,
    is_utf8: bool,
) -> Option<NativePicture> {
    let meta = export_source_meta(entry)?;
    let pattern = entry
        .frames
        .as_ref()
        .map_or(1, FrameAnimation::active_cell_one_based);
    let pattern_anim =
        entry
            .frames
            .as_ref()
            .filter(|f| f.duration > 0)
            .map(|f| NativePatternAnim {
                first: f.first,
                last: f.last,
                duration: f.duration,
                remaining: f.remaining,
                mode: f.mode,
                current: f.current,
            });

    let active_base = (entry.duration > 0 || entry.deleting) && entry.remaining > 0;
    let remaining = if active_base { entry.remaining } else { -1 };
    let duration = if active_base {
        entry.duration.max(1)
    } else {
        1
    };
    let ct = NativeColorTransition {
        from_rgb: entry.color_transition.from,
        to_rgb: entry.color_transition.to,
        duration: entry.color_transition.duration,
        remaining: entry.color_transition.remaining,
    };
    let content_raw = if meta.pic_type == 1 {
        encode_pic_text(&meta.content_text)
    } else {
        encode_str(&meta.content_text)
    };

    Some(NativePicture {
        id,
        deleting: entry.deleting,
        deleted: false,
        anchor: entry.anchor as u16,
        pic_type: meta.pic_type,
        special_flag: meta.special_flag,
        content: NativeSavPath {
            raw: content_raw,
            is_utf8,
        },
        position: [entry.to.x, entry.to.y],
        from_position: Some([entry.from.x, entry.from.y]),
        div_x: meta.div_x,
        div_y: meta.div_y,
        pattern,
        opacity: entry.to.opacity,
        from_opacity: Some(entry.from.opacity),
        blend: blend_to_native(entry.blend),
        remaining,
        duration,
        scale_x: entry.to.scale,
        scale_y: entry.to.scale_y,
        from_scale: Some([entry.from.scale, entry.from.scale_y]),
        angle: entry.to.rotation,
        from_angle: Some(entry.from.rotation),
        base_color_to: entry.to.color,
        base_color_from: entry.from.color,
        color_rgb: ct.to_rgb,
        color_transition: ct,
        offset_effect: axis_to_native(entry.offset_effect),
        zoom: NativeZoomTween {
            from: entry.zoom.from,
            to: entry.zoom.to,
            duration: entry.zoom.duration,
            remaining: entry.zoom.remaining,
        },
        map_relative: entry.map_relative,
        mode_307: false,
        masked: entry.masked,
        sharp: entry.sharp,
        free_deform: entry.to_corners.map(|to_c| NativeFreeDeform {
            active: true,
            to_corners: to_c,
            from_corners: entry.from_corners.or(Some(to_c)),
        }),
        color_effect: entry.color_effect.map(|ce| NativeColorEffect {
            rgb: ce.channels,
            duration: ce.duration,
            phase: ce.phase,
            sawtooth: ce.sawtooth,
        }),
        scale_pulse: entry.scale_pulse.map(|sp| NativeScalePulse {
            amount: sp.amount,
            duration: sp.duration,
            remaining: sp.remaining,
            pause: sp.pause,
        }),
        pattern_anim,
        shape_meta: meta.shape_meta,
        rot_scale_offset: axis_to_native(entry.rot_scale_offset),
        scale_effect: axis_to_native(entry.scale_effect),
        rotation_effect: NativeScalarTween {
            from: entry.rotation_effect.from[0],
            to: entry.rotation_effect.to[0],
            duration: entry.rotation_effect.duration,
            remaining: entry.rotation_effect.remaining,
        },
        opacity_effect: NativeScalarTween {
            from: entry.opacity_effect.from[0],
            to: entry.opacity_effect.to[0],
            duration: entry.opacity_effect.duration,
            remaining: entry.opacity_effect.remaining,
        },
        video: meta.video,
        conversion_filters: encode_conversion_filters(&entry.conversion_filters),
        special_source_kind: meta.special_source_kind,
        crop_rect: meta.crop_rect,
        draw_priority: entry.draw_priority,
        line_thickness: meta.line_thickness,
        color_overlay: entry.color_overlay.map(|ov| NativeColorFlash {
            rgb: ov.channels,
            duration: ov.duration,
            remaining: ov.remaining,
        }),
        color_flash: entry.color_flash.map(|fl| NativeColorFlash {
            rgb: fl.channels,
            duration: fl.duration,
            remaining: fl.remaining,
        }),
        swing: entry.swing.map(|sw| {
            let (cur_x, cur_y) = sw.offset();
            NativeSwing {
                x: sw.x,
                y: sw.y,
                cur_x,
                cur_y,
                count: sw.count,
                leg: sw.leg,
                remaining: sw.remaining,
            }
        }),
    })
}

impl PictureManager {
    /// Exports active screen tone & flash state for Section 3 native `.sav` serialization.
    pub(crate) const fn export_native_screen_tone(&self) -> super::ScreenToneFlash {
        self.screen
    }

    /// Exports map & full-screen HSB/Gaussian-blur filter tweens for Section 3 (`sver >= 137`).
    pub(crate) const fn export_native_screen_filters(&self) -> NativeScreenFilters {
        let map_hsb = NativeHsbTween {
            from: self.map_hsb_filter.from,
            to: self.map_hsb_filter.to,
            duration: self.map_hsb_filter.duration,
            remaining: self.map_hsb_filter.remaining,
            hue_lock: self.map_hsb_filter.hue_lock,
        };
        let map_blur = NativeBlurTween {
            from: self.map_blur_filter.from,
            to: self.map_blur_filter.to,
            duration: self.map_blur_filter.duration,
            remaining: self.map_blur_filter.remaining,
        };
        let screen_hsb = NativeHsbTween {
            from: self.screen_hsb_filter.from,
            to: self.screen_hsb_filter.to,
            duration: self.screen_hsb_filter.duration,
            remaining: self.screen_hsb_filter.remaining,
            hue_lock: self.screen_hsb_filter.hue_lock,
        };
        let screen_blur = NativeBlurTween {
            from: self.screen_blur_filter.from,
            to: self.screen_blur_filter.to,
            duration: self.screen_blur_filter.duration,
            remaining: self.screen_blur_filter.remaining,
        };
        let enabled = !map_hsb.is_neutral()
            || !map_blur.is_neutral()
            || !screen_hsb.is_neutral()
            || !screen_blur.is_neutral();
        NativeScreenFilters {
            enabled,
            map_hsb,
            map_blur,
            screen_hsb,
            screen_blur,
        }
    }

    /// Exports the active `scene_zoom` tween for Section 2 native `.sav` serialization.
    pub(crate) fn export_native_scene_zoom(&self) -> Option<NativeZoomTween> {
        if self.scene_zoom.is_neutral() {
            return None;
        }
        Some(NativeZoomTween {
            from: self.scene_zoom.from,
            to: self.scene_zoom.to,
            duration: self.scene_zoom.duration,
            remaining: self.scene_zoom.remaining,
        })
    }

    /// Exports active ScreenMask operations as Section 6 `sver >= 147` entries.
    pub(crate) fn export_native_screen_mask_ops(
        &self,
        encode_str: &dyn Fn(&str) -> Vec<u8>,
        is_utf8: bool,
    ) -> Vec<NativeScreenMaskEntry> {
        self.screen_mask_ops
            .iter()
            .filter_map(|op| match op {
                ScreenMaskOp::Clear => Some(NativeScreenMaskEntry {
                    path: NativeSavPath {
                        raw: Vec::new(),
                        is_utf8,
                    },
                    x: -1,
                    y: -1,
                    mode: 0,
                }),
                ScreenMaskOp::Fill => Some(NativeScreenMaskEntry {
                    path: NativeSavPath {
                        raw: Vec::new(),
                        is_utf8,
                    },
                    x: -1,
                    y: -1,
                    mode: 1,
                }),
                ScreenMaskOp::AndImage {
                    texture: TextureRef::ImagePath(p),
                    x,
                    y,
                    centered,
                } => Some(NativeScreenMaskEntry {
                    path: NativeSavPath {
                        raw: encode_str(p),
                        is_utf8,
                    },
                    x: *x,
                    y: *y,
                    mode: if *centered { 2 } else { 0 },
                }),
                ScreenMaskOp::OrImage {
                    texture: TextureRef::ImagePath(p),
                    x,
                    y,
                    centered,
                } => Some(NativeScreenMaskEntry {
                    path: NativeSavPath {
                        raw: encode_str(p),
                        is_utf8,
                    },
                    x: *x,
                    y: *y,
                    mode: if *centered { 3 } else { 1 },
                }),
                _ => None,
            })
            .collect()
    }

    /// Exports all active pictures as Section 6 [`NativePicture`] records for PC `.sav` export.
    pub(crate) fn export_native_pictures(
        &self,
        encode_str: &dyn Fn(&str) -> Vec<u8>,
        encode_pic_text: &dyn Fn(&str) -> Vec<u8>,
        is_utf8: bool,
    ) -> Vec<NativePicture> {
        let mut out = Vec::with_capacity(self.pictures.len());
        for (&id, entry) in &self.pictures {
            if entry.deleted() {
                continue;
            }
            if let Some(native) =
                export_single_picture(id, entry, encode_str, encode_pic_text, is_utf8)
            {
                out.push(native);
            }
        }
        out
    }

    /// Exports active actor-attached pictures (`290[chara] 0x341`) grouped by `actor_id` for
    /// Section 2/5 `Chara+0x1a4..+0x1bc` (`sver >= 147`) serialization.
    pub(crate) fn export_native_attached_pictures(
        &self,
    ) -> BTreeMap<i32, Vec<NativeAttachedPicture>> {
        let mut by_actor: BTreeMap<i32, Vec<NativeAttachedPicture>> = BTreeMap::new();
        for (&id, entry) in &self.pictures {
            if entry.deleted() {
                continue;
            }
            if let Some((actor_id, relative_layer)) = entry.attached_actor {
                by_actor
                    .entry(actor_id)
                    .or_default()
                    .push(NativeAttachedPicture {
                        pic_id: id,
                        relative_layer,
                        ignore_map_zoom: entry.ignore_map_zoom,
                    });
            }
        }
        by_actor
    }
}
