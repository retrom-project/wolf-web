//! Picture source descriptors, live picture slot entries, transition slot, and delay-queue items.

use super::tweens::{
    AxisTween, ColorEffect, ColorFlash, ColorOverlay, ColorTransition, FrameAnimation, Geometry,
    HsbTween, ScalePulse, SwingState, ZoomTween,
};
use crate::render_scene::{
    BlendMode, DynamicRgbaImage, GradientSpec, NineSliceSpec, PictureFilter, QuadFilter, UvRect,
};
use crate::rich_text::TextReveal;
use serde::{Deserialize, Serialize};

/// Built-in procedural simple-window shapes created by WOLF `150` (`<SQUARE>`, `<CIRCLE>`,
/// `<TRI-UP>`, `<TRI-DOWN>`, `<TRI-LEFT>`, `<TRI-RIGHT>`, `<LINE>`, plus hollow `FRAME` /
/// `<FRAME>` outline variants).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShapeKind {
    Square,
    SquareFrame,
    Circle,
    TriUp,
    TriDown,
    TriLeft,
    TriRight,
    Line,
    CircleFrame,
    TriUpFrame,
    TriDownFrame,
    TriLeftFrame,
    TriRightFrame,
}

fn default_one_u32() -> u32 {
    1
}

const fn default_one_i32() -> i32 {
    1
}

const fn default_video_hundred() -> i32 {
    100
}

/// Logical texture source owned by a picture entry (never holds RGBA pixel buffers except `<XY_IMAGE>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PictureSource {
    Image {
        path: String,
        sheet_size: [u32; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<[u32; 4]>,
    },
    Gradient(GradientSpec),
    Shape {
        kind: ShapeKind,
        width: u32,
        height: u32,
        #[serde(default = "default_one_u32")]
        thickness: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signed_delta: Option<[i32; 2]>,
    },
    NineSlice(NineSliceSpec),
    DynamicText {
        picture_id: i32,
        source_text: String,
        revision: u64,
        size: [u32; 2],
    },
    Video {
        picture_id: i32,
        path: String,
        frame_index: u64,
        size: [u32; 2],
        #[serde(default)]
        looping: bool,
        #[serde(default)]
        generation: u64,
        /// Playback speed percentage (`290[pic] 0x120`, default `100` = 1.0x; `0` when paused).
        #[serde(default = "default_video_hundred")]
        speed_pct: i32,
        /// Whether playback is currently paused (`290[pic] 0x120` with `speed <= 0`).
        #[serde(default)]
        paused: bool,
        /// Video audio volume percentage (`290[pic] 0x140`, `0..=100`, default `100`).
        #[serde(default = "default_video_hundred")]
        volume_pct: i32,
        /// Tracked video playback position in milliseconds (`290[pic] 0x130` & `124 0x4000 sel 21`).
        #[serde(default)]
        position_ms: i32,
        /// `true` when an explicit `0x130` seek arrived before the host video decoder opened.
        #[serde(default)]
        seek_dirty: bool,
    },
    Screenshot {
        capture_id: u64,
        size: [u32; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<[u32; 4]>,
        /// `true` for `<MAP_SCREENSHOT>` (pre-UI map-only capture -> `TextureRef::MapCapture`),
        /// `false` for `<SCREENSHOT>` (full framebuffer -> `TextureRef::ScreenCapture`).
        #[serde(default)]
        map_only: bool,
    },
    /// Dynamically synthesized RGBA8 image (`<XY_IMAGE/...>` / `<XYN_IMAGE/...>`).
    DynamicRgba {
        image_id: u64,
        size: [u32; 2],
        image: DynamicRgbaImage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<[u32; 4]>,
    },
}

impl PictureSource {
    /// Returns `true` when `290[pic]` conversion filters (`0x150..0x180, 0x1A0`) apply to this
    /// picture source (native `sub_98A540`: skips DynamicText `byte+764`, procedural Shapes/Gradients
    /// `pic[310] >= 0`, and Video `pic[351] == 1`).
    pub const fn supports_conversion_filters(&self) -> bool {
        !matches!(
            self,
            Self::DynamicText { .. } | Self::Video { .. } | Self::Shape { .. } | Self::Gradient(_)
        )
    }

    /// Returns `true` when `pattern == 0` hides the picture in native WOLF (`GamePro.exe 3.73`).
    /// File/image-backed sources hide on `pattern == 0` (even when undivided `1x1`), whereas
    /// dynamic text and generated windows/shapes ignore `pattern == 0` and remain visible.
    pub const fn hides_on_zero_pattern(&self) -> bool {
        !matches!(
            self,
            Self::DynamicText { .. } | Self::Gradient(_) | Self::Shape { .. } | Self::NineSlice(_)
        )
    }

    /// Returns the logical pixel dimensions `[width, height]` of the picture (before frame division).
    pub const fn full_dimensions(&self) -> [u32; 2] {
        match self {
            Self::Image {
                sheet_size, crop, ..
            } => match crop {
                Some([_, _, cw, ch]) => [*cw, *ch],
                None => *sheet_size,
            },
            Self::Gradient(g) => [g.width, g.height],
            Self::Shape { width, height, .. } => [*width, *height],
            Self::NineSlice(n) => [n.width, n.height],
            Self::DynamicText { size, .. } | Self::Video { size, .. } => *size,
            Self::Screenshot { size, crop, .. } | Self::DynamicRgba { size, crop, .. } => {
                match crop {
                    Some([_, _, cw, ch]) => [*cw, *ch],
                    None => *size,
                }
            }
        }
    }

    /// Composes any `<CUT/X...>` source crop sub-rectangle with a divided-sheet `frame_uv`.
    pub(super) fn source_uv(&self, frame_uv: UvRect) -> UvRect {
        let (base, crop) = match self {
            Self::Image {
                sheet_size, crop, ..
            } => (*sheet_size, *crop),
            Self::Screenshot { size, crop, .. } | Self::DynamicRgba { size, crop, .. } => {
                (*size, *crop)
            }
            _ => return frame_uv,
        };
        let Some([cx, cy, cw, ch]) = crop else {
            return frame_uv;
        };
        let bw = base[0].max(1) as f32;
        let bh = base[1].max(1) as f32;
        let u0 = cx as f32 / bw;
        let v0 = cy as f32 / bh;
        let du = cw as f32 / bw;
        let dv = ch as f32 / bh;
        UvRect {
            u_min: u0 + frame_uv.u_min * du,
            v_min: v0 + frame_uv.v_min * dv,
            u_max: u0 + frame_uv.u_max * du,
            v_max: v0 + frame_uv.v_max * dv,
        }
    }
}

/// Pending framebuffer capture requested by `<SCREENSHOT>`, `161`, `162`, or `map_transition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRequest {
    pub capture_id: u64,
    pub viewport: [u32; 2],
}

const fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "PictureEntryDeser")]
pub(super) struct PictureEntry {
    pub source: PictureSource,
    pub frames: Option<FrameAnimation>,
    /// Raw 1-based pattern value (`args[5]` from `op=150` Show/Move; default `1`).
    #[serde(default = "default_one_i32")]
    pub pattern: i32,
    pub text_reveal: Option<TextReveal>,
    pub path: String,
    pub anchor: u32,
    pub blend: BlendMode,
    pub from: Geometry,
    pub to: Geometry,
    pub duration: i32,
    pub remaining: i32,
    pub deleting: bool,
    pub swing: Option<SwingState>,
    pub scale_effect: AxisTween,
    pub zoom: ZoomTween,
    pub scale_pulse: Option<ScalePulse>,
    pub offset_effect: AxisTween,
    pub opacity_effect: AxisTween,
    pub color_effect: Option<ColorEffect>,
    pub color_flash: Option<ColorFlash>,
    pub color_overlay: Option<ColorOverlay>,
    pub color_transition: ColorTransition,
    pub pending: bool,
    pub masked: bool,
    pub map_relative: bool,
    /// Optional 4-corner free-deformation source vertices (`[TL, TR, BR, BL]`).
    #[serde(default)]
    pub from_corners: Option<[[i32; 2]; 4]>,
    /// Optional 4-corner free-deformation target vertices (`[TL, TR, BR, BL]`).
    #[serde(default)]
    pub to_corners: Option<[[i32; 2]; 4]>,
    /// Rotation- & scale-aware local pixel offset (`290[pic] 0x0B0`, reset by `0x190`).
    #[serde(default = "AxisTween::zero")]
    pub rot_scale_offset: AxisTween,
    /// Separate additive rotation offset in tenth-degrees (`290[pic] 0x0D0`, reset by `0x190`).
    #[serde(default = "AxisTween::zero")]
    pub rotation_effect: AxisTween,
    /// Ordered stack of `290[pic]` conversion filters (`0x150..0x180`, `0x1A0`, reset by `0x1B0`).
    #[serde(default, skip_serializing_if = "PictureFilter::is_empty")]
    pub conversion_filters: PictureFilter,
    /// WOLF 3.5x picture draw priority (`290` `0x1c0`, default `0`; preserved by `0x190`, reset on Create).
    #[serde(default)]
    pub draw_priority: i32,
    /// Per-picture sharp/nearest-neighbor scaling flag captured from one-shot `Sys[123]`
    /// (`次表示ﾋﾟｸﾁｬ拡縮くっきり(1=YES)`) at picture creation.
    #[serde(default)]
    pub sharp: bool,
    /// Optional actor attachment (`290[chara] 0x341`, `(actor_id, relative_layer)`).
    #[serde(default)]
    pub attached_actor: Option<(i32, i32)>,
    /// When `true` (`290[chara] 0x341` `args[6] != 0`), attached picture does NOT scale with map zoom.
    #[serde(default)]
    pub ignore_map_zoom: bool,
    /// Current screen-space offset of `attached_actor` synced each frame before render.
    #[serde(default)]
    pub attached_offset: [i32; 2],
    /// `true` while `attached_actor` exists on the current map.
    #[serde(default = "default_true_bool")]
    pub attached_actor_present: bool,
    /// `true` once a cross-map transfer invalidated a map-event attachment (`actor_id >= 0`).
    #[serde(default)]
    pub attached_actor_orphaned: bool,
    /// Elapsed visible frames since picture creation.
    #[serde(default)]
    pub elapsed_frames: u32,
}

