//! Minimal `pub(crate)` restore hooks for PC native `.sav` Section 6
//! (`crate::native_sav::NativePicture` -> `PictureManager`).

use super::entry::PictureEntry;
use super::tweens::{
    AxisTween, BlurTween, ColorEffect, ColorFlash, ColorOverlay, ColorTransition, FrameAnimation,
    Geometry, HsbTween, ScalePulse, SwingState, ZoomTween,
};
use super::{MAX_PICTURES, PictureManager, PictureSource};
use crate::native_sav::{
    NativeAxisTween, NativeColorEffect, NativeColorFlash, NativeColorTransition, NativeFreeDeform,
    NativePatternAnim, NativeScalarTween, NativeScalePulse, NativeScreenFilters,
    NativeScreenMaskEntry, NativeSwing, NativeVideoState, NativeZoomTween,
};
use crate::render_scene::{
    BlendMode, ConversionFilterOp, DynamicRgbaImage, PictureFilter, ScreenMaskOp, TextureRef,
};
use crate::rich_text::TextReveal;
use wolf_data::TextEncoding;

/// Shared placement & visual properties for restoring a picture from a PC native `.sav` file.
pub(crate) struct NativePicCommon {
    pub anchor: u32,
    pub blend: BlendMode,
    pub pos: [i32; 2],
    pub opacity: i32,
    pub scale: [i32; 2],
    pub rotation: i32,
    pub color: [i32; 3],
    pub map_relative: bool,
    pub masked: bool,
}

/// Optional in-flight `op=150`/`op=290` tween & filter state restored from Section 6.
#[derive(Default)]
pub(crate) struct NativePicEffectsRestore {
    pub from_pos: Option<[i32; 2]>,
    pub from_opacity: Option<i32>,
    pub from_scale: Option<[i32; 2]>,
    pub from_rotation: Option<i32>,
    pub base_color_to: [i32; 3],
    pub base_color_from: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
    pub deleting: bool,
    pub color_transition: NativeColorTransition,
    pub offset_effect: Option<NativeAxisTween>,
    pub zoom: Option<NativeZoomTween>,
    pub free_deform: Option<NativeFreeDeform>,
    pub color_effect: Option<NativeColorEffect>,
    pub scale_pulse: Option<NativeScalePulse>,
    pub pattern_anim: Option<NativePatternAnim>,
    pub rot_scale_offset: Option<NativeAxisTween>,
    pub scale_effect: Option<NativeAxisTween>,
    pub rotation_effect: Option<NativeScalarTween>,
    pub opacity_effect: Option<NativeScalarTween>,
    pub conversion_filters: Vec<Vec<i32>>,
    pub draw_priority: i32,
    pub sharp: bool,
    pub color_overlay: Option<NativeColorFlash>,
    pub color_flash: Option<NativeColorFlash>,
    pub swing: Option<NativeSwing>,
}

/// Parameters for restoring a static image picture from a PC native `.sav` file.
pub(crate) struct NativeImagePicRestore {
    pub id: i32,
    pub path: String,
    pub sheet_size: [u32; 2],
    pub crop: Option<[u32; 4]>,
    pub div: [i32; 2],
    pub pattern: i32,
    pub common: NativePicCommon,
}

/// Parameters for restoring a generated window (`NineSlice`/`Shape`/`Gradient`) from a PC `.sav`.
pub(crate) struct NativeGeneratedPicRestore {
    pub id: i32,
    pub path: String,
    pub source: PictureSource,
    pub common: NativePicCommon,
}

/// Parameters for restoring a dynamic text picture from a PC native `.sav` file.
pub(crate) struct NativeTextPicRestore {
    pub id: i32,
    pub source_text: String,
    pub reveal: TextReveal,
    pub common: NativePicCommon,
}

/// Parameters for restoring a video picture from a PC native `.sav` file.
pub(crate) struct NativeVideoPicRestore {
    pub id: i32,
    pub path: String,
    pub size: [u32; 2],
    pub video: Option<NativeVideoState>,
    pub common: NativePicCommon,
}

/// Parameters for restoring a synthesized `<XY_IMAGE>`/`<XYN_IMAGE>` RGBA picture from a `.sav`.
pub(crate) struct NativeDynamicRgbaPicRestore {
    pub id: i32,
    pub path: String,
    pub image: DynamicRgbaImage,
    pub crop: Option<[u32; 4]>,
    pub div: [i32; 2],
    pub pattern: i32,
    pub common: NativePicCommon,
}

fn decode_conversion_filters(raw: &[Vec<i32>], supports: bool) -> PictureFilter {
    let mut filter = PictureFilter::default();
    if !supports {
        return filter;
    }
    for item in raw {
        let Some(&mode) = item.first() else {
            continue;
        };
        let a4 = item.get(1).copied().unwrap_or(0);
        let a5 = item.get(2).copied().unwrap_or(0);
        let a6 = item.get(3).copied().unwrap_or(0);
        let a1 = item.get(4).copied().unwrap_or(0);
        let op = match mode {
            21 => Some(ConversionFilterOp::HsbRelative {
                hue_deg: crate::render_scene::wrap_hue_signed_deg(a4),
                sat_delta: a5.clamp(-255, 255),
                bright_delta: a6.clamp(-255, 255),
            }),
            22 => Some(ConversionFilterOp::HsbAbsolute {
                hue_deg: a4,
                sat_delta: a5.clamp(-255, 255),
                bright_delta: a6.clamp(-255, 255),
            }),
            23 => {
                let radius = a4.clamp(0, 16) as u8;
                (radius > 0).then_some(ConversionFilterOp::GaussianBlur { radius })
            }
            24 => Some(ConversionFilterOp::Invert),
            26 => Some(ConversionFilterOp::Level {
                min: a4.clamp(0, 255) as u8,
                max: a5.clamp(0, 255) as u8,
                after_min: a6.clamp(0, 255) as u8,
                after_max: a1.clamp(0, 255) as u8,
            }),
            _ => None,
        };
        if let Some(op) = op {
            filter.push(op);
        }
    }
    filter
}

fn axis_from_native(t: NativeAxisTween) -> AxisTween {
    AxisTween {
        from: t.from,
        to: t.to,
        duration: t.duration.max(0),
        remaining: t.remaining.clamp(0, t.duration.max(0)),
    }
}

fn scalar_from_native(t: NativeScalarTween) -> AxisTween {
    let dur = t.duration.max(0);
    let rem = t.remaining.clamp(0, dur);
    AxisTween {
        from: [t.from, t.from],
        to: [t.to, t.to],
        duration: dur,
        remaining: rem,
    }
}

fn apply_native_base_and_tone_effects(
    entry: &mut PictureEntry,
    fx: &NativePicEffectsRestore,
    active_base_tween: bool,
) {
    if fx.deleting && fx.remaining > 0 {
        entry.deleting = true;
        entry.duration = fx.duration.max(1);
        entry.remaining = fx.remaining.min(entry.duration);
    } else if active_base_tween {
        entry.duration = fx.duration;
        entry.remaining = fx.remaining.min(fx.duration);
        if let Some([x, y]) = fx.from_pos {
            entry.from.x = x;
            entry.from.y = y;
        }
        if let Some(op) = fx.from_opacity {
            entry.from.opacity = op.clamp(0, 255);
        }
        if let Some([sx, sy]) = fx.from_scale {
            entry.from.scale = sx.clamp(-10_000, 10_000);
            entry.from.scale_y = sy.clamp(-10_000, 10_000);
        }
        if let Some(rot) = fx.from_rotation {
            entry.from.rotation = rot;
        }
    }
    if fx.base_color_to != [0, 0, 0] || fx.base_color_from != [0, 0, 0] {
        entry.to.color = fx.base_color_to.map(|c| c.clamp(-255, 255));
        entry.from.color = if active_base_tween {
            fx.base_color_from.map(|c| c.clamp(-255, 255))
        } else {
            entry.to.color
        };
    }

    let ct = fx.color_transition;
    if ct.to_rgb != [100, 100, 100] || ct.remaining > 0 {
        let dur = ct.duration.max(0);
        let rem = ct.remaining.clamp(0, dur);
        let to = ct.to_rgb.map(|c| c.clamp(0, 200));
        let from = if rem > 0 {
            ct.from_rgb.map(|c| c.clamp(0, 200))
        } else {
            to
        };
        entry.color_transition = ColorTransition {
            from,
            to,
            duration: dur,
            remaining: rem,
        };
        // Avoid double-counting `color_transition` inside `Geometry.color`.
        if fx.base_color_to == [0, 0, 0] && fx.base_color_from == [0, 0, 0] {
            entry.from.color = [0, 0, 0];
            entry.to.color = [0, 0, 0];
        }
    }

    if let Some(off) = fx.offset_effect {
        entry.offset_effect = axis_from_native(off);
    }
    if let Some(zm) = fx.zoom
        && (zm.remaining > 0 || (zm.to[2] > 0 && zm.to[2] != 100))
    {
        let dur = zm.duration.max(0);
        let rem = zm.remaining.clamp(0, dur);
        let to_pct = if zm.to[2] > 0 {
            zm.to[2].clamp(1, 10_000)
        } else {
            100
        };
        let from_pct = if rem > 0 && zm.from[2] > 0 {
            zm.from[2].clamp(1, 10_000)
        } else {
            to_pct
        };
        entry.zoom = ZoomTween {
            from: [zm.from[0], zm.from[1], from_pct],
            to: [zm.to[0], zm.to[1], to_pct],
            duration: dur,
            remaining: rem,
        };
    }
    if let Some(fd) = fx.free_deform
        && fd.active
    {
        entry.to_corners = Some(fd.to_corners);
        entry.from_corners = Some(if active_base_tween {
            fd.from_corners.unwrap_or(fd.to_corners)
        } else {
            fd.to_corners
        });
    }
}