/// Deserialization wire representation for [`PictureEntry`] preserving 100% backward compatibility
/// with legacy `WLFWEB01` saves storing flat `hsb_filter` / `blur_radius` / `invert` / `level`
/// (`level_filter`) fields alongside the ordered `conversion_filters` stack.
#[derive(Deserialize)]
struct PictureEntryDeser {
    source: PictureSource,
    frames: Option<FrameAnimation>,
    #[serde(default = "default_one_i32")]
    pattern: i32,
    text_reveal: Option<TextReveal>,
    path: String,
    anchor: u32,
    blend: BlendMode,
    from: Geometry,
    to: Geometry,
    duration: i32,
    remaining: i32,
    deleting: bool,
    swing: Option<SwingState>,
    scale_effect: AxisTween,
    zoom: ZoomTween,
    scale_pulse: Option<ScalePulse>,
    offset_effect: AxisTween,
    opacity_effect: AxisTween,
    color_effect: Option<ColorEffect>,
    color_flash: Option<ColorFlash>,
    color_overlay: Option<ColorOverlay>,
    color_transition: ColorTransition,
    pending: bool,
    masked: bool,
    map_relative: bool,
    #[serde(default)]
    from_corners: Option<[[i32; 2]; 4]>,
    #[serde(default)]
    to_corners: Option<[[i32; 2]; 4]>,
    #[serde(default = "AxisTween::zero")]
    rot_scale_offset: AxisTween,
    #[serde(default = "AxisTween::zero")]
    rotation_effect: AxisTween,
    #[serde(default)]
    conversion_filters: PictureFilter,
    #[serde(default)]
    hsb_filter: HsbTween,
    #[serde(default)]
    blur_radius: u8,
    #[serde(default)]
    invert: bool,
    #[serde(default, alias = "level_filter")]
    level: Option<[u8; 4]>,
    #[serde(default)]
    draw_priority: i32,
    #[serde(default)]
    sharp: bool,
    #[serde(default)]
    attached_actor: Option<(i32, i32)>,
    #[serde(default)]
    ignore_map_zoom: bool,
    #[serde(default)]
    attached_offset: [i32; 2],
    #[serde(default = "default_true_bool")]
    attached_actor_present: bool,
    #[serde(default)]
    attached_actor_orphaned: bool,
    #[serde(default)]
    elapsed_frames: u32,
}