fn apply_native_effects_to_entry(entry: &mut PictureEntry, fx: NativePicEffectsRestore) {
    let active_base_tween = fx.duration > 0 && fx.remaining > 0;
    apply_native_base_and_tone_effects(entry, &fx, active_base_tween);

    if let Some(ce) = fx.color_effect
        && ce.duration > 0
    {
        let period = if ce.sawtooth {
            ce.duration
        } else {
            ce.duration.saturating_mul(2)
        };
        entry.color_effect = Some(ColorEffect {
            channels: ce.rgb.map(|c| c.clamp(0, 200)),
            duration: ce.duration,
            phase: ce.phase.rem_euclid(period.max(1)),
            sawtooth: ce.sawtooth,
        });
    }
    if let Some(sp) = fx.scale_pulse
        && sp.duration > 0
    {
        let pause = sp.pause.max(0);
        entry.scale_pulse = Some(ScalePulse {
            amount: sp.amount,
            duration: sp.duration,
            remaining: sp.remaining.clamp(-pause, sp.duration.saturating_mul(2)),
            pause,
        });
    }
    if let Some(pa) = fx.pattern_anim
        && let Some(frames) = entry.frames.as_mut()
    {
        let total = frames.total_cells();
        if pa.duration > 0 && matches!(pa.mode, -2 | 0 | 1 | 2) {
            let first = pa.first.clamp(1, total);
            let last = pa.last.clamp(1, total);
            let lo = first.min(last);
            let hi = first.max(last);
            frames.first = first;
            frames.last = last;
            frames.duration = pa.duration;
            frames.remaining = pa.remaining.clamp(1, pa.duration);
            frames.mode = pa.mode;
            frames.current = pa.current.clamp(lo, hi);
        }
    }
    if let Some(rso) = fx.rot_scale_offset {
        entry.rot_scale_offset = axis_from_native(rso);
    }
    if let Some(sc) = fx.scale_effect {
        entry.scale_effect = axis_from_native(sc);
    }
    if let Some(rot) = fx.rotation_effect {
        let mut t = scalar_from_native(rot);
        t.from[1] = 0;
        t.to[1] = 0;
        entry.rotation_effect = t;
    }
    if let Some(op) = fx.opacity_effect {
        entry.opacity_effect = scalar_from_native(op);
    }
    entry.conversion_filters = decode_conversion_filters(
        &fx.conversion_filters,
        entry.source.supports_conversion_filters(),
    );
    entry.draw_priority = fx.draw_priority;
    entry.sharp = fx.sharp;
    if let Some(ov) = fx.color_overlay
        && ov.duration > 0
        && ov.remaining > 0
    {
        entry.color_overlay = Some(ColorOverlay {
            channels: ov.rgb.map(|c| c.clamp(0, 200)),
            duration: ov.duration,
            remaining: ov.remaining.min(ov.duration),
        });
    }
    if let Some(fl) = fx.color_flash
        && fl.duration > 0
        && fl.remaining > 0
    {
        entry.color_flash = Some(ColorFlash {
            channels: fl.rgb.map(|c| c.clamp(0, 200)),
            duration: fl.duration,
            remaining: fl.remaining.min(fl.duration),
        });
    }
    if let Some(sw) = fx.swing
        && sw.count > 0
        && sw.leg > 0
    {
        entry.swing = Some(SwingState {
            x: sw.x,
            y: sw.y,
            count: sw.count,
            leg: sw.leg,
            remaining: sw.remaining.clamp(1, sw.leg.saturating_mul(2)),
        });
    }
}

impl PictureManager {
    fn insert_native_restored_entry(
        &mut self,
        id: i32,
        source: PictureSource,
        frames: Option<FrameAnimation>,
        text_reveal: Option<TextReveal>,
        path: String,
        common: NativePicCommon,
    ) {
        if self.pictures.len() >= MAX_PICTURES {
            return;
        }
        let geom = Geometry {
            x: common.pos[0],
            y: common.pos[1],
            // Preserve negative scales (horizontal/vertical mirror flips in native WOLF).
            scale: common.scale[0].clamp(-10_000, 10_000),
            scale_y: common.scale[1].clamp(-10_000, 10_000),
            rotation: common.rotation,
            opacity: common.opacity.clamp(0, 255),
            color: common
                .color
                .map(|c| (f64::from(c.clamp(0, 200) - 100) * 2.55) as i32),
        };
        let pattern = frames.as_ref().map_or(1, |f| f.base);
        let entry = PictureEntry {
            source,
            frames,
            pattern,
            text_reveal,
            path,
            anchor: if common.anchor <= 8 { common.anchor } else { 0 },
            blend: common.blend,
            from: geom,
            to: geom,
            duration: 0,
            remaining: 0,
            deleting: false,
            swing: None,
            scale_effect: AxisTween::constant([100, 100]),
            zoom: ZoomTween::default(),
            scale_pulse: None,
            offset_effect: AxisTween::zero(),
            opacity_effect: AxisTween::zero(),
            color_effect: None,
            color_flash: None,
            color_overlay: None,
            color_transition: ColorTransition::default(),
            pending: false,
            masked: common.masked,
            map_relative: common.map_relative,
            from_corners: None,
            to_corners: None,
            rot_scale_offset: AxisTween::zero(),
            rotation_effect: AxisTween::zero(),
            conversion_filters: PictureFilter::default(),
            draw_priority: 0,
            sharp: false,
            attached_actor: None,
            ignore_map_zoom: false,
            attached_offset: [0, 0],
            attached_actor_present: true,
            attached_actor_orphaned: false,
            elapsed_frames: 0,
        };
        self.pictures.insert(id, entry);
    }

    /// Restores a static image picture imported from a PC native WOLF `.sav` Section 6 entry.
    pub(crate) fn restore_native_image_picture(&mut self, spec: NativeImagePicRestore) {
        let cols = spec.div[0].clamp(1, 4096);
        let rows = spec.div[1].clamp(1, 4096);
        let frames = if cols > 1 || rows > 1 {
            // Preserve `0` / out-of-range patterns as-is so `FrameAnimation::is_cell_visible()`
            // keeps hidden divided-sprite slots transparent (matching `op=150` semantics).
            let cell = if spec.pattern == -1_000_000 {
                1
            } else {
                spec.pattern
            };
            Some(FrameAnimation {
                columns: cols,
                rows,
                base: cell,
                first: 1,
                last: 1,
                current: cell,
                remaining: 0,
                duration: 0,
                mode: 0,
            })
        } else {
            None
        };
        let source = PictureSource::Image {
            path: spec.path.clone(),
            sheet_size: [spec.sheet_size[0].max(1), spec.sheet_size[1].max(1)],
            crop: spec.crop,
        };
        self.insert_native_restored_entry(spec.id, source, frames, None, spec.path, spec.common);
        if let Some(entry) = self.pictures.get_mut(&spec.id) {
            entry.pattern = if spec.pattern == -1_000_000 {
                1
            } else {
                spec.pattern
            };
        }
    }

    /// Restores a generated window (`NineSlice`, `Shape`, or `Gradient`) imported from a PC
    /// native WOLF `.sav` Section 6 entry (`special_flag == 1` or `pic_type == 2`).
    pub(crate) fn restore_native_generated_picture(&mut self, spec: NativeGeneratedPicRestore) {
        self.insert_native_restored_entry(spec.id, spec.source, None, None, spec.path, spec.common);
    }

    /// Restores a dynamic text picture imported from a PC native WOLF `.sav` Section 6 entry.
    pub(crate) fn restore_native_text_picture(&mut self, spec: NativeTextPicRestore) {
        if self.pictures.len() >= MAX_PICTURES {
            return;
        }
        let revision = self.next_text_revision;
        self.next_text_revision = self.next_text_revision.saturating_add(1);
        let size = [
            spec.reveal.canvas_size[0].max(1),
            spec.reveal.canvas_size[1].max(1),
        ];
        let source = PictureSource::DynamicText {
            picture_id: spec.id,
            source_text: spec.source_text.clone(),
            revision,
            size,
        };
        self.insert_native_restored_entry(
            spec.id,
            source,
            None,
            Some(spec.reveal),
            spec.source_text,
            spec.common,
        );
    }