impl From<PictureEntryDeser> for PictureEntry {
    fn from(raw: PictureEntryDeser) -> Self {
        let mut conversion_filters = raw.conversion_filters;
        if conversion_filters.is_empty() {
            let legacy_qf = QuadFilter {
                hsb: raw.hsb_filter.current(),
                blur_radius: raw.blur_radius,
            };
            conversion_filters = PictureFilter::from_legacy(
                Some(legacy_qf),
                raw.hsb_filter.hue_lock,
                raw.level,
                raw.invert,
            );
        }
        Self {
            source: raw.source,
            frames: raw.frames,
            pattern: raw.pattern,
            text_reveal: raw.text_reveal,
            path: raw.path,
            anchor: raw.anchor,
            blend: raw.blend,
            from: raw.from,
            to: raw.to,
            duration: raw.duration,
            remaining: raw.remaining,
            deleting: raw.deleting,
            swing: raw.swing,
            scale_effect: raw.scale_effect,
            zoom: raw.zoom,
            scale_pulse: raw.scale_pulse,
            offset_effect: raw.offset_effect,
            opacity_effect: raw.opacity_effect,
            color_effect: raw.color_effect,
            color_flash: raw.color_flash,
            color_overlay: raw.color_overlay,
            color_transition: raw.color_transition,
            pending: raw.pending,
            masked: raw.masked,
            map_relative: raw.map_relative,
            from_corners: raw.from_corners,
            to_corners: raw.to_corners,
            rot_scale_offset: raw.rot_scale_offset,
            rotation_effect: raw.rotation_effect,
            conversion_filters,
            draw_priority: raw.draw_priority,
            sharp: raw.sharp,
            attached_actor: raw.attached_actor,
            ignore_map_zoom: raw.ignore_map_zoom,
            attached_offset: raw.attached_offset,
            attached_actor_present: raw.attached_actor_present,
            attached_actor_orphaned: raw.attached_actor_orphaned,
            elapsed_frames: raw.elapsed_frames,
        }
    }
}

impl PictureEntry {
    pub fn deleted(&self) -> bool {
        self.deleting && self.remaining <= 0
    }

    pub fn logical_dimensions(&self) -> [u32; 2] {
        let full = self.source.full_dimensions();
        if let Some(frames) = &self.frames {
            frames.cell_dimensions(full)
        } else {
            full
        }
    }

    pub fn current_corners(&self) -> Option<[[i32; 2]; 4]> {
        let to = self.to_corners?;
        let from = self.from_corners.unwrap_or(to);
        if self.deleting || self.duration <= 0 || self.remaining <= 0 {
            return Some(to);
        }
        Some(std::array::from_fn(|corner| {
            std::array::from_fn(|axis| {
                (i64::from(to[corner][axis])
                    + (i64::from(from[corner][axis]) - i64::from(to[corner][axis]))
                        * i64::from(self.remaining)
                        / i64::from(self.duration)) as i32
            })
        }))
    }