    /// Restores a video picture imported from a PC native WOLF `.sav` Section 6 entry.
    pub(crate) fn restore_native_video_picture(&mut self, spec: NativeVideoPicRestore) {
        if self.pictures.len() >= MAX_PICTURES {
            return;
        }
        let generation = self.allocate_video_generation();
        let (speed_pct, paused, looping, volume_pct, position_ms) = match spec.video {
            Some(v) => (
                if v.speed_pct > 0 {
                    v.speed_pct.clamp(1, 1000)
                } else if v.playing == 0 {
                    0
                } else {
                    100
                },
                v.playing == 0,
                if v.looping < 0 {
                    crate::video_probe::is_looping_video_name(&spec.path)
                } else {
                    v.looping != 0
                },
                if (0..=100).contains(&v.volume_pct) {
                    v.volume_pct
                } else {
                    100
                },
                v.position_ms.max(0),
            ),
            None => (
                100,
                false,
                crate::video_probe::is_looping_video_name(&spec.path),
                100,
                0,
            ),
        };
        let source = PictureSource::Video {
            picture_id: spec.id,
            path: spec.path.clone(),
            frame_index: 0,
            size: [spec.size[0].max(1), spec.size[1].max(1)],
            looping,
            generation,
            speed_pct,
            paused,
            volume_pct,
            position_ms,
            seek_dirty: position_ms > 0,
        };
        self.insert_native_restored_entry(spec.id, source, None, None, spec.path, spec.common);
    }

    /// Restores a dynamically synthesized `<XY_IMAGE>`/`<XYN_IMAGE>` picture from Section 1 + 6.
    pub(crate) fn restore_native_dynamic_rgba_picture(
        &mut self,
        spec: NativeDynamicRgbaPicRestore,
    ) {
        if self.pictures.len() >= MAX_PICTURES {
            return;
        }
        let cols = spec.div[0].clamp(1, 4096);
        let rows = spec.div[1].clamp(1, 4096);
        let frames = if cols > 1 || rows > 1 {
            let cell = if spec.pattern == -1_000_000 {
                1
            } else {
                spec.pattern
            };
            Some(FrameAnimation {
                columns: cols,
                rows,
                base: cell,
                first: 1,
                last: 1,
                current: cell,
                remaining: 0,
                duration: 0,
                mode: 0,
            })
        } else {
            None
        };
        let image_id = self.allocate_dynamic_image_id();
        let size = [spec.image.width.max(1), spec.image.height.max(1)];
        let source = PictureSource::DynamicRgba {
            image_id,
            size,
            image: spec.image,
            crop: spec.crop,
        };
        self.insert_native_restored_entry(spec.id, source, frames, None, spec.path, spec.common);
        if let Some(entry) = self.pictures.get_mut(&spec.id) {
            entry.pattern = if spec.pattern == -1_000_000 {
                1
            } else {
                spec.pattern
            };
        }
    }

    /// Restores an actor-picture attachment (`290[chara] 0x341`) from Section 2/5 `Chara+0x1a4`.
    pub(crate) fn restore_native_attached_actor(
        &mut self,
        pic_id: i32,
        actor_id: i32,
        relative_layer: i32,
        ignore_map_zoom: bool,
    ) {
        if let Some(entry) = self.pictures.get_mut(&pic_id) {
            entry.attached_actor = Some((actor_id, relative_layer));
            entry.ignore_map_zoom = ignore_map_zoom;
            entry.attached_actor_present = true;
            entry.attached_actor_orphaned = false;
        }
    }

    /// Applies decoded Section 6 in-flight `op=150`/`op=290` tweens, filters, and free-deform
    /// state onto an already-restored picture slot `id`.
    pub(crate) fn apply_native_picture_effects(&mut self, id: i32, fx: NativePicEffectsRestore) {
        if let Some(entry) = self.pictures.get_mut(&id) {
            apply_native_effects_to_entry(entry, fx);
        }
    }

    /// Restores active map/scene zoom from a PC native WOLF `.sav` Section 2 entry.
    pub(crate) fn set_native_scene_zoom(&mut self, center: [i32; 2], percent: i32) {
        if percent > 0 && percent != 100 {
            let clamped = [center[0], center[1], percent.clamp(1, 10_000)];
            self.scene_zoom = ZoomTween {
                from: clamped,
                to: clamped,
                duration: 0,
                remaining: 0,
            };
        }
    }

    /// Restores a full in-flight map/scene zoom tween from a PC native WOLF `.sav` Section 2 entry.
    pub(crate) fn set_native_scene_zoom_tween(&mut self, tween: NativeZoomTween) {
        if tween.remaining > 0 && tween.duration > 0 {
            self.scene_zoom = ZoomTween {
                from: [tween.from[0], tween.from[1], tween.from[2].clamp(1, 10_000)],
                to: [tween.to[0], tween.to[1], tween.to[2].clamp(1, 10_000)],
                duration: tween.duration,
                remaining: tween.remaining.min(tween.duration),
            };
        } else if tween.to[2] > 0 && tween.to[2] != 100 {
            self.set_native_scene_zoom([tween.to[0], tween.to[1]], tween.to[2]);
        }
    }

    /// Restores active screen tone & flash state from a PC native WOLF `.sav` Section 3 entry.
    pub(crate) fn set_native_screen_tone(&mut self, tone: super::ScreenToneFlash) {
        self.screen = tone;
    }

    /// Restores map & full-screen HSB/Gaussian-blur filter tweens from Section 3 (`sver >= 137`).
    pub(crate) fn set_native_screen_filters(&mut self, filters: NativeScreenFilters) {
        if !filters.enabled {
            self.map_hsb_filter = HsbTween::default();
            self.map_blur_filter = BlurTween::default();
            self.screen_hsb_filter = HsbTween::default();
            self.screen_blur_filter = BlurTween::default();
            return;
        }
        let restore_hsb = |src: crate::native_sav::NativeHsbTween| -> HsbTween {
            let dur = src.duration.max(0);
            let rem = src.remaining.clamp(0, dur);
            let clamp_rgb = |rgb: [i32; 3]| {
                [
                    if src.hue_lock {
                        rgb[0]
                    } else {
                        crate::render_scene::wrap_hue_signed_deg(rgb[0])
                    },
                    rgb[1].clamp(-255, 255),
                    rgb[2].clamp(-255, 255),
                ]
            };
            let to = clamp_rgb(src.to);
            let from = if rem > 0 { clamp_rgb(src.from) } else { to };
            HsbTween {
                from,
                to,
                duration: dur,
                remaining: rem,
                hue_lock: src.hue_lock,
            }
        };
        let restore_blur = |src: crate::native_sav::NativeBlurTween| -> BlurTween {
            let dur = src.duration.max(0);
            let rem = src.remaining.clamp(0, dur);
            let to = src.to.clamp(0, 16);
            let from = if rem > 0 { src.from.clamp(0, 16) } else { to };
            BlurTween {
                from,
                to,
                duration: dur,
                remaining: rem,
            }
        };
        self.map_hsb_filter = restore_hsb(filters.map_hsb);
        self.map_blur_filter = restore_blur(filters.map_blur);
        self.screen_hsb_filter = restore_hsb(filters.screen_hsb);
        self.screen_blur_filter = restore_blur(filters.screen_blur);
    }

    /// Restores persisted Section 6 ScreenMask replay operations (`sver >= 147`).
    pub(crate) fn restore_native_screen_mask_ops(
        &mut self,
        entries: &[NativeScreenMaskEntry],
        text_encoding: TextEncoding,
        assets: Option<&dyn crate::host::AssetHost>,
    ) {
        if entries.is_empty() {
            return;
        }
        self.screen_mask_ops.clear();
        for entry in entries {
            if entry.path.is_empty() {
                if entry.mode == 1 {
                    self.screen_mask_ops.push(ScreenMaskOp::Fill);
                } else {
                    self.screen_mask_ops.push(ScreenMaskOp::Clear);
                }
            } else {
                let path = entry.path.resolve_asset(text_encoding, assets);
                if path.is_empty() {
                    continue;
                }
                let centered = (entry.mode & 0x10) != 0 || entry.mode == 2 || entry.mode == 3;
                let is_or = (entry.mode & 0x01) != 0;
                let texture = TextureRef::ImagePath(path);
                let op = if is_or {
                    ScreenMaskOp::OrImage {
                        texture,
                        x: entry.x,
                        y: entry.y,
                        centered,
                    }
                } else {
                    ScreenMaskOp::AndImage {
                        texture,
                        x: entry.x,
                        y: entry.y,
                        centered,
                    }
                };
                self.screen_mask_ops.push(op);
            }
        }
    }
}