    /// Returns the picture's current 4 corners in clockwise `[TL, TR, BR, BL]` order,
    /// materializing the axis-aligned scaled rectangle from `(x, y, dims, scale, anchor)` when
    /// the picture is not yet in free-deform mode (matching `GamePro.exe` `sub_698130`
    /// `0x6984a8..0x699381`).
    pub fn effective_corners(&self) -> [[i32; 2]; 4] {
        if let Some(corners) = self.current_corners() {
            return corners;
        }
        let cur = self.current();
        let [w, h] = self.logical_dimensions();
        let cur_w = f64::from(w) * f64::from(cur.scale) / 100.0;
        let cur_h = f64::from(h) * f64::from(cur.scale_y) / 100.0;
        let (fx, fy) = match self.anchor {
            1 => (0.5, 0.5),
            2 => (0.0, 1.0),
            3 => (1.0, 0.0),
            4 => (1.0, 1.0),
            5 => (0.5, 0.0),
            6 => (0.5, 1.0),
            7 => (0.0, 0.5),
            8 => (1.0, 0.5),
            _ => (0.0, 0.0),
        };
        let x0 = (f64::from(cur.x) - fx * cur_w).round() as i32;
        let y0 = (f64::from(cur.y) - fy * cur_h).round() as i32;
        let x1 = (f64::from(cur.x) + (1.0 - fx) * cur_w).round() as i32;
        let y1 = (f64::from(cur.y) + (1.0 - fy) * cur_h).round() as i32;
        [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
    }

    pub fn current(&self) -> Geometry {
        let interpolate = |a: i32, b: i32| {
            if self.duration <= 0 || self.remaining <= 0 {
                b
            } else {
                (i64::from(b)
                    + (i64::from(a) - i64::from(b)) * i64::from(self.remaining)
                        / i64::from(self.duration)) as i32
            }
        };
        // Native WOLF (`Game.exe` 2.x `0x4967d7..0x496856` & 3.31 `0x6bc584..0x6bc5b3`):
        // while `deleting` is active, geometry stays at static `self.to` while opacity fades
        // linearly `to.opacity * remaining / duration` and RGB color continues interpolating.
        if self.deleting {
            let opacity = if self.duration <= 0 || self.remaining <= 0 {
                0
            } else {
                (i64::from(self.to.opacity) * i64::from(self.remaining) / i64::from(self.duration))
                    as i32
            };
            return Geometry {
                opacity,
                color: std::array::from_fn(|i| interpolate(self.from.color[i], self.to.color[i])),
                ..self.to
            };
        }
        Geometry {
            x: interpolate(self.from.x, self.to.x),
            y: interpolate(self.from.y, self.to.y),
            scale: interpolate(self.from.scale, self.to.scale),
            scale_y: interpolate(self.from.scale_y, self.to.scale_y),
            rotation: interpolate(self.from.rotation, self.to.rotation),
            opacity: interpolate(self.from.opacity, self.to.opacity),
            color: std::array::from_fn(|i| interpolate(self.from.color[i], self.to.color[i])),
        }
    }

    pub fn is_dynamic(&self) -> bool {
        (self.duration > 0 && self.remaining > 0)
            || self.swing.is_some_and(|s| s.count > 0)
            || self.scale_effect.remaining > 0
            || self.offset_effect.remaining > 0
            || self.opacity_effect.remaining > 0
            || self.zoom.remaining > 0
            || self
                .scale_pulse
                .is_some_and(|p| p.duration > 0 && p.remaining >= 0)
            || self.color_effect.is_some_and(|c| c.duration > 0)
            || self.color_flash.is_some_and(|f| f.remaining > 0)
            || self.color_overlay.is_some_and(|o| o.remaining > 0)
            || self.color_transition.remaining > 0
            || self.rot_scale_offset.remaining > 0
            || self.rotation_effect.remaining > 0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct TransitionSlot {
    pub kind: i32,
    pub duration: i32,
    pub gate: bool,
    pub black_backdrop: bool,
    #[serde(default)]
    pub fade_in_from_black: bool,
    pub prepared_capture: Option<u64>,
    pub active: bool,
    pub timer: i32,
    pub draw_timer: i32,
    pub active_duration: i32,
    pub active_kind: i32,
    pub mask_path: Option<String>,
    pub active_mask_path: Option<String>,
}

impl Default for TransitionSlot {
    fn default() -> Self {
        Self {
            kind: -1,
            duration: 0,
            gate: false,
            black_backdrop: false,
            fade_in_from_black: false,
            prepared_capture: None,
            active: false,
            timer: 0,
            draw_timer: 0,
            active_duration: 0,
            active_kind: -1,
            mask_path: None,
            active_mask_path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct QueuedCommand {
    pub opcode: u32,
    pub raw: Vec<i32>,
    pub args: Vec<i32>,
    pub text: String,
    pub prepared_source: Option<PictureSource>,
    pub text_reveal: Option<TextReveal>,
    pub delay: i32,
}

impl QueuedCommand {
    pub fn picture_id(&self) -> i32 {
        self.args[if self.opcode == 290 { 2 } else { 1 }]
    }

    pub fn is_delete(&self) -> bool {
        self.opcode == 150 && (self.args.first().copied().unwrap_or(0) & 0xF) == 2
    }

    pub fn overlaps_cancel_range(&self, first: i32, last: i32) -> bool {
        let lo = first.min(last);
        let hi = first.max(last);
        if self.opcode == 290 && self.args.len() >= 4 {
            let e_lo = self.args[2].min(self.args[3]);
            let e_hi = self.args[2].max(self.args[3]);
            e_lo <= hi && e_hi >= lo
        } else if self.is_delete()
            && ((self.args[0] as u32) & 0x0100_0000) != 0
            && self.args.len() >= 6
        {
            let d_lo = self.args[1].min(self.args[5]);
            let d_hi = self.args[1].max(self.args[5]);
            d_lo <= hi && d_hi >= lo
        } else {
            (lo..=hi).contains(&self.picture_id())
        }
    }
}
