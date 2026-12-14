//! Pure state machine for WOLF pictures (`150`/`290`), screen tone/flash (`151`), and
//! transitions (`160..162`), emitting GPU-ready [`RenderScene`] draw lists with ZERO CPU
//! pixel blending.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_media.rs`, `native_media/screen.rs`:
//! `A18DF0`, `98A2F0`, `996470`, `996B80`, `964370`, `9652B0`, `A1AF40`).

use crate::host::VideoCommand;
use crate::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, DynamicRgbaImage, DynamicTextOverlay, GradientSpec,
    NineSliceSpec, PictureFilter, QuadFilter, QuadGeometry, RenderLayer, RenderScene, SceneZoom,
    ScreenFlash, ScreenMaskOp, TextureRef, TransitionKind, TransitionState, UvRect, WOLF_PI,
    wrap_hue_signed_deg,
};
use crate::rich_text::{
    TextReveal, extract_visible_text, merge_visible_overlay_runs_with_shadows,
    snap_text_overlay_rect,
};
use crate::video_probe::{is_looping_video_name, is_video_picture_path};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

const MAX_DURATION: i32 = 1_000_000;
/// Active picture slot cap (`65_536` accommodates large map-linked picture layers such as
/// 90x93 procedural farm/village maps while still bounding memory against runaway scripts).
const MAX_PICTURES: usize = 65_536;
const MAX_QUEUED: usize = 16_384;
/// Native WOLF RPG Editor concurrent movie picture limit (`wolf-rs` `native_services.rs:426`).
pub const MAX_ACTIVE_VIDEOS: usize = 8;

/// Errors returned by [`PictureManager`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PictureError {
    #[error("invalid picture/media arguments: {0}")]
    InvalidArgs(String),
    #[error("unsupported media command or flag: {0}")]
    Unsupported(String),
    #[error("picture state limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("invalid coordinate or numeric overflow: {0}")]
    Overflow(String),
    #[error("invalid serialized picture state: {0}")]
    InvalidState(String),
    #[error("asset dimension lookup failed: {0}")]
    AssetLookup(String),
}

/// Outcome of executing a picture/transition command (`150`/`151`/`160..162`/`290`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaOutcome {
    /// Command applied immediately (or enqueued via its delay parameter).
    Applied,
    /// Native `AL=0`: retain the command PC and retry on a later host tick (e.g. `161`/`162` while transition active).
    Retry,
}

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

/// Logical texture source owned by a picture entry (never holds RGBA pixel buffers).
fn default_one_u32() -> u32 {
    1
}

const fn default_video_hundred() -> i32 {
    100
}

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
    fn source_uv(&self, frame_uv: UvRect) -> UvRect {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Geometry {
    x: i32,
    y: i32,
    scale: i32,
    scale_y: i32,
    rotation: i32,
    opacity: i32,
    color: [i32; 3],
}

fn default_one() -> i32 {
    1
}

/// 2D row-major sprite sheet frame animation state (`986F0B..986FE9` / `997162..997391`),
/// emitting UV slices with zero pixel copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FrameAnimation {
    columns: i32,
    #[serde(default = "default_one")]
    rows: i32,
    base: i32,
    first: i32,
    last: i32,
    current: i32,
    remaining: i32,
    duration: i32,
    mode: i32,
}

impl FrameAnimation {
    fn total_cells(&self) -> i32 {
        self.columns.max(1).saturating_mul(self.rows.max(1))
    }

    fn validate(&self, sheet_size: [u32; 2]) -> Result<(), PictureError> {
        validate_duration(self.duration)?;
        let total = self.total_cells();
        if self.columns <= 0
            || self.columns > 4096
            || self.rows <= 0
            || self.rows > 4096
            || sheet_size[0] < self.columns as u32
            || sheet_size[1] < self.rows as u32
            || !(1..=total).contains(&self.base)
            || (self.duration > 0
                && (!(1..=total).contains(&self.first)
                    || !(1..=total).contains(&self.last)
                    || !(self.first.min(self.last)..=self.first.max(self.last))
                        .contains(&self.current)
                    || self.remaining <= 0
                    || self.remaining > self.duration
                    || !matches!(self.mode, -2 | 0 | 1 | 2)))
        {
            return Err(PictureError::InvalidState(
                "invalid divided sprite frame animation".into(),
            ));
        }
        Ok(())
    }

    fn active_cell_one_based(&self) -> i32 {
        if self.duration > 0 {
            self.current
        } else {
            self.base
        }
    }

    fn active_cell_zero_based(&self) -> u32 {
        (self.active_cell_one_based() - 1).max(0) as u32
    }

    fn uv_rect(&self) -> UvRect {
        let cols = self.columns.max(1) as u32;
        let rows = self.rows.max(1) as u32;
        let max_idx = cols.saturating_mul(rows).saturating_sub(1);
        let idx = self.active_cell_zero_based().min(max_idx);
        let col = (idx % cols) as f32;
        let row = (idx / cols) as f32;
        let cols_f = cols as f32;
        let rows_f = rows as f32;
        UvRect {
            u_min: col / cols_f,
            v_min: row / rows_f,
            u_max: (col + 1.0) / cols_f,
            v_max: (row + 1.0) / rows_f,
        }
    }

    fn cell_dimensions(&self, sheet_size: [u32; 2]) -> [u32; 2] {
        [
            (sheet_size[0] / self.columns.max(1) as u32).max(1),
            (sheet_size[1] / self.rows.max(1) as u32).max(1),
        ]
    }

    fn tick(&mut self) -> Result<bool, PictureError> {
        if self.duration <= 0 {
            return Ok(false);
        }
        self.remaining -= 1;
        if self.remaining != 0 {
            return Ok(false);
        }
        let step = (self.last - self.first).signum();
        match self.mode {
            0 if self.current == self.last => self.duration = 0,
            0 => {
                self.current += step;
                self.base = self.current;
            }
            1 if self.current == self.last => self.current = self.first,
            1 => self.current += step,
            2 if self.current == self.last => {
                self.mode = -2;
                self.current -= step;
            }
            2 => self.current += step,
            -2 if self.current == self.first => {
                self.mode = 2;
                self.current += step;
            }
            -2 => self.current -= step,
            _ => {
                return Err(PictureError::InvalidState(
                    "unsupported frame animation mode".into(),
                ));
            }
        }
        self.remaining = self.duration;
        Ok(true)
    }
}

/// Triangular additive scale pulse (`9A3D7B` / `997136` / `998599`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ScalePulse {
    amount: [i32; 2],
    duration: i32,
    remaining: i32,
    pause: i32,
}

impl ScalePulse {
    fn current(self) -> [f32; 2] {
        if self.duration <= 0 || self.remaining < 0 {
            return [0.0; 2];
        }
        self.amount.map(|v| {
            v as f32 * (self.duration - (self.remaining - self.duration).abs()) as f32
                / self.duration as f32
        })
    }

    fn tick(&mut self) {
        if self.duration > 0 {
            self.remaining -= 1;
            if self.remaining <= -self.pause {
                self.remaining = 2 * self.duration;
            }
        }
    }
}

/// Retargetable 2-axis linear effect (`9A3E6C`/`9973E0`/`998495`), used for scale, offset, and opacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct AxisTween {
    from: [i32; 2],
    to: [i32; 2],
    duration: i32,
    remaining: i32,
}

impl AxisTween {
    const fn constant(value: [i32; 2]) -> Self {
        Self {
            from: value,
            to: value,
            duration: 0,
            remaining: 0,
        }
    }

    const fn zero() -> Self {
        Self::constant([0, 0])
    }

    fn set(&mut self, to: [i32; 2], duration: i32) {
        self.from = std::array::from_fn(|i| {
            self.to[i].wrapping_sub(
                self.to[i]
                    .wrapping_sub(self.from[i])
                    .wrapping_mul(self.remaining)
                    / self.duration.max(1),
            )
        });
        self.to = to;
        self.duration = duration;
        self.remaining = duration;
    }

    fn current(self) -> [f32; 2] {
        std::array::from_fn(|i| {
            self.to[i] as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32
        })
    }

    fn tick(&mut self) {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.from = self.to;
            }
        }
    }
}

/// Picture/scene zoom tween (`290` type 4 / selector 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ZoomTween {
    from: [i32; 3],
    to: [i32; 3],
    duration: i32,
    remaining: i32,
}

impl Default for ZoomTween {
    fn default() -> Self {
        Self {
            from: [0, 0, 100],
            to: [0, 0, 100],
            duration: 0,
            remaining: 0,
        }
    }
}

impl ZoomTween {
    fn current(self) -> [f32; 3] {
        std::array::from_fn(|i| {
            self.to[i] as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32
        })
    }

    fn set(&mut self, target: [i32; 3], duration: i32) {
        let mut from = std::array::from_fn(|i| {
            self.to[i]
                - ((i64::from(self.to[i]) - i64::from(self.from[i])) * i64::from(self.remaining)
                    / i64::from(self.duration.max(1))) as i32
        });
        // 9A3BAB: at neutral scale the old center has no visible meaning.
        if from[2] == 100 {
            from[..2].copy_from_slice(&target[..2]);
        }
        *self = Self {
            from,
            to: target,
            duration,
            remaining: duration,
        };
    }

    fn is_neutral(self) -> bool {
        self.remaining == 0 && self.to[2] == 100
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ColorEffect {
    channels: [i32; 3],
    duration: i32,
    phase: i32,
    /// `false` = `0x50` auto-blink (triangle wave, period `2*dur`);
    /// `true` = `0x60` auto-flash (sawtooth wave, period `dur`).
    #[serde(default)]
    sawtooth: bool,
}

impl ColorEffect {
    fn current(self) -> [i32; 3] {
        if self.duration <= 0 {
            return [0; 3];
        }
        let factor = if self.sawtooth {
            f64::from(self.duration - self.phase) / f64::from(self.duration)
        } else {
            f64::from((self.phase - self.duration).abs()) / f64::from(self.duration)
        };
        self.channels
            .map(|c| (f64::from(2 * (c - 100)) * 2.55 * factor) as i32)
    }

    fn tick(&mut self) {
        if self.duration > 0 {
            let period = if self.sawtooth {
                self.duration
            } else {
                self.duration.saturating_mul(2)
            };
            self.phase = (self.phase + 1) % period.max(1);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ColorFlash {
    channels: [i32; 3],
    duration: i32,
    remaining: i32,
}

impl ColorFlash {
    fn apply(self, color: [i32; 3]) -> [i32; 3] {
        if self.remaining <= 0 {
            return color;
        }
        let half = self.duration / 2;
        if half == 0 {
            return color;
        }
        let factor = f64::from(half - (self.remaining - half).abs()) / f64::from(half);
        std::array::from_fn(|i| {
            (f64::from(color[i]) + f64::from(self.channels[i] - 100) * 2.55 * factor) as i32
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ColorOverlay {
    channels: [i32; 3],
    duration: i32,
    remaining: i32,
}

impl ColorOverlay {
    fn current(self) -> [i32; 3] {
        if self.duration <= 0 || self.remaining <= 0 {
            return [0; 3];
        }
        self.channels.map(|channel| {
            (f64::from(channel - 100) * 2.55 * 2.0 * f64::from(self.remaining)
                / f64::from(self.duration)) as i32
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ColorTransition {
    from: [i32; 3],
    to: [i32; 3],
    duration: i32,
    remaining: i32,
}

impl Default for ColorTransition {
    fn default() -> Self {
        Self {
            from: [100; 3],
            to: [100; 3],
            duration: 0,
            remaining: 0,
        }
    }
}

impl ColorTransition {
    fn set(&mut self, channels: [i32; 3], duration: i32) {
        self.from = std::array::from_fn(|i| {
            self.to[i] - (self.to[i] - self.from[i]) * self.remaining / self.duration.max(1)
        });
        self.to = channels.map(|v| (v / 2 + 100).clamp(0, 200));
        self.duration = duration;
        self.remaining = duration;
    }

    fn current(self) -> [i32; 3] {
        std::array::from_fn(|i| {
            let channel = (self.to[i] - 100) as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32;
            (f64::from(channel) * 2.55 * 2.0) as i32
        })
    }
}

fn wrap_hue_signed(raw: i32) -> i32 {
    let mut h = raw % 360;
    if h > 180 {
        h -= 360;
    } else if h < -180 {
        h += 360;
    }
    h
}

/// Tweened `[hue_deg (-180..=180), sat_delta (-255..=255), bright_delta (-255..=255)]` HSB filter
/// shared by picture `290` `0x150`/`0x160`, map `290` `0xB2`/`0xC2`, and screen `290` `0x102`/`0x112`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct HsbTween {
    from: [i32; 3],
    to: [i32; 3],
    duration: i32,
    remaining: i32,
    /// `true` for DxLib `HueType=1` (Absolute Hue Lock / Colorize: `0xC2`, `0x112`, `0x160`),
    /// active even when `(H, S, B) == (0, 0, 0)`. `false` for `HueType=0` (Relative HSB).
    #[serde(default)]
    hue_lock: bool,
}

impl HsbTween {
    fn set_with_mode(&mut self, target: [i32; 3], duration: i32, hue_lock: bool) {
        // IDA `sub_98C0B0`: `HueType=0` (`0x150`) wraps H into `[-180, 180]`; `HueType=1` (`0x160`)
        // passes H unwrapped (`0..360` absolute hue).
        let clamped = [
            if hue_lock {
                target[0]
            } else {
                wrap_hue_signed(target[0])
            },
            target[1].clamp(-255, 255),
            target[2].clamp(-255, 255),
        ];
        self.hue_lock = hue_lock;
        let duration = duration.max(0);
        if duration == 0 {
            self.from = clamped;
            self.to = clamped;
            self.duration = 0;
            self.remaining = 0;
        } else {
            self.from = std::array::from_fn(|i| {
                self.to[i]
                    - ((i64::from(self.to[i]) - i64::from(self.from[i]))
                        * i64::from(self.remaining)
                        / i64::from(self.duration.max(1))) as i32
            });
            self.to = clamped;
            self.duration = duration;
            self.remaining = duration;
        }
    }

    fn reset(&mut self, duration: i32) {
        self.set_with_mode([0, 0, 0], duration, false);
    }

    fn current(self) -> [f32; 3] {
        if self.duration <= 0 || self.remaining <= 0 {
            return [self.to[0] as f32, self.to[1] as f32, self.to[2] as f32];
        }
        std::array::from_fn(|i| {
            self.to[i] as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32
        })
    }

    fn tick(&mut self) {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.from = self.to;
            }
        }
    }
}

/// Tweened Gaussian blur strength (`0..=16`) for map (`290` `0xD2`) and screen (`290` `0x122`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct BlurTween {
    from: i32,
    to: i32,
    duration: i32,
    remaining: i32,
}

impl BlurTween {
    fn set(&mut self, target: i32, duration: i32) {
        let clamped = target.clamp(0, 16);
        let duration = duration.max(0);
        if duration == 0 {
            self.from = clamped;
            self.to = clamped;
            self.duration = 0;
            self.remaining = 0;
        } else {
            self.from = self.to
                - ((i64::from(self.to) - i64::from(self.from)) * i64::from(self.remaining)
                    / i64::from(self.duration.max(1))) as i32;
            self.to = clamped;
            self.duration = duration;
            self.remaining = duration;
        }
    }

    fn reset_instant(&mut self) {
        self.from = 0;
        self.to = 0;
        self.duration = 0;
        self.remaining = 0;
    }

    fn current_u8(self) -> u8 {
        if self.duration <= 0 || self.remaining <= 0 {
            return self.to.clamp(0, 16) as u8;
        }
        let val = self.to as f32
            - (self.to - self.from) as f32 * self.remaining as f32 / self.duration.max(1) as f32;
        val.round().clamp(0.0, 16.0) as u8
    }

    fn tick(&mut self) {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.from = self.to;
            }
        }
    }
}

/// IDA-verified triangle swing wave (`9920F0..9921DF` / `9970A3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingState {
    pub x: i32,
    pub y: i32,
    pub count: i32,
    pub leg: i32,
    pub remaining: i32,
}

impl SwingState {
    /// Evaluates the current integer pixel swing offset `(dx, dy)` using native truncation.
    pub fn offset(self) -> (i32, i32) {
        if self.count <= 0 {
            return (0, 0);
        }
        let sign = (self.count & 1) * 2 - 1;
        let axis = |amplitude: i32| {
            let value = if self.remaining >= self.leg {
                amplitude
                    - (amplitude as f32 * (self.remaining - self.leg) as f32 / self.leg as f32)
                        as i32
            } else {
                (amplitude as f32 * self.remaining as f32 / self.leg as f32) as i32
            };
            value * sign
        };
        (axis(self.x), axis(self.y))
    }

    /// Advances the swing once per host update (`9970A3`), independently of global step.
    pub fn tick(&mut self) {
        if self.count <= 0 {
            return;
        }
        self.remaining -= 1;
        if self.remaining <= 0 {
            if self.count >= 100_000 {
                self.count = self.count.wrapping_add((!self.count & 1) * 2);
            }
            self.count = self.count.wrapping_sub(1);
            self.remaining = self.leg * 2;
        }
    }
}

/// Screen tone & flash state (`151` / `A1AF40` / `961710` / `A41185..A414E3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenToneFlash {
    pub current_tone: [i16; 3],
    pub target_tone: [i16; 3],
    pub start_tone: [i16; 3],
    pub tone_remaining: i16,
    pub tone_duration: i16,
    pub flash_rgb: [i16; 3],
    pub flash_remaining: i16,
    pub flash_duration: i16,
}

impl Default for ScreenToneFlash {
    fn default() -> Self {
        Self {
            current_tone: [0; 3],
            target_tone: [0; 3],
            start_tone: [0; 3],
            tone_remaining: -1,
            tone_duration: 1,
            flash_rgb: [0; 3],
            flash_remaining: 0,
            flash_duration: 1,
        }
    }
}

impl ScreenToneFlash {
    /// Executes WOLF opcode `151` (`[packed_rgb, duration]` or `[flags, duration, r, g, b]`).
    pub fn execute(&mut self, raw: &[i32], args: &[i32]) -> Result<(), PictureError> {
        if raw.len() != args.len() || !matches!(args.len(), 2 | 5) {
            return Err(PictureError::InvalidArgs(
                "151 requires packed RGB/duration or flags/duration/three channels".into(),
            ));
        }
        let flash = raw[0] & 0x0100_0000 != 0;
        let channels: [i32; 3] = std::array::from_fn(|i| {
            let percent = if args.len() == 2 {
                (raw[0] >> (8 * i)) & 255
            } else {
                args[i + 2]
            };
            percent.wrapping_sub(100).wrapping_mul(255) / 100 + if flash { 255 } else { 0 }
        });
        let duration = args[1].wrapping_add(1) as i16;
        if !flash && duration == 0 {
            return Err(PictureError::InvalidArgs(
                "151 tone duration wraps to zero".into(),
            ));
        }
        if flash {
            self.flash_rgb = channels.map(|n| n as i16);
            self.flash_remaining = duration;
            self.flash_duration = duration;
        } else {
            self.start_tone = self.current_tone;
            self.target_tone = channels.map(|n| n as i16);
            self.tone_remaining = duration;
            self.tone_duration = duration;
        }
        Ok(())
    }

    /// Advances screen tone and flash counters by `step`. Returns `true` if visible state changed.
    pub fn tick(&mut self, step: i32) -> bool {
        let before = self.current_tone;
        if self.tone_remaining >= 0 {
            self.current_tone = std::array::from_fn(|i| {
                (i32::from(self.target_tone[i])
                    + (i32::from(self.start_tone[i]) - i32::from(self.target_tone[i]))
                        * i32::from(self.tone_remaining)
                        / i32::from(self.tone_duration)) as i16
            });
            self.tone_remaining = if self.tone_remaining == 0 {
                -1
            } else {
                (i32::from(self.tone_remaining) - step).max(0) as i16
            };
        }
        let flashing = self.flash_remaining > 0;
        if flashing {
            self.flash_remaining = (i32::from(self.flash_remaining) - step) as i16;
        }
        before != self.current_tone || flashing
    }

    /// Returns the active [`ScreenFlash`] overlay for [`RenderScene`], if flashing.
    pub fn active_flash(&self) -> Option<ScreenFlash> {
        if self.flash_remaining <= 0 || self.flash_duration <= 0 {
            return None;
        }
        let alpha = (255 * i32::from(self.flash_remaining) / i32::from(self.flash_duration))
            .clamp(0, 255) as u8;
        if alpha == 0 {
            return None;
        }
        Some(ScreenFlash {
            rgb: self.flash_rgb.map(|c| c.clamp(0, 255) as u8),
            alpha,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "PictureEntryDeser")]
struct PictureEntry {
    source: PictureSource,
    frames: Option<FrameAnimation>,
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
    /// Optional 4-corner free-deformation source vertices (`[TL, TR, BR, BL]`).
    #[serde(default)]
    from_corners: Option<[[i32; 2]; 4]>,
    /// Optional 4-corner free-deformation target vertices (`[TL, TR, BR, BL]`).
    #[serde(default)]
    to_corners: Option<[[i32; 2]; 4]>,
    /// Rotation- & scale-aware local pixel offset (`290[pic] 0x0B0`, reset by `0x190`).
    #[serde(default = "AxisTween::zero")]
    rot_scale_offset: AxisTween,
    /// Separate additive rotation offset in tenth-degrees (`290[pic] 0x0D0`, reset by `0x190`).
    #[serde(default = "AxisTween::zero")]
    rotation_effect: AxisTween,
    /// Ordered stack of `290[pic]` conversion filters (`0x150..0x180`, `0x1A0`, reset by `0x1B0`).
    #[serde(default, skip_serializing_if = "PictureFilter::is_empty")]
    conversion_filters: PictureFilter,
    /// WOLF 3.5x picture draw priority (`290` `0x1c0`, default `0`; preserved by `0x190`, reset on Create).
    #[serde(default)]
    draw_priority: i32,
    /// Per-picture sharp/nearest-neighbor scaling flag captured from one-shot `Sys[123]`
    /// (`次表示ﾋﾟｸﾁｬ拡縮くっきり(1=YES)`) at picture creation.
    #[serde(default)]
    sharp: bool,
    /// Optional actor attachment (`290[chara] 0x341`, `(actor_id, relative_layer)`).
    #[serde(default)]
    attached_actor: Option<(i32, i32)>,
    /// When `true` (`290[chara] 0x341` `args[6] != 0`), attached picture does NOT scale with map zoom.
    #[serde(default)]
    ignore_map_zoom: bool,
    /// Current screen-space offset of `attached_actor` synced each frame before render.
    #[serde(default)]
    attached_offset: [i32; 2],
    /// `true` while `attached_actor` exists on the current map (false hides orphaned/missing actors
    /// instead of leaking pictures at `[0, 0]` across map transfers).
    #[serde(default = "default_true_bool")]
    attached_actor_present: bool,
    /// `true` once a cross-map transfer invalidated a map-event attachment (`actor_id >= 0`).
    #[serde(default)]
    attached_actor_orphaned: bool,
    /// Elapsed visible frames since picture creation.
    #[serde(default)]
    elapsed_frames: u32,
}

const fn default_true_bool() -> bool {
    true
}

/// Deserialization wire representation for [`PictureEntry`] preserving 100% backward compatibility
/// with legacy `WLFWEB01` saves storing flat `hsb_filter` / `blur_radius` / `invert` / `level`
/// (`level_filter`) fields alongside the ordered `conversion_filters` stack.
#[derive(Deserialize)]
struct PictureEntryDeser {
    source: PictureSource,
    frames: Option<FrameAnimation>,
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
    fn deleted(&self) -> bool {
        self.deleting && self.remaining <= 0
    }

    fn logical_dimensions(&self) -> [u32; 2] {
        let full = self.source.full_dimensions();
        if let Some(frames) = &self.frames {
            frames.cell_dimensions(full)
        } else {
            full
        }
    }

    fn current_corners(&self) -> Option<[[i32; 2]; 4]> {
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

    fn current(&self) -> Geometry {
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
        // while `deleting` is active, geometry stays at static `self.to` (no `from -> to`
        // motion interpolation) while opacity fades linearly `to.opacity * remaining / duration`
        // and RGB color continues interpolating `from.color -> to.color`.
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

    fn is_dynamic(&self) -> bool {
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
struct TransitionSlot {
    kind: i32,
    duration: i32,
    gate: bool,
    black_backdrop: bool,
    #[serde(default)]
    fade_in_from_black: bool,
    prepared_capture: Option<u64>,
    active: bool,
    timer: i32,
    draw_timer: i32,
    active_duration: i32,
    active_kind: i32,
    mask_path: Option<String>,
    active_mask_path: Option<String>,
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
struct QueuedCommand {
    opcode: u32,
    raw: Vec<i32>,
    args: Vec<i32>,
    text: String,
    prepared_source: Option<PictureSource>,
    text_reveal: Option<TextReveal>,
    delay: i32,
}

impl QueuedCommand {
    fn picture_id(&self) -> i32 {
        self.args[if self.opcode == 290 { 2 } else { 1 }]
    }

    fn is_delete(&self) -> bool {
        self.opcode == 150 && (self.args.first().copied().unwrap_or(0) & 0xF) == 2
    }

    fn overlaps_cancel_range(&self, first: i32, last: i32) -> bool {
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

const fn default_next_text_revision() -> u64 {
    1
}

const fn default_base_screen_scale() -> u32 {
    1
}

const fn default_true() -> bool {
    true
}

/// Pure-data WOLF picture, screen effect, and transition manager.
///
/// Tracks all picture state, delay queues, tweens, triangle swing, 9-slice specs,
/// `<GRADX/Y>` specs, screen tone/flash, screen mask operations, and transitions,
/// emitting a [`RenderScene`] draw list each frame without touching RGBA pixel buffers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PictureManager {
    width: u32,
    height: u32,
    pictures: BTreeMap<i32, PictureEntry>,
    queued: Vec<QueuedCommand>,
    screen: ScreenToneFlash,
    scene_zoom: ZoomTween,
    screen_shake: [f32; 2],
    camera_offset: [i32; 2],
    screen_mask_ops: Vec<ScreenMaskOp>,
    transition: TransitionSlot,
    next_capture_id: u64,
    #[serde(default = "default_next_text_revision")]
    next_text_revision: u64,
    #[serde(default = "default_next_text_revision")]
    next_video_generation: u64,
    pending_captures: Vec<CaptureRequest>,
    #[serde(skip)]
    pending_text_reveal: Option<TextReveal>,
    /// Currently open host video decoders tracked across ticks:
    /// `picture_id -> (path, looping, generation)`.
    #[serde(skip)]
    active_host_videos: BTreeMap<i32, (String, bool, u64)>,
    /// Map-layer HSB filter (`290` `0xB2`/`0xC2`, reset by `0xA2`).
    #[serde(default)]
    map_hsb_filter: HsbTween,
    /// Map-layer Gaussian blur filter (`290` `0xD2`, reset by `0xA2`).
    #[serde(default)]
    map_blur_filter: BlurTween,
    /// Full-screen output HSB filter (`290` `0x102`/`0x112`, reset by `0xA2`).
    #[serde(default)]
    screen_hsb_filter: HsbTween,
    /// Full-screen output Gaussian blur filter (`290` `0x122`, reset by `0xA2`).
    #[serde(default)]
    screen_blur_filter: BlurTween,
    /// WOLF base screen magnification (`Game.dat` `configuration[32]` / `configuration[21]`, `1..=3`,
    /// also mirrored into `Sys[119]`). `<SCREENSHOT>` captures at `[width * scale, height * scale]`.
    #[serde(default = "default_base_screen_scale")]
    base_screen_scale: u32,
    /// Whether `PictureSource::DynamicText` honors rotation (`true` on WOLF 3.x `is_utf8`,
    /// `false` on WOLF 2.x `Thicc Rogue.exe` `0x4907df`/`0x490888`).
    #[serde(default = "default_true")]
    allow_text_picture_rotation: bool,
    /// Whether `PictureSource::DynamicText` coordinates snap to integer pixel boundaries
    /// (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
    #[serde(default)]
    snap_text_coords: bool,
    /// One-shot `Sys[123]` (`次表示ﾋﾟｸﾁｬ拡縮くっきり(1=YES)`) flag applied to the next newly
    /// created picture (`op=150` operation 0), then cleared automatically.
    #[serde(default)]
    next_picture_sharp: bool,
    /// Whether `290[mask]` mode 9 (`0x93`) map tile masking (`dword_14AD7BC`) is enabled.
    #[serde(default)]
    map_masked: bool,
    /// Monotonic ID generator for `<XY_IMAGE>` / `<XYN_IMAGE>` dynamic RGBA textures.
    #[serde(default = "default_next_text_revision")]
    next_dynamic_image_id: u64,
    /// Staged `<XY_IMAGE>` / `<XYN_IMAGE>` bitmap consumed by the next `op=150` call.
    #[serde(skip)]
    pending_dynamic_rgba: Option<DynamicRgbaImage>,
    /// Queued runtime video playback control commands (`290[pic] 0x120/0x130/0x140`) drained by `sync_video_commands`.
    #[serde(skip)]
    pending_video_commands: Vec<VideoCommand>,
}

impl PictureManager {
    /// Creates a new manager for the given logical viewport dimensions.
    pub fn new(width: u32, height: u32) -> Result<Self, PictureError> {
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16_000_000 {
            return Err(PictureError::InvalidArgs(
                "viewport dimensions exceed supported bounds".into(),
            ));
        }
        Ok(Self {
            width,
            height,
            pictures: BTreeMap::new(),
            queued: Vec::new(),
            screen: ScreenToneFlash::default(),
            scene_zoom: ZoomTween::default(),
            screen_shake: [0.0, 0.0],
            camera_offset: [0, 0],
            screen_mask_ops: Vec::new(),
            transition: TransitionSlot::default(),
            next_capture_id: 1,
            next_text_revision: 1,
            next_video_generation: 1,
            pending_captures: Vec::new(),
            pending_text_reveal: None,
            active_host_videos: BTreeMap::new(),
            map_hsb_filter: HsbTween::default(),
            map_blur_filter: BlurTween::default(),
            screen_hsb_filter: HsbTween::default(),
            screen_blur_filter: BlurTween::default(),
            base_screen_scale: 1,
            allow_text_picture_rotation: true,
            snap_text_coords: false,
            next_picture_sharp: false,
            map_masked: false,
            next_dynamic_image_id: 1,
            pending_dynamic_rgba: None,
            pending_video_commands: Vec::new(),
        })
    }

    pub const fn viewport(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    /// Configures WOLF's base screen magnification (`1..=3`) used when sizing `<SCREENSHOT>` captures.
    pub fn set_base_screen_scale(&mut self, scale: u32) {
        self.base_screen_scale = scale.clamp(1, 3);
    }

    /// Returns the active WOLF base screen magnification (`1..=3`).
    pub const fn base_screen_scale(&self) -> u32 {
        self.base_screen_scale
    }

    /// Configures whether `DynamicText` pictures honor rotation (`true` for WOLF 3.x UTF-8,
    /// `false` for WOLF 2.x per `Thicc Rogue.exe` `0x4907df`/`0x490888` vs `GamePro.exe` `0x99baa2`).
    pub fn set_allow_text_picture_rotation(&mut self, allow: bool) {
        self.allow_text_picture_rotation = allow;
    }

    /// Returns whether `DynamicText` pictures honor rotation.
    pub const fn allow_text_picture_rotation(&self) -> bool {
        self.allow_text_picture_rotation
    }

    /// Configures whether `DynamicText` picture coordinates snap to integer pixel boundaries
    /// (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
    pub fn set_snap_text_coords(&mut self, snap: bool) {
        self.snap_text_coords = snap;
    }

    /// Returns whether `DynamicText` picture coordinates snap to integer pixel boundaries.
    pub const fn snap_text_coords(&self) -> bool {
        self.snap_text_coords
    }

    /// Sets the one-shot `Sys[123]` (`次表示ﾋﾟｸﾁｬ拡縮くっきり(1=YES)`) flag consumed by the next
    /// `op=150` picture creation.
    pub fn set_next_picture_sharp(&mut self, sharp: bool) {
        self.next_picture_sharp = sharp;
    }

    /// Returns whether the one-shot `Sys[123]` sharp scaling flag is pending for the next creation.
    pub const fn next_picture_sharp(&self) -> bool {
        self.next_picture_sharp
    }

    /// Effective draw/hit-test rotation in WOLF 0.1° units:
    /// - 9-slice windows (`PictureSource::NineSlice`) NEVER rotate in WOLF 2.x or 3.x.
    /// - `DynamicText` pictures suppress rotation in WOLF 2.x (`!allow_text_picture_rotation`),
    ///   while honoring rotation in WOLF 3.x (`is_utf8 == true`).
    #[inline]
    fn effective_rotation(&self, entry: &PictureEntry, raw_rotation: i32) -> i32 {
        match &entry.source {
            PictureSource::NineSlice(_) => 0,
            PictureSource::DynamicText { .. } if !self.allow_text_picture_rotation => 0,
            _ => raw_rotation,
        }
    }

    pub fn set_camera_offset(&mut self, offset: [i32; 2]) {
        self.camera_offset = offset;
    }

    pub const fn camera_offset(&self) -> [i32; 2] {
        self.camera_offset
    }

    /// Returns the active non-neutral [`SceneZoom`] (`290` `0x02`), if any.
    pub fn current_scene_zoom(&self) -> Option<SceneZoom> {
        if self.scene_zoom.is_neutral() {
            None
        } else {
            let z = self.scene_zoom.current();
            Some(SceneZoom {
                center: [z[0], z[1]],
                scale_percent: z[2],
            })
        }
    }

    pub fn set_screen_shake(&mut self, shake: [f32; 2]) {
        self.screen_shake = shake;
    }

    pub const fn screen_shake(&self) -> [f32; 2] {
        self.screen_shake
    }

    pub fn picture_count(&self) -> usize {
        self.pictures.values().filter(|p| !p.deleted()).count()
    }

    pub fn picture_exists(&self, id: i32) -> bool {
        self.pictures.get(&id).is_some_and(|p| !p.deleted())
    }

    pub fn picture_path(&self, id: i32) -> Option<&str> {
        self.pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())
            .map(|p| p.path.as_str())
    }

    pub fn picture_dimensions(&self, id: i32) -> Option<[u32; 2]> {
        self.pictures.get(&id).and_then(|p| {
            if p.deleted() {
                None
            } else if p.pending {
                Some([0, 0])
            } else {
                Some(p.logical_dimensions())
            }
        })
    }

    /// Returns the base screen position `[x, y]` of picture `id` (after camera offset if map-relative).
    ///
    /// Preserves position reads for pictures marked deleted (`dur == 0`) on the same tick
    /// before `PictureManager::tick()` purges them (matching native WOLF `sub_996790`/`sub_996B80`,
    /// where scripts like `やけくそ料理人と不良債権` `CE#74` erase pics then read `124 0x4000`
    /// `sel=0/1` on the same tick).
    pub fn picture_position(&self, id: i32) -> Result<Option<[i32; 2]>, PictureError> {
        let Some(entry) = self.pictures.get(&id).filter(|p| !p.pending) else {
            return Ok(None);
        };
        let mut cur = entry.current();
        if entry.attached_actor.is_some() {
            cur.x = cur.x.saturating_add(entry.attached_offset[0]);
            cur.y = cur.y.saturating_add(entry.attached_offset[1]);
        }
        if entry.map_relative && entry.attached_actor.is_none() {
            Ok(Some([
                cur.x
                    .checked_sub(self.camera_offset[0])
                    .ok_or_else(|| PictureError::Overflow("map-relative X overflow".into()))?,
                cur.y
                    .checked_sub(self.camera_offset[1])
                    .ok_or_else(|| PictureError::Overflow("map-relative Y overflow".into()))?,
            ]))
        } else {
            Ok(Some([cur.x, cur.y]))
        }
    }

    /// Computes effective `[scale_x%, scale_y%]` combining base scale tween, `0xC0` scale multiplier,
    /// and `0x70` additive scale pulse.
    fn entry_effective_scales(entry: &PictureEntry) -> [f64; 2] {
        let effect = entry.scale_effect.current();
        let interp_scale = |from: i32, to: i32| {
            if !entry.deleting && entry.duration > 0 && entry.remaining > 0 {
                f64::from(to)
                    + (f64::from(from) - f64::from(to)) * f64::from(entry.remaining)
                        / f64::from(entry.duration)
            } else {
                f64::from(to)
            }
        };
        let scale_x = interp_scale(entry.from.scale, entry.to.scale);
        let scale_y = interp_scale(entry.from.scale_y, entry.to.scale_y);
        let pulse = entry
            .scale_pulse
            .map(ScalePulse::current)
            .unwrap_or([0.0; 2]);
        [
            scale_x * f64::from(effect[0]) / 100.0 + f64::from(pulse[0]),
            scale_y * f64::from(effect[1]) / 100.0 + f64::from(pulse[1]),
        ]
    }

    /// Computes the `290[pic] 0x0B0` rotation+scale-aware local offset delta `[dx, dy]`
    /// (`dec_97E880.c` L1353..1422):
    /// `dx = (cos(theta) * ox * sx - sin(theta) * oy * sy) / 100.0`,
    /// `dy = (sin(theta) * ox * sx + cos(theta) * oy * sy) / 100.0`.
    fn rot_scale_offset_delta(
        &self,
        entry: &PictureEntry,
        eff_rot: i32,
        eff_scales: [f64; 2],
    ) -> [f64; 2] {
        let [ox, oy] = entry.rot_scale_offset.current();
        if ox == 0.0 && oy == 0.0 {
            return [0.0, 0.0];
        }
        let theta = f64::from(DrawQuad::wolf_tenths_to_radians(eff_rot));
        let (sin_t, cos_t) = theta.sin_cos();
        let sx = eff_scales[0];
        let sy = eff_scales[1];
        [
            (cos_t * f64::from(ox) * sx - sin_t * f64::from(oy) * sy) / 100.0,
            (sin_t * f64::from(ox) * sx + cos_t * f64::from(oy) * sy) / 100.0,
        ]
    }

    /// Returns the effective screen position including swing, screen offset, and `0x0B0` local offset.
    pub fn picture_effect_position(&self, id: i32) -> Result<Option<[i32; 2]>, PictureError> {
        let Some(mut pos) = self.picture_position(id)? else {
            return Ok(None);
        };
        let entry = &self.pictures[&id];
        let swing = entry.swing.map(SwingState::offset).unwrap_or((0, 0));
        let offset = entry.offset_effect.current();
        let cur_rot = entry
            .current()
            .rotation
            .wrapping_add(entry.rotation_effect.current()[0] as i32);
        let eff_rot = self.effective_rotation(entry, cur_rot);
        let eff_scales = Self::entry_effective_scales(entry);
        let rso = self.rot_scale_offset_delta(entry, eff_rot, eff_scales);
        pos[0] = (f64::from(pos[0]) + f64::from(swing.0) + f64::from(offset[0]) + rso[0]) as i32;
        pos[1] = (f64::from(pos[1]) + f64::from(swing.1) + f64::from(offset[1]) + rso[1]) as i32;
        Ok(Some(pos))
    }

    /// Returns `1` if picture `id`'s text reveal is finished, `0` while still revealing,
    /// or `-1` if the picture is absent, pending, or not a text picture (`993B90` selector 10).
    pub fn picture_text_finished(&self, id: i32) -> i32 {
        self.pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())
            .and_then(|p| p.text_reveal.as_ref())
            .map_or(-1, |text| i32::from(text.finished()))
    }

    /// Returns the current interpolated opacity (`0..=255`) of picture `id`, if active.
    pub fn picture_opacity(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let cur = entry.current();
        Some((cur.opacity as f32 + entry.opacity_effect.current()[0]).clamp(0.0, 255.0) as i32)
    }

    /// Returns the current interpolated `[scale_x, scale_y]` percentages of picture `id`, if active.
    pub fn picture_scale(&self, id: i32) -> Option<[i32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let cur = entry.current();
        Some([cur.scale, cur.scale_y])
    }

    /// Returns the current interpolated rotation (tenth-degrees, including `290 0x0D0` additive
    /// rotation offset) of picture `id`, if active.
    pub fn picture_rotation(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(
            entry
                .current()
                .rotation
                .wrapping_add(entry.rotation_effect.current()[0] as i32),
        )
    }

    /// Returns the current 1-based sprite sheet cell index of picture `id` (`1` if undivided).
    pub fn picture_pattern_cell(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(
            entry
                .frames
                .as_ref()
                .map_or(1, FrameAnimation::active_cell_one_based),
        )
    }

    /// Returns the current interpolated screen-space `[x, y]` of free-deform corner `corner_index`
    /// in WOLF wire order (`0 = TL` for `124 0x4000` selectors `13/14`, `1 = TR` for `15/16`,
    /// `2 = BL` for `17/18`, `3 = BR` for `19/20`, subtracting `camera_offset` when `map_relative`,
    /// verified against `GamePro.exe` `0x46b63f..0x46b678` & `0x46c8a0..0x46cc03`).
    ///
    /// Returns `None` if picture `id` is absent, pending, deleted, not free-deform, or
    /// `corner_index >= 4`.
    pub fn picture_free_corner(&self, id: i32, corner_index: usize) -> Option<[i32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let corners = entry.current_corners()?;
        // `current_corners()` stores clockwise `[TL, TR, BR, BL]`; map WOLF wire index `[TL, TR, BL, BR]`.
        let cw_idx = match corner_index {
            0 => 0,
            1 => 1,
            2 => 3,
            3 => 2,
            _ => return None,
        };
        let mut pt = corners[cw_idx];
        if entry.map_relative {
            pt[0] = pt[0].saturating_sub(self.camera_offset[0]);
            pt[1] = pt[1].saturating_sub(self.camera_offset[1]);
        }
        Some(pt)
    }

    /// Returns the current interpolated RGB color tone `[R, G, B]` in WOLF `0..=200` scale
    /// (`100` = neutral, `0` = `-255`, `200` = `+255`) for `124 0x4000` selectors `27/28/29`
    /// (`GamePro.exe` `0x9845c4..0x98471f`).
    pub fn picture_color_rgb(&self, id: i32) -> Option<[i32; 3]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let cur = entry.current();
        Some(
            cur.color
                .map(|c| (f64::from(c as f32 / 2.55_f32) + 0.5 + 100.0).clamp(0.0, 200.0) as i32),
        )
    }

    /// Returns picture `id`'s draw priority (`290` `0x1c0`) for `124 0x4000` selector `23`
    /// (`GamePro.exe` `0x9844b1`).
    pub fn picture_draw_priority(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.draw_priority)
    }

    /// Returns picture `id`'s `[div_x, div_y]` sprite-sheet divisions (`[1, 1]` if undivided)
    /// for `124 0x4000` selectors `25/26` (`GamePro.exe` `0x984590..0x9845aa`).
    pub fn picture_divisions(&self, id: i32) -> Option<[i32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(
            entry
                .frames
                .as_ref()
                .map_or([1, 1], |f| [f.columns.max(1), f.rows.max(1)]),
        )
    }

    /// Returns whether picture `id` is map-relative (`124 0x4000` selector `31`, `GamePro.exe` `0x98475b`).
    pub fn picture_map_relative(&self, id: i32) -> Option<bool> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.map_relative)
    }

    /// Returns picture `id`'s remaining move/fade frames (`124 0x4000` selector `32`, `GamePro.exe` `0x984776`).
    pub fn picture_remaining_frames(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.remaining)
    }

    /// Returns whether picture `id` was created with `Sys[123]` sharp scaling enabled.
    pub fn picture_sharp(&self, id: i32) -> Option<bool> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.sharp)
    }

    /// Returns movie playback position in milliseconds for `124 0x4000` selector `21`
    /// (`0` for non-video pictures; IDA `kalwud_372` `sub_97AC90`).
    pub fn picture_movie_position_ms(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        match &entry.source {
            PictureSource::Video { position_ms, .. } => Some(*position_ms),
            _ => Some(0),
        }
    }

    /// Returns movie total duration in milliseconds for `124 0x4000` selector `22`
    /// (`0` for non-video pictures; IDA `kalwud_372` `sub_97AC90`).
    pub fn picture_movie_duration_ms(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        match &entry.source {
            PictureSource::Video { .. } => Some(0),
            _ => Some(0),
        }
    }

    /// Returns native WOLF `10*horiz + vert` anchor code for `124 0x4000` selector `24`
    /// (`sub_97AC90` `0x97CEC9`: `0=>0 [TL], 1=>11 [Center], 2=>2 [BL], 3=>20 [TR], 4=>22 [BR], 5=>10 [TC], 6=>12 [BC]`).
    pub fn picture_anchor_code(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let code = match entry.anchor {
            0 => 0,
            1 => 11,
            2 => 2,
            3 => 20,
            4 => 22,
            5 => 10,
            6 => 12,
            _ => 0,
        };
        Some(code)
    }

    /// Returns elapsed visible frames for `124 0x4000` selector `33`.
    pub fn picture_elapsed_frames(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.elapsed_frames.min(i32::MAX as u32) as i32)
    }

    /// Returns the stored source filename or text of active picture `id` for
    /// `op=122 0x40200 <<GET_FILENAME_FROM_PICTURE>>` (`sub_A14BB0` L1967).
    pub fn picture_filename_for_query(&self, id: i32) -> Option<&str> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.path.as_str())
    }

    /// Returns `true` iff `id` exists, is not pending delayed creation, and is not deleted.
    pub fn picture_exists_active(&self, id: i32) -> bool {
        self.pictures
            .get(&id)
            .is_some_and(|p| !p.pending && !p.deleted())
    }

    /// Returns the native blend mode (`0..=3`) of active picture `id` (`124 0x4000 sel 30`).
    pub fn picture_blend_mode(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.blend.to_wolf_code() as i32)
    }

    /// Returns the total move/transition duration frames of active picture `id` (`124 0x4000 sel 32`).
    pub fn picture_move_duration(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.duration)
    }

    /// Returns minimum remaining delay frames (`>= 1`) queued on active picture `id` (`124 0x4000 sel 34`), or `-1`.
    pub fn picture_min_delay_frames(&self, id: i32) -> i32 {
        if !self.picture_exists_active(id) {
            return -1;
        }
        self.queued
            .iter()
            .filter(|q| q.delay >= 1 && q.overlaps_cancel_range(id, id))
            .map(|q| q.delay)
            .min()
            .unwrap_or(-1)
    }

    /// Returns maximum remaining delay frames (`>= 1`) queued on active picture `id` (`124 0x4000 sel 35`), or `-1`.
    pub fn picture_max_delay_frames(&self, id: i32) -> i32 {
        if !self.picture_exists_active(id) {
            return -1;
        }
        self.queued
            .iter()
            .filter(|q| q.delay >= 1 && q.overlaps_cancel_range(id, id))
            .map(|q| q.delay)
            .max()
            .unwrap_or(-1)
    }

    /// Returns largest existing picture ID strictly `< id`, or `id` if none (`124 0x4000 sel 36`).
    pub fn prev_picture_id(&self, id: i32) -> i32 {
        self.pictures
            .range(..id)
            .next_back()
            .map_or(id, |(&k, _)| k)
    }

    /// Returns smallest existing picture ID strictly `> id`, or `id` if none (`124 0x4000 sel 37`).
    pub fn next_picture_id(&self, id: i32) -> i32 {
        use std::ops::Bound;
        self.pictures
            .range((Bound::Excluded(id), Bound::Unbounded))
            .next()
            .map_or(id, |(&k, _)| k)
    }

    /// Returns frontmost (`by_priority == true`, sel 156) or highest-ID (`false`, sel 157)
    /// active picture ID containing logical screen point `(x, y)`, or `-2_000_000_000` if none
    /// (IDA `sub_98FD80`).
    pub fn frontmost_picture_at(&self, x: f32, y: f32, by_priority: bool) -> i32 {
        let mut best: Option<(i32, i32)> = None;
        for (&id, entry) in &self.pictures {
            if entry.pending || entry.deleted() {
                continue;
            }
            if !self.picture_contains_point(id, [x, y]) {
                continue;
            }
            if by_priority {
                let key = (entry.draw_priority, id);
                if best.is_none_or(|b| key >= b) {
                    best = Some(key);
                }
            } else {
                best = Some((0, id));
            }
        }
        best.map_or(-2_000_000_000, |(_, id)| id)
    }

    /// Returns whether `290[mask]` mode 9 map tile masking is enabled (`dword_14AD7BC`).
    pub fn map_masked(&self) -> bool {
        self.map_masked
    }

    /// Stages a pre-built `<XY_IMAGE>` / `<XYN_IMAGE>` RGBA bitmap for the next `op=150` call.
    pub fn set_pending_dynamic_rgba(&mut self, image: Option<DynamicRgbaImage>) {
        self.pending_dynamic_rgba = image;
    }

    /// Extended `op=290[chara] 0x341` attach/detach honoring `ignore_map_zoom` (`args[6] != 0`,
    /// IDA `kalwud_372` `loc_A13B91 -> sub_9EA6E0 / sub_9D75B0 / sub_98D4C0`):
    /// - `layer_mode == -100`: detach all pictures currently attached to `actor_id`
    /// - `layer_mode == -99`: detach `pic_id` from any actor
    /// - `layer_mode in -1..=2`: attach `pic_id` to `actor_id` at relative depth `layer_mode`
    ///   (`-1` = ground/shadow Y ignoring jump & height offset)
    pub fn execute_actor_picture_attach_ext(
        &mut self,
        actor_id: i32,
        pic_id: i32,
        layer_mode: i32,
        ignore_map_zoom: bool,
    ) {
        match layer_mode {
            -100 => {
                for entry in self.pictures.values_mut() {
                    if entry.attached_actor.is_some_and(|(aid, _)| aid == actor_id) {
                        entry.attached_actor = None;
                        entry.attached_offset = [0, 0];
                        entry.ignore_map_zoom = false;
                    }
                }
            }
            -99 => {
                if let Some(entry) = self.pictures.get_mut(&pic_id) {
                    entry.attached_actor = None;
                    entry.attached_offset = [0, 0];
                    entry.ignore_map_zoom = false;
                }
            }
            -1..=2 => {
                if let Some(entry) = self.pictures.get_mut(&pic_id) {
                    entry.attached_actor = Some((actor_id, layer_mode));
                    entry.ignore_map_zoom = ignore_map_zoom;
                    entry.attached_actor_present = true;
                    entry.attached_actor_orphaned = false;
                }
            }
            _ => {}
        }
    }

    /// Marks pictures attached to map events (`actor_id >= 0`) as orphaned after a cross-map
    /// transfer so old-map icons never re-bind to unrelated event IDs or leak at `[0, 0]`.
    pub fn mark_map_event_attachments_orphaned(&mut self) {
        for entry in self.pictures.values_mut() {
            if let Some((actor_id, _)) = entry.attached_actor
                && actor_id >= 0
            {
                entry.attached_actor_orphaned = true;
                entry.attached_actor_present = false;
            }
        }
    }

    /// Attaches or detaches pictures to/from a map actor (`op=290[chara] 0x341`, default `ignore_map_zoom = false`).
    pub fn execute_actor_picture_attach(&mut self, actor_id: i32, pic_id: i32, layer_mode: i32) {
        self.execute_actor_picture_attach_ext(actor_id, pic_id, layer_mode, false);
    }

    /// Synchronizes screen-space positions of actor-attached pictures (`290[chara] 0x341`),
    /// passing `ground_only = (layer_mode == -1)` so ground-layer attachments (`sub_9D6FA0`)
    /// exclude actor jump & height offset.
    pub fn sync_attached_actor_positions_ext<F>(&mut self, mut actor_screen_pos: F)
    where
        F: FnMut(i32, bool) -> Option<[i32; 2]>,
    {
        for entry in self.pictures.values_mut() {
            if let Some((actor_id, layer_mode)) = entry.attached_actor {
                if entry.attached_actor_orphaned {
                    entry.attached_actor_present = false;
                } else if let Some(pos) = actor_screen_pos(actor_id, layer_mode == -1) {
                    entry.attached_offset = pos;
                    entry.attached_actor_present = true;
                } else {
                    entry.attached_actor_present = false;
                }
            }
        }
    }

    /// Synchronizes screen-space positions of any actor-attached pictures (`290[chara] 0x341`).
    pub fn sync_attached_actor_positions<F>(&mut self, mut actor_screen_pos: F)
    where
        F: FnMut(i32) -> Option<[i32; 2]>,
    {
        self.sync_attached_actor_positions_ext(|actor_id, _ground_only| actor_screen_pos(actor_id));
    }

    /// Returns `true` if screen-space pointer `point` (`[x, y]`) lies inside active picture `id`'s
    /// current screen bounds (`124 0x4000` selector `8`, matching WOLF mouse-on-picture hit testing).
    ///
    /// Evaluates active non-pending, non-deleted pictures (including `opacity == 0` transparent
    /// UI hitboxes), accounting for anchor, scale/pulse/zoom, swing/offset, map-relative camera
    /// offset, free-corner quads, and rotation.
    pub fn picture_contains_point(&self, id: i32, point: [f32; 2]) -> bool {
        let Some(entry) = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())
        else {
            return false;
        };
        let px = f64::from(point[0]);
        let py = f64::from(point[1]);
        if !px.is_finite() || !py.is_finite() {
            return false;
        }
        let mut current = entry.current();
        current.rotation = current
            .rotation
            .wrapping_add(entry.rotation_effect.current()[0] as i32);
        if entry.map_relative {
            let (Some(cx), Some(cy)) = (
                current.x.checked_sub(self.camera_offset[0]),
                current.y.checked_sub(self.camera_offset[1]),
            ) else {
                return false;
            };
            current.x = cx;
            current.y = cy;
        }
        let attached_zoom = if entry.attached_actor.is_some() {
            if let Some(z) = self.current_scene_zoom() {
                let mz = f64::from(z.scale_percent) / 100.0;
                let zcx = f64::from(z.center[0]);
                let zcy = f64::from(z.center[1]);
                if !entry.ignore_map_zoom {
                    current.x = (zcx
                        + (f64::from(current.x.saturating_add(entry.attached_offset[0])) - zcx)
                            * mz) as i32;
                    current.y = (zcy
                        + (f64::from(current.y.saturating_add(entry.attached_offset[1])) - zcy)
                            * mz) as i32;
                    mz
                } else {
                    let ax = (zcx + (f64::from(entry.attached_offset[0]) - zcx) * mz) as i32;
                    let ay = (zcy + (f64::from(entry.attached_offset[1]) - zcy) * mz) as i32;
                    current.x = current.x.saturating_add(ax);
                    current.y = current.y.saturating_add(ay);
                    1.0
                }
            } else {
                current.x = current.x.saturating_add(entry.attached_offset[0]);
                current.y = current.y.saturating_add(entry.attached_offset[1]);
                1.0
            }
        } else {
            1.0
        };
        let (sx, sy) = entry.swing.map(SwingState::offset).unwrap_or((0, 0));
        let offset = entry.offset_effect.current();
        let zoom = entry.zoom.current();
        let factor = f64::from(zoom[2]) / 100.0;
        let effective_rot = self.effective_rotation(entry, current.rotation);
        let eff_scales = Self::entry_effective_scales(entry);
        let rso = self.rot_scale_offset_delta(
            entry,
            effective_rot,
            [eff_scales[0] * attached_zoom, eff_scales[1] * attached_zoom],
        );

        if let Some(mut corners) = entry.current_corners() {
            if entry.map_relative {
                for pt in &mut corners {
                    pt[0] = pt[0].saturating_sub(self.camera_offset[0]);
                    pt[1] = pt[1].saturating_sub(self.camera_offset[1]);
                }
            }
            let attached_zoom_opt = if entry.attached_actor.is_some() {
                self.current_scene_zoom()
            } else {
                None
            };
            let pts: [[f64; 2]; 4] = corners.map(|[cx, cy]| {
                let (mut bx, mut by) = (f64::from(cx), f64::from(cy));
                if entry.attached_actor.is_some() {
                    if let Some(z) = attached_zoom_opt {
                        let mz = f64::from(z.scale_percent) / 100.0;
                        let zcx = f64::from(z.center[0]);
                        let zcy = f64::from(z.center[1]);
                        if !entry.ignore_map_zoom {
                            bx = zcx + (bx + f64::from(entry.attached_offset[0]) - zcx) * mz;
                            by = zcy + (by + f64::from(entry.attached_offset[1]) - zcy) * mz;
                        } else {
                            let ax = zcx + (f64::from(entry.attached_offset[0]) - zcx) * mz;
                            let ay = zcy + (f64::from(entry.attached_offset[1]) - zcy) * mz;
                            bx += ax;
                            by += ay;
                        }
                    } else {
                        bx += f64::from(entry.attached_offset[0]);
                        by += f64::from(entry.attached_offset[1]);
                    }
                }
                let zx = f64::from(zoom[0]) + (bx - f64::from(zoom[0])) * factor;
                let zy = f64::from(zoom[1]) + (by - f64::from(zoom[1])) * factor;
                [
                    zx + f64::from(sx) + f64::from(offset[0]) + rso[0],
                    zy + f64::from(sy) + f64::from(offset[1]) + rso[1],
                ]
            });
            let min_x = pts.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
            let max_x = pts.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max);
            let min_y = pts.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
            let max_y = pts.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
            return px >= min_x && px < max_x && py >= min_y && py < max_y;
        }

        let [w, h] = entry.logical_dimensions();
        if w == 0 || h == 0 {
            return false;
        }
        let size_x = (f64::from(w) * eff_scales[0] / 100.0 * factor * attached_zoom).abs();
        let size_y = (f64::from(h) * eff_scales[1] / 100.0 * factor * attached_zoom).abs();
        if size_x < 0.0001 || size_y < 0.0001 {
            return false;
        }
        let pos_x = f64::from(zoom[0])
            + (f64::from(current.x) - f64::from(zoom[0])) * factor
            + f64::from(sx)
            + f64::from(offset[0])
            + rso[0];
        let pos_y = f64::from(zoom[1])
            + (f64::from(current.y) - f64::from(zoom[1])) * factor
            + f64::from(sy)
            + f64::from(offset[1])
            + rso[1];
        let (ax, ay) = anchor_offset(
            entry.anchor,
            size_x.round().max(1.0) as u32,
            size_y.round().max(1.0) as u32,
        );
        let left = pos_x - f64::from(ax);
        let top = pos_y - f64::from(ay);
        if effective_rot == 0 {
            px >= left && px < left + size_x && py >= top && py < top + size_y
        } else {
            let cx = left + size_x * 0.5;
            let cy = top + size_y * 0.5;
            let angle = -f64::from(DrawQuad::wolf_tenths_to_radians(effective_rot));
            let (sin_a, cos_a) = angle.sin_cos();
            let dx = px - cx;
            let dy = py - cy;
            let lx = dx * cos_a - dy * sin_a;
            let ly = dx * sin_a + dy * cos_a;
            lx.abs() <= size_x * 0.5 && ly.abs() <= size_y * 0.5
        }
    }

    /// Returns the remaining interpolation frames of picture `id`, if active.
    pub fn picture_remaining_ticks(&self, id: i32) -> Option<i32> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        Some(entry.remaining)
    }

    /// Returns the currently scaled logical `[width, height]` of picture `id`, if active.
    pub fn picture_scaled_dimensions(&self, id: i32) -> Option<[u32; 2]> {
        let entry = self
            .pictures
            .get(&id)
            .filter(|p| !p.pending && !p.deleted())?;
        let [w, h] = entry.logical_dimensions();
        let cur = entry.current();
        let sx = (f64::from(w) * f64::from(cur.scale.unsigned_abs()) / 100.0).round() as u32;
        let sy = (f64::from(h) * f64::from(cur.scale_y.unsigned_abs()) / 100.0).round() as u32;
        Some([sx, sy])
    }

    /// Updates 4-corner free-transform vertices `[TL, TR, BR, BL]` on an existing picture `id`.
    pub fn set_picture_free_corners(
        &mut self,
        id: i32,
        corners: [[i32; 2]; 4],
        duration: i32,
    ) -> Result<(), PictureError> {
        validate_duration(duration)?;
        let entry = self
            .pictures
            .get_mut(&id)
            .ok_or_else(|| PictureError::InvalidArgs(format!("absent picture {id}")))?;
        let from = entry.current_corners().unwrap_or(corners);
        entry.from_corners = Some(from);
        entry.to_corners = Some(corners);
        entry.duration = duration;
        entry.remaining = duration;
        Ok(())
    }

    pub const fn transition_active(&self) -> bool {
        self.transition.active
    }

    /// Returns `true` when an active or `161`-prepared screen transition blocks player keyboard
    /// movement and map triggers (`GamePro.exe` `0x4a2dd0`: `0x11a93f0 != 0 || 0x11a93f6 != 0`).
    pub const fn transition_blocks_player_control(&self) -> bool {
        self.transition.active || self.transition.prepared_capture.is_some()
    }

    /// Returns `true` when an active transition blocks VM execution.
    pub const fn vm_blocked(&self) -> bool {
        self.transition.active
            && (self.transition.gate
                || self.transition.black_backdrop
                || self.transition.fade_in_from_black)
    }

    /// Drains any pending framebuffer capture requests (`<SCREENSHOT>` / `161` / `162`).
    pub fn take_pending_captures(&mut self) -> Vec<CaptureRequest> {
        std::mem::take(&mut self.pending_captures)
    }

    /// Increments the video frame index of a video picture without resetting its tweens.
    pub fn advance_video_frame(&mut self, id: i32, frame_index: u64) -> Result<(), PictureError> {
        let entry = self
            .pictures
            .get_mut(&id)
            .ok_or_else(|| PictureError::InvalidArgs(format!("absent picture {id}")))?;
        match &mut entry.source {
            PictureSource::Video {
                frame_index: slot, ..
            } => {
                *slot = frame_index;
                Ok(())
            }
            _ => Err(PictureError::InvalidArgs(format!(
                "picture {id} is not a video picture"
            ))),
        }
    }

    /// Updates a video picture's pixel dimensions (when non-zero) and advances its frame counter.
    ///
    /// Returns `Some(new_frame_index)` if `id` is currently a video picture, or `None` if the
    /// slot was closed or overwritten before the frame arrived.
    pub fn update_video_frame(&mut self, id: i32, size: [u32; 2]) -> Option<u64> {
        let entry = self.pictures.get_mut(&id)?;
        match &mut entry.source {
            PictureSource::Video {
                frame_index,
                size: cur_size,
                ..
            } => {
                if size[0] > 0 && size[1] > 0 {
                    *cur_size = size;
                }
                *frame_index = frame_index.saturating_add(1);
                Some(*frame_index)
            }
            _ => None,
        }
    }

    /// Synchronizes visible video pictures against the host decoder set, returning deterministic
    /// [`VideoCommand::Close`] and [`VideoCommand::Open`] deltas for the current frame.
    pub fn sync_video_commands(&mut self) -> Vec<VideoCommand> {
        let mut desired: BTreeMap<i32, (String, bool, u64)> = BTreeMap::new();
        for (&id, entry) in &self.pictures {
            if entry.pending || entry.deleted() {
                continue;
            }
            if let PictureSource::Video {
                path,
                looping,
                generation,
                ..
            } = &entry.source
            {
                desired.insert(id, (path.clone(), *looping, *generation));
            }
        }

        let mut cmds = Vec::new();
        let to_close: Vec<i32> = self
            .active_host_videos
            .iter()
            .filter_map(|(&id, active)| {
                if desired.get(&id) != Some(active) {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in to_close {
            self.active_host_videos.remove(&id);
            cmds.push(VideoCommand::Close { picture_id: id });
        }

        let mut newly_opened = std::collections::BTreeSet::new();
        for (id, spec) in desired {
            if let std::collections::btree_map::Entry::Vacant(e) = self.active_host_videos.entry(id)
            {
                cmds.push(VideoCommand::Open {
                    picture_id: id,
                    path: spec.0.clone(),
                    looping: spec.1,
                });
                e.insert(spec);
                newly_opened.insert(id);
                // Re-apply non-default playback controls on newly opened/restored videos.
                if let Some(entry) = self.pictures.get_mut(&id)
                    && let PictureSource::Video {
                        speed_pct,
                        paused,
                        volume_pct,
                        position_ms,
                        seek_dirty,
                        ..
                    } = &mut entry.source
                {
                    if *speed_pct > 0 && *speed_pct != 100 {
                        cmds.push(VideoCommand::SetSpeed {
                            picture_id: id,
                            speed_pct: *speed_pct,
                        });
                    }
                    if *paused {
                        cmds.push(VideoCommand::SetPaused {
                            picture_id: id,
                            paused: true,
                        });
                    }
                    if *volume_pct != 100 {
                        cmds.push(VideoCommand::SetVolume {
                            picture_id: id,
                            volume_pct: *volume_pct,
                        });
                    }
                    if *seek_dirty {
                        cmds.push(VideoCommand::SeekMs {
                            picture_id: id,
                            time_ms: (*position_ms).max(0) as u64,
                        });
                        *seek_dirty = false;
                    }
                }
            }
        }
        for cmd in self.pending_video_commands.drain(..) {
            let pid = match &cmd {
                VideoCommand::Open { picture_id, .. }
                | VideoCommand::Seek { picture_id, .. }
                | VideoCommand::SeekMs { picture_id, .. }
                | VideoCommand::SetPaused { picture_id, .. }
                | VideoCommand::SetSpeed { picture_id, .. }
                | VideoCommand::SetVolume { picture_id, .. }
                | VideoCommand::Close { picture_id } => *picture_id,
            };
            if self.active_host_videos.contains_key(&pid) && !newly_opened.contains(&pid) {
                cmds.push(cmd);
            }
        }
        cmds
    }

    /// Emits [`VideoCommand::Close`] for every currently open host video decoder and clears the
    /// active set (used on `ReturnToTitle` and `Exit`).
    pub fn close_all_videos(&mut self) -> Vec<VideoCommand> {
        self.pending_video_commands.clear();
        let ids: Vec<i32> = self.active_host_videos.keys().copied().collect();
        self.active_host_videos.clear();
        ids.into_iter()
            .map(|picture_id| VideoCommand::Close { picture_id })
            .collect()
    }

    fn allocate_video_generation(&mut self) -> u64 {
        let generation = self.next_video_generation.max(1);
        self.next_video_generation = generation.saturating_add(1);
        generation
    }

    fn allocate_dynamic_image_id(&mut self) -> u64 {
        let id = self.next_dynamic_image_id.max(1);
        self.next_dynamic_image_id = id.saturating_add(1);
        id
    }

    fn allocate_capture(&mut self) -> u64 {
        let id = self.next_capture_id;
        self.next_capture_id = self.next_capture_id.saturating_add(1);
        self.pending_captures.push(CaptureRequest {
            capture_id: id,
            viewport: [self.width, self.height],
        });
        id
    }

    fn allocate_text_revision(&mut self) -> u64 {
        let rev = self.next_text_revision.max(1);
        self.next_text_revision = rev.saturating_add(1);
        rev
    }

    /// Ensures text texture revisions and video decoder generations stay strictly monotonic across
    /// save-slot restores so downstream GPU texture caches never serve stale entries and open
    /// host video decoders are cleanly closed/reopened.
    pub fn ensure_monotonic_revisions(&mut self, previous: &Self) {
        self.next_text_revision = self
            .next_text_revision
            .max(previous.next_text_revision)
            .max(1);
        if previous.next_text_revision > 1 {
            let mut next = self.next_text_revision;
            for entry in self.pictures.values_mut() {
                if let PictureSource::DynamicText { revision, .. } = &mut entry.source {
                    *revision = next;
                    next = next.saturating_add(1);
                }
            }
            self.next_text_revision = next;
        }

        self.next_video_generation = self
            .next_video_generation
            .max(previous.next_video_generation)
            .max(1);
        let mut next_gen = self.next_video_generation;
        for entry in self.pictures.values_mut() {
            if let PictureSource::Video {
                frame_index,
                generation,
                ..
            } = &mut entry.source
            {
                *frame_index = 0;
                *generation = next_gen;
                next_gen = next_gen.saturating_add(1);
            }
        }
        self.next_video_generation = next_gen;
        self.active_host_videos = previous.active_host_videos.clone();

        self.next_dynamic_image_id = self
            .next_dynamic_image_id
            .max(previous.next_dynamic_image_id)
            .max(1);
        if previous.next_dynamic_image_id > 1 {
            let mut next_dyn = self.next_dynamic_image_id;
            for entry in self.pictures.values_mut() {
                if let PictureSource::DynamicRgba { image_id, .. } = &mut entry.source {
                    *image_id = next_dyn;
                    next_dyn = next_dyn.saturating_add(1);
                }
            }
            self.next_dynamic_image_id = next_dyn;
        }
    }

    /// Starts a map transfer transition (`A18560` high nibble `1` = crossfade/mask, `2` = 2-phase black fade).
    ///
    /// Returns `Ok(true)` if no transition was requested (`mode != 1 && mode != 2`) or if the
    /// transition started cleanly; returns `Ok(false)` if another transition is already active
    /// (caller should yield and retry `130` on the next tick).
    pub fn map_transition(&mut self, flags: i32) -> Result<bool, PictureError> {
        let mode = (flags >> 4) & 0xf;
        if !matches!(mode, 1 | 2) {
            return Ok(true);
        }
        if self.transition.active {
            return Ok(false);
        }
        if self.transition.prepared_capture.is_none() {
            let capture_id = self.allocate_capture();
            self.transition.prepared_capture = Some(capture_id);
        }
        self.transition.active = true;
        self.transition.timer = self.transition.duration;
        self.transition.draw_timer = self.transition.duration;
        self.transition.active_duration = self.transition.duration;
        self.transition.active_kind = self.transition.kind;
        self.transition.active_mask_path = self.transition.mask_path.clone();
        self.transition.black_backdrop = mode == 2;
        self.transition.fade_in_from_black = false;
        Ok(true)
    }

    /// Executes a progressive text picture creation (`150` content mode 2) with pre-laid-out [`TextReveal`].
    pub fn execute_text(
        &mut self,
        raw_args: &[i32],
        resolved_args: &[i32],
        source_text: &str,
        reveal: TextReveal,
    ) -> Result<MediaOutcome, PictureError> {
        if !reveal.valid() {
            return Err(PictureError::InvalidState(
                "invalid text reveal state".into(),
            ));
        }
        let dims = [reveal.width, reveal.height];
        self.pending_text_reveal = Some(reveal);
        let outcome = self.execute(150, raw_args, resolved_args, source_text, |_| Ok(dims));
        self.pending_text_reveal = None;
        outcome
    }

    /// Executes a WOLF picture/screen/transition command (`150`, `151`, `160`, `161`, `162`, `290`).
    ///
    /// `image_dimensions` resolves `[width, height]` of external image resources without
    /// requiring `wolf-core` to load full RGBA pixel buffers.
    pub fn execute(
        &mut self,
        opcode: u32,
        raw_args: &[i32],
        resolved_args: &[i32],
        text: &str,
        mut image_dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        if raw_args.len() != resolved_args.len() {
            return Err(PictureError::InvalidArgs(
                "raw/resolved argument length mismatch".into(),
            ));
        }
        match opcode {
            151 => {
                self.screen.execute(raw_args, resolved_args)?;
                Ok(MediaOutcome::Applied)
            }
            150 => {
                let res =
                    self.execute_picture(raw_args, resolved_args, text, &mut image_dimensions);
                self.pending_dynamic_rgba = None;
                res
            }
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 1) => {
                // Character Effect (`0x11`, `0x51`, `0x61`, `0x321`, `0x331`, ...):
                // applied onto `MapScene` by the VM; standalone `PictureManager` accepts cleanly.
                Ok(MediaOutcome::Applied)
            }
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 3) => {
                self.execute_screen_mask(raw_args, resolved_args, text)
            }
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 2)
                && (7..=8).contains(&resolved_args.len()) =>
            {
                let dur = resolved_args[1].max(0);
                validate_duration(dur)?;
                match raw_args[0] {
                    0x02 => {
                        // IDA `Drago Noka` `Game.exe` `0x4537a0` (`MapScene::SetZoom`): target zoom
                        // is stored directly without rewriting `<= 0` to `100`, allowing `100% -> 0%`
                        // map shrink transitions (`CE#405[280]`) and `0% -> 100%` grow transitions
                        // (`CE#405[422..423]`). Same-tick `[2, 0, ..., 0]` + `[2, 0, ..., 100]`
                        // resets (`CE#89[293..294]`) settle cleanly at neutral 100%.
                        let zoom_pct = resolved_args[6].max(0);
                        self.scene_zoom
                            .set([resolved_args[4], resolved_args[5], zoom_pct], dur);
                    }
                    0xA2 => {
                        // GamePro 0x4be114: instant reset of ALL map + screen HSB & blur filters (ignores args[1]).
                        self.map_hsb_filter.reset(0);
                        self.screen_hsb_filter.reset(0);
                        self.map_blur_filter.reset_instant();
                        self.screen_blur_filter.reset_instant();
                    }
                    0xB2 => {
                        // Map-only (phase 1, pre-UI) HSB HueType=0 (Relative)
                        self.map_hsb_filter.set_with_mode(
                            [resolved_args[4], resolved_args[5], resolved_args[6]],
                            dur,
                            false,
                        );
                    }
                    0xC2 => {
                        // Map-only (phase 1, pre-UI) HSB HueType=1 (Absolute Hue Lock / Colorize)
                        self.map_hsb_filter.set_with_mode(
                            [resolved_args[4], resolved_args[5], resolved_args[6]],
                            dur,
                            true,
                        );
                    }
                    0xD2 => {
                        // Map-only (phase 1, pre-UI) Gaussian Blur (`strength` 0..=16)
                        self.map_blur_filter.set(resolved_args[4], dur);
                    }
                    0x102 => {
                        // Full-screen (phase 2, post-UI) HSB HueType=0 (Relative)
                        self.screen_hsb_filter.set_with_mode(
                            [resolved_args[4], resolved_args[5], resolved_args[6]],
                            dur,
                            false,
                        );
                    }
                    0x112 => {
                        // Full-screen (phase 2, post-UI) HSB HueType=1 (Absolute Hue Lock / Colorize)
                        self.screen_hsb_filter.set_with_mode(
                            [resolved_args[4], resolved_args[5], resolved_args[6]],
                            dur,
                            true,
                        );
                    }
                    0x122 => {
                        // Full-screen (phase 2, post-UI) Gaussian Blur (`strength` 0..=16)
                        self.screen_blur_filter.set(resolved_args[4], dur);
                    }
                    _ => {}
                }
                Ok(MediaOutcome::Applied)
            }
            290 => self.execute_picture_effect(raw_args, resolved_args, text),
            160 => {
                self.execute_transition_config(raw_args, resolved_args, text, &mut image_dimensions)
            }
            161 => {
                if !raw_args.is_empty() {
                    return Err(PictureError::InvalidArgs(
                        "161 unexpected numeric arguments".into(),
                    ));
                }
                if self.transition.active {
                    return Ok(MediaOutcome::Retry);
                }
                let capture_id = self.allocate_capture();
                self.transition.prepared_capture = Some(capture_id);
                self.transition.black_backdrop = false;
                self.transition.fade_in_from_black = false;
                Ok(MediaOutcome::Applied)
            }
            162 => {
                if !raw_args.is_empty() {
                    return Err(PictureError::InvalidArgs(
                        "162 unexpected numeric arguments".into(),
                    ));
                }
                if self.transition.active {
                    return Ok(MediaOutcome::Retry);
                }
                if self.transition.prepared_capture.is_none() {
                    let capture_id = self.allocate_capture();
                    self.transition.prepared_capture = Some(capture_id);
                }
                self.transition.active = true;
                self.transition.black_backdrop = false;
                self.transition.fade_in_from_black = false;
                self.transition.timer = self.transition.duration;
                self.transition.draw_timer = self.transition.duration;
                self.transition.active_duration = self.transition.duration;
                self.transition.active_kind = self.transition.kind;
                self.transition.active_mask_path = self.transition.mask_path.clone();
                Ok(MediaOutcome::Applied)
            }
            _ => Err(PictureError::Unsupported(format!(
                "unsupported media opcode {opcode}"
            ))),
        }
    }

    fn execute_transition_config(
        &mut self,
        raw_args: &[i32],
        resolved_args: &[i32],
        text: &str,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        if !(2..=3).contains(&raw_args.len()) {
            return Err(PictureError::InvalidArgs(
                "160 requires kind, packed duration/gate, and optional duration".into(),
            ));
        }
        let kind = raw_args[0];
        if kind == -2 {
            return Err(PictureError::Unsupported(
                "160 kind -2 resource reuse is not supported".into(),
            ));
        }
        let duration = if raw_args.len() == 3 {
            resolved_args[2].max(0)
        } else {
            raw_args[1] & 0xffff
        };
        validate_duration(duration)?;
        let mask_path = if kind >= 0 {
            if text.is_empty() {
                return Err(PictureError::InvalidArgs(
                    "160 mask requires resolved SystemDB type 11 path".into(),
                ));
            }
            let dims = image_dimensions(text).map_err(PictureError::AssetLookup)?;
            if dims[0] == 0 || dims[1] == 0 {
                return Err(PictureError::InvalidArgs(
                    "160 mask dimensions must be non-zero".into(),
                ));
            }
            Some(text.to_owned())
        } else {
            None
        };
        self.transition.kind = kind;
        self.transition.duration = duration;
        self.transition.gate = raw_args[1] & 0x10000 != 0;
        self.transition.mask_path = mask_path;
        Ok(MediaOutcome::Applied)
    }

    fn execute_screen_mask(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        if !(7..=8).contains(&args.len()) {
            return Err(PictureError::Unsupported(
                "290 unsupported screen-mask form".into(),
            ));
        }
        // IDA `sub_A12A00` `0xA13C75`: bits 4..=11 only (bits 12..=31 ignored); modes > 10 are no-op.
        let mode = ((raw[0] as u32) >> 4) & 0xFF;
        match mode {
            0 => {
                // IDA `0xA13C8B`: clears ONLY picture masks + mask buffer/cache (preserves `map_masked` & `actor.masked`).
                for picture in self.pictures.values_mut() {
                    picture.masked = false;
                }
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Clear);
            }
            1 | 2 => {
                let first = args[2].min(args[3]);
                let last = args[2].max(args[3]);
                let enable = mode == 1;
                if first <= last {
                    for (_, picture) in self.pictures.range_mut(first..=last) {
                        picture.masked = enable;
                    }
                }
            }
            7 | 8 => {
                // Modes 7 (enable) and 8 (disable) toggle ScreenMask on MapScene actors/events
                // (routed by `vm.rs` to `MapScene::set_actors_masked_with_self`), NOT Pictures.
            }
            3 => {
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Clear);
            }
            4 => {
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Fill);
            }
            5 | 6 => {
                if text.is_empty() {
                    return Err(PictureError::InvalidArgs(
                        "290 screen mask requires resource path".into(),
                    ));
                }
                // IDA `sub_964270`: `origin = raw[6]` (`1` = centered, any other value = top-left); clamp `x >= -9998`.
                let centered = raw[6] == 1;
                let x = args[4].max(-9998);
                let y = args[5];
                let texture = TextureRef::ImagePath(text.to_owned());
                let op = if mode == 5 {
                    ScreenMaskOp::AndImage {
                        texture,
                        x,
                        y,
                        centered,
                    }
                } else {
                    ScreenMaskOp::OrImage {
                        texture,
                        x,
                        y,
                        centered,
                    }
                };
                self.screen_mask_ops.push(op);
            }
            9 => {
                // IDA `0xA143B5`: enable ScreenMask on map tile layers (`dword_14AD7BC = 1`).
                self.map_masked = true;
            }
            10 => {
                // IDA `0xA143C1`: disable ScreenMask on map tile layers (`dword_14AD7BC = 0`).
                self.map_masked = false;
            }
            _ => {
                // IDA `0xA13C7B`: modes 11..=255 silently no-op in both Standard and Pro.
            }
        }
        Ok(MediaOutcome::Applied)
    }

    fn execute_picture_effect(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        if !(7..=8).contains(&args.len()) || !text.is_empty() {
            return Err(PictureError::Unsupported(format!(
                "290 unsupported picture effect form {:#x}",
                raw.first().copied().unwrap_or(0)
            )));
        }
        // IDA `sub_A12A00` / `sub_98A540` `0x98AA7A`: mode = bits 4..=11; modes > 28 silently no-op.
        let mode = ((raw[0] as u32) >> 4) & 0xFF;
        if mode > 28 {
            return Ok(MediaOutcome::Applied);
        }
        let first = args[2].min(args[3]);
        let last = args[2].max(args[3]);

        // IDA `sub_98F3D0 -> sub_98F650`: `0x0F0` (Copy Picture ID, mode 15) & `0x100` (Move Picture ID,
        // mode 16) are intercepted BEFORE the delay-queue check and ignore both `delay` and `dur`!
        if mode == 15 || mode == 16 {
            let src_id = args[4];
            let is_move = mode == 16;
            if src_id == first && src_id == last {
                return Ok(MediaOutcome::Applied);
            }
            let Some(src) = self.pictures.get(&src_id).cloned() else {
                return Ok(MediaOutcome::Applied);
            };
            let span = i64::from(last) - i64::from(first) + 1;
            if span > MAX_PICTURES as i64 {
                return Err(PictureError::LimitExceeded(format!(
                    "290 copy/move span {span} exceeds limit {MAX_PICTURES}"
                )));
            }
            let added = (first..=last)
                .filter(|id| !self.pictures.contains_key(id))
                .count();
            let removed = usize::from(is_move && !(first..=last).contains(&src_id));
            if self.pictures.len() + added - removed > MAX_PICTURES {
                return Err(PictureError::LimitExceeded("picture count limit".into()));
            }
            if is_move {
                self.pictures.remove(&src_id);
            }
            for dst_id in first..=last {
                let mut cloned = src.clone();
                if dst_id != src_id {
                    cloned.attached_actor = None;
                    cloned.attached_offset = [0, 0];
                    cloned.ignore_map_zoom = false;
                }
                match &mut cloned.source {
                    PictureSource::DynamicText {
                        picture_id,
                        revision,
                        ..
                    } => {
                        *picture_id = dst_id;
                        *revision = self.allocate_text_revision();
                    }
                    PictureSource::Video {
                        picture_id,
                        generation,
                        ..
                    } => {
                        *picture_id = dst_id;
                        *generation = self.allocate_video_generation();
                    }
                    _ => {}
                }
                self.pictures.insert(dst_id, cloned);
            }
            return Ok(MediaOutcome::Applied);
        }

        let delay = args.get(7).copied().unwrap_or(0).max(0);
        validate_duration(delay)?;
        // Note: for `0x1A0` (mode 26, Level Correction), `args[1]` is `AfterMax` (`0..=255`), NOT duration!
        let dur = args[1].max(0);
        if mode != 26 {
            validate_duration(dur)?;
        }
        if delay > 0 {
            if self.queued.len() + 1 > MAX_QUEUED {
                return Err(PictureError::LimitExceeded(
                    "queued picture command limit".into(),
                ));
            }
            let mut queued_raw = raw.to_vec();
            let mut resolved = args.to_vec();
            queued_raw[2] = first;
            queued_raw[3] = last;
            resolved[2] = first;
            resolved[3] = last;
            if queued_raw.len() > 7 {
                queued_raw[7] = 0;
            }
            if resolved.len() > 7 {
                resolved[7] = 0;
            }
            self.queued.push(QueuedCommand {
                opcode: 290,
                raw: queued_raw,
                args: resolved,
                text: String::new(),
                prepared_source: None,
                text_reveal: None,
                delay,
            });
            return Ok(MediaOutcome::Applied);
        }

        match mode {
            // `0x000`: Flash (1-shot linear decay)
            0 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_overlay = Some(ColorOverlay {
                        channels: [args[4], args[5], args[6]].map(|v| (v / 2 + 100).clamp(0, 200)),
                        duration: dur,
                        remaining: dur,
                    });
                }
            }
            // `0x010`: Color Tone (persistent tween)
            1 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry
                        .color_transition
                        .set([args[4], args[5], args[6]].map(|v| v.clamp(-200, 200)), dur);
                }
            }
            // `0x020`: Position Offset (screen-space tween)
            2 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.offset_effect.set(
                        [
                            args[4].clamp(-32_768, 32_768),
                            args[5].clamp(-32_768, 32_768),
                        ],
                        dur,
                    );
                }
            }
            // `0x030`: Shake / Swing
            3 => {
                let leg = dur.clamp(1, MAX_DURATION);
                let sx = args[4].clamp(-32_768, 32_768);
                let sy = args[5].clamp(-32_768, 32_768);
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.swing = Some(SwingState {
                        x: sx,
                        y: sy,
                        count: args[6],
                        leg,
                        remaining: leg.saturating_mul(2),
                    });
                }
            }
            // `0x040`: Zoom (around center `(cx, cy)`)
            4 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.zoom.set([args[4], args[5], args[6]], dur);
                }
            }
            // `0x050` (Auto-Blink triangle) & `0x060` (Auto-Flash sawtooth): shared slot; ANY `dur <= 0` stops!
            5 | 6 => {
                let sawtooth = mode == 6;
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_effect = if dur <= 0 {
                        None
                    } else {
                        Some(ColorEffect {
                            channels: [args[4], args[5], args[6]]
                                .map(|v| (v.clamp(-200, 200) / 2 + 100).clamp(0, 200)),
                            duration: dur,
                            phase: 0,
                            sawtooth,
                        })
                    };
                }
            }
            // `0x070`: Auto-Scale / Scale Pulse
            7 => {
                let pause = args[6].max(0);
                validate_duration(pause)?;
                let amount = [
                    args[4].clamp(-999_999, 999_999),
                    args[5].clamp(-999_999, 999_999),
                ];
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.scale_pulse = Some(ScalePulse {
                        amount,
                        duration: dur,
                        remaining: dur.saturating_mul(2),
                        pause,
                    });
                }
            }
            // `0x080`/`0x090`/`0x0A0`: Pattern Anim Once / Loop / Ping-Pong
            8..=10 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if let Some(frames) = &mut entry.frames {
                        let total = frames.total_cells();
                        if dur > 0 {
                            let start = args[4].clamp(1, total);
                            let end = args[5].clamp(1, total);
                            frames.duration = dur;
                            frames.remaining = dur;
                            frames.first = start;
                            frames.last = end;
                            frames.current = start;
                            frames.mode = (mode - 8) as i32;
                        } else {
                            frames.duration = 0;
                            frames.remaining = 0;
                        }
                    }
                }
            }
            // `0x0B0`: Rotation- & Scale-Aware Local Offset (`pic[269..274]`, `dec_97E880.c` L1353..1422)
            11 => {
                let target = [
                    args[4].clamp(-32_768, 32_768),
                    args[5].clamp(-32_768, 32_768),
                ];
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.rot_scale_offset.set(target, dur);
                }
            }
            // `0x0C0`: Scale Multiplier (`0` collapse and negative mirror flip permitted)
            12 => {
                let target = [
                    args[4].clamp(-999_999, 999_999),
                    args[5].clamp(-999_999, 999_999),
                ];
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.scale_effect.set(target, dur);
                }
            }
            // `0x0D0`: Separate Additive Rotation Offset (tenth-degrees; never clobbers `op=150` Move!)
            13 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.rotation_effect.set([args[4], 0], dur);
                }
            }
            // `0x0E0`: Additive Opacity Offset
            14 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.opacity_effect.set([args[4]; 2], dur);
                }
            }
            // `0x110`: Blink / 1-Shot Triangle Flash
            17 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_flash = Some(ColorFlash {
                        channels: [args[4], args[5], args[6]].map(|v| (v / 2 + 100).clamp(0, 200)),
                        duration: dur,
                        remaining: dur,
                    });
                }
            }
            // `0x120`: Video Play / Speed / Pause (`0x98B32E..0x98B384`)
            18 => {
                let speed_arg = args[4];
                for (&id, entry) in self.pictures.range_mut(first..=last) {
                    if let PictureSource::Video {
                        speed_pct, paused, ..
                    } = &mut entry.source
                    {
                        if speed_arg > 0 {
                            *speed_pct = speed_arg;
                            *paused = false;
                            self.pending_video_commands.push(VideoCommand::SetSpeed {
                                picture_id: id,
                                speed_pct: speed_arg,
                            });
                            self.pending_video_commands.push(VideoCommand::SetPaused {
                                picture_id: id,
                                paused: false,
                            });
                        } else {
                            *speed_pct = 0;
                            *paused = true;
                            self.pending_video_commands.push(VideoCommand::SetPaused {
                                picture_id: id,
                                paused: true,
                            });
                        }
                    }
                }
            }
            // `0x130`: Video Seek in ms (`0x98B389..0x98B39B`)
            19 => {
                let time_ms = args[4].max(0);
                for (&id, entry) in self.pictures.range_mut(first..=last) {
                    if let PictureSource::Video {
                        position_ms,
                        seek_dirty,
                        ..
                    } = &mut entry.source
                    {
                        *position_ms = time_ms;
                        if self.active_host_videos.contains_key(&id) {
                            self.pending_video_commands.push(VideoCommand::SeekMs {
                                picture_id: id,
                                time_ms: time_ms as u64,
                            });
                        } else {
                            *seek_dirty = true;
                        }
                    }
                }
            }
            // `0x140`: Video Volume % (`0x98B3A0..0x98B400`)
            20 => {
                let vol = args[4].clamp(0, 100);
                for (&id, entry) in self.pictures.range_mut(first..=last) {
                    if let PictureSource::Video { volume_pct, .. } = &mut entry.source {
                        *volume_pct = vol;
                        self.pending_video_commands.push(VideoCommand::SetVolume {
                            picture_id: id,
                            volume_pct: vol,
                        });
                    }
                }
            }
            // `0x150`: Conversion Filter HSB Relative (`HueType=0`, instant, skips text/video/shape)
            21 => {
                let op = ConversionFilterOp::HsbRelative {
                    hue_deg: wrap_hue_signed_deg(args[4]),
                    sat_delta: args[5].clamp(-255, 255),
                    bright_delta: args[6].clamp(-255, 255),
                };
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(op);
                    }
                }
            }
            // `0x160`: Conversion Filter HSB Absolute / Colorize (`HueType=1`, instant, unwrapped H)
            22 => {
                let op = ConversionFilterOp::HsbAbsolute {
                    hue_deg: args[4],
                    sat_delta: args[5].clamp(-255, 255),
                    bright_delta: args[6].clamp(-255, 255),
                };
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(op);
                    }
                }
            }
            // `0x170`: Conversion Filter Gaussian Blur (`0..=16`, instant, ordered stack)
            23 => {
                let radius = args[4].clamp(0, 16) as u8;
                if radius > 0 {
                    let op = ConversionFilterOp::GaussianBlur { radius };
                    for (_, entry) in self.pictures.range_mut(first..=last) {
                        if entry.source.supports_conversion_filters() {
                            entry.conversion_filters.push(op);
                        }
                    }
                }
            }
            // `0x180`: Conversion Filter Color Invert (`DX_GRAPH_FILTER_INVERT`, instant, ordered stack)
            24 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(ConversionFilterOp::Invert);
                    }
                }
            }
            // `0x190`: Reset All Non-Conversion Effects (`全エフェクト解除`; IDA `0x98B5F0`:
            // does NOT reset conversion filters, `draw_priority`, video state, or `masked`!).
            25 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if let Some(frames) = &mut entry.frames {
                        frames.duration = 0;
                        frames.remaining = 0;
                    }
                    entry.swing = None;
                    entry.scale_pulse = None;
                    entry.color_flash = None;
                    entry.color_effect = None;
                    entry.color_overlay = None;
                    entry.color_transition = ColorTransition::default();
                    entry.zoom = ZoomTween::default();
                    entry.offset_effect = AxisTween::constant([0, 0]);
                    entry.rot_scale_offset = AxisTween::constant([0, 0]);
                    entry.scale_effect = AxisTween::constant([100, 100]);
                    entry.opacity_effect = AxisTween::constant([0, 0]);
                    entry.rotation_effect = AxisTween::constant([0, 0]);
                }
            }
            // `0x1A0`: Conversion Filter Level Correction (`DX_GRAPH_FILTER_LEVEL`, instant:
            // `[Min=args[4], Max=args[5], AfterMin=args[6], AfterMax=args[1]]`, clamped `[0, 255]`).
            26 => {
                let op = ConversionFilterOp::Level {
                    min: args[4].clamp(0, 255) as u8,
                    max: args[5].clamp(0, 255) as u8,
                    after_min: args[6].clamp(0, 255) as u8,
                    after_max: args[1].clamp(0, 255) as u8,
                };
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if entry.source.supports_conversion_filters() {
                        entry.conversion_filters.push(op);
                    }
                }
            }
            // `0x1B0`: Reset Conversion Filters Only (`変換系のみ全解除`, instant, ignores `args[1]`).
            27 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.conversion_filters.clear();
                }
            }
            // `0x1C0`: Picture Draw Priority (`描画順優先度`, `pic[353] = args[4]`).
            28 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.draw_priority = args[4];
                }
            }
            _ => unreachable!(),
        }
        Ok(MediaOutcome::Applied)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_source(
        &mut self,
        id: i32,
        text: &str,
        args: &[i32],
        generated: bool,
        text_picture: bool,
        screenshot: bool,
        xy_image: bool,
        cut_rect: Option<[i32; 4]>,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<PictureSource, PictureError> {
        if screenshot {
            let map_only = text == "<MAP_SCREENSHOT>";
            let capture_id = self.allocate_capture();
            let scale = self.base_screen_scale.clamp(1, 3);
            let size = [
                self.width.saturating_mul(scale),
                self.height.saturating_mul(scale),
            ];
            let crop = cut_rect.map(|c| clamp_cut_rect(c, size));
            Ok(PictureSource::Screenshot {
                capture_id,
                size,
                crop,
                map_only,
            })
        } else if xy_image {
            let image = self.pending_dynamic_rgba.take().ok_or_else(|| {
                PictureError::InvalidArgs(format!("missing staged dynamic RGBA bitmap for {text}"))
            })?;
            let expected_len = (image.width as usize)
                .saturating_mul(image.height as usize)
                .saturating_mul(4);
            if image.width == 0 || image.height == 0 || image.rgba.len() != expected_len {
                return Err(PictureError::InvalidArgs(
                    "dynamic <XY_IMAGE> bitmap has invalid dimensions or byte length".into(),
                ));
            }
            let size = [image.width, image.height];
            let crop = cut_rect.map(|c| clamp_cut_rect(c, size));
            let image_id = self.allocate_dynamic_image_id();
            Ok(PictureSource::DynamicRgba {
                image_id,
                size,
                image,
                crop,
            })
        } else if text_picture {
            let size = if let Some(reveal) = &self.pending_text_reveal {
                [reveal.width, reveal.height]
            } else {
                image_dimensions(text).map_err(PictureError::AssetLookup)?
            };
            let revision = self.allocate_text_revision();
            Ok(PictureSource::DynamicText {
                picture_id: id,
                source_text: text.to_owned(),
                revision,
                size,
            })
        } else if generated {
            let trimmed = text.trim();
            if trimmed.starts_with('<') {
                parse_generated_window_spec(trimmed, args[3], args[4])
            } else {
                let skin_size = image_dimensions(trimmed).map_err(PictureError::AssetLookup)?;
                let spec = NineSliceSpec::new(trimmed, skin_size, args[3], args[4])
                    .map_err(PictureError::InvalidArgs)?;
                Ok(PictureSource::NineSlice(spec))
            }
        } else if is_video_picture_path(text) {
            let active_videos = self
                .pictures
                .iter()
                .filter(|(pid, e)| {
                    **pid != id && !e.deleted() && matches!(e.source, PictureSource::Video { .. })
                })
                .count();
            if active_videos >= MAX_ACTIVE_VIDEOS {
                return Err(PictureError::LimitExceeded(format!(
                    "simultaneous video picture limit ({MAX_ACTIVE_VIDEOS}) exceeded"
                )));
            }
            let size = image_dimensions(text).map_err(PictureError::AssetLookup)?;
            if size[0] == 0 || size[1] == 0 {
                return Err(PictureError::InvalidArgs(
                    "picture video dimensions must be non-zero".into(),
                ));
            }
            let generation = self.allocate_video_generation();
            Ok(PictureSource::Video {
                picture_id: id,
                path: text.to_owned(),
                frame_index: 0,
                size,
                looping: is_looping_video_name(text),
                generation,
                speed_pct: 100,
                paused: false,
                volume_pct: 100,
                position_ms: 0,
                seek_dirty: false,
            })
        } else {
            let sheet_size = image_dimensions(text).map_err(PictureError::AssetLookup)?;
            if sheet_size[0] == 0 || sheet_size[1] == 0 {
                return Err(PictureError::InvalidArgs(
                    "picture image dimensions must be non-zero".into(),
                ));
            }
            let crop = cut_rect.map(|c| clamp_cut_rect(c, sheet_size));
            Ok(PictureSource::Image {
                path: text.to_owned(),
                sheet_size,
                crop,
            })
        }
    }

    fn execute_picture(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        self.execute_picture_inner(raw, args, text, None, image_dimensions)
    }

    fn execute_picture_inner(
        &mut self,
        raw: &[i32],
        args: &[i32],
        text: &str,
        preloaded_source: Option<PictureSource>,
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<MediaOutcome, PictureError> {
        let flags = *raw
            .first()
            .ok_or_else(|| PictureError::InvalidArgs("150 missing flags".into()))?
            as u32;
        let operation = flags & 15;
        if operation == 3 {
            let range = flags & 0x0100_0000 != 0;
            if args.len() < 2 || (range && args.len() < 3) {
                return Err(PictureError::Unsupported(format!(
                    "150 unsupported queue-clear form {flags:#x}"
                )));
            }
            let first = args[1];
            let last = if range { args[2] } else { first };
            self.queued
                .retain(|cmd| !cmd.overlaps_cancel_range(first, last));
            return Ok(MediaOutcome::Applied);
        }
        if args.len() < 3 {
            return Err(PictureError::InvalidArgs(
                "150 requires flags, picture ID and duration".into(),
            ));
        }
        let duration = args[2].max(0);
        validate_duration(duration)?;
        if operation == 2 {
            return self.delete_picture(flags, args, text);
        }
        let id = args[1];
        validate_picture_layer(id)?;
        // Bit layout: op (0..3), variant 0..4 (4..6), blend (8..11), anchor (12..15),
        // relative (16), scale_mode (20..22), range (24), map_relative (25), free_deform (26).
        let allowed = 0x0771_ff7f_u32;
        if operation > 1 || flags & !allowed != 0 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported flags {flags:#x}"
            )));
        }
        let variant = (flags >> 4) & 15;
        if operation == 0 && !matches!(variant, 0..=4) {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported content variant {variant}"
            )));
        }
        let generated = operation == 0 && matches!(variant, 3 | 4);
        let text_picture = operation == 0 && variant == 2;
        let (cut_rect, effective_text) = if operation == 0 && !generated && !text_picture {
            parse_cut_prefix(text)
        } else {
            (None, text)
        };
        let trimmed_effective = effective_text.trim();
        let screenshot = operation == 0
            && !generated
            && !text_picture
            && (trimmed_effective == "<SCREENSHOT>" || trimmed_effective == "<MAP_SCREENSHOT>");
        let xy_image = operation == 0
            && !generated
            && !text_picture
            && (trimmed_effective.starts_with("<XY_IMAGE/")
                || trimmed_effective.starts_with("<XYN_IMAGE/"));
        let blend_raw = (flags >> 8) & 15;
        if !matches!(blend_raw, 0..=3 | 15) {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported blend {blend_raw}"
            )));
        }
        if args.len() < 11 {
            return Err(PictureError::InvalidArgs(format!(
                "150 unexpected argument count {}",
                args.len()
            )));
        }
        let range = flags & 0x0100_0000 != 0;
        let free_deform = (flags & 0x0400_0000 != 0) && args.len() >= 25;
        let color_mode = raw.get(12).copied().unwrap_or(0) as u32;
        let has_rgb_tint = args.len() >= 18 && (color_mode & 0x0200_0000) != 0;
        let keep_rgb_tint = (color_mode & 0x0100_0000) != 0;
        let delay = if args.len() >= 14 {
            let d = args[13].max(0);
            validate_duration(d)?;
            d
        } else {
            0
        };
        let anchor = (flags >> 12) & 15;
        if anchor > 8 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported anchor {anchor}"
            )));
        }
        let (div_x, div_y, init_cell) = if operation == 0 && !generated && !text_picture {
            let cols = args[3].clamp(1, 4096);
            let rows = args[4].clamp(1, 4096);
            let total = cols.saturating_mul(rows);
            let cell = if args[5] <= 0 || args[5] == -1_000_000 {
                1
            } else {
                args[5].clamp(1, total)
            };
            (cols, rows, cell)
        } else {
            (1, 1, 1)
        };

        let scale_mode = (flags >> 20) & 15;
        let (scale_x, scale_y) = match scale_mode {
            0 => (args[9], args[9]),
            1 => (100, args[9]),
            2 => (args[9], 100),
            3 if args.len() >= 19 => (args[9], args[18]),
            3 => (args[9], args[9]),
            4 => (-1_000_000, -1_000_000),
            _ => {
                return Err(PictureError::Unsupported(
                    "150 unsupported scale mode".into(),
                ));
            }
        };
        let scale_x = if operation == 0 && scale_x == -1_000_000 {
            self.pictures.get(&id).map_or(100, |p| p.to.scale)
        } else {
            scale_x
        };
        let scale_y = if operation == 0 && scale_y == -1_000_000 {
            self.pictures.get(&id).map_or(100, |p| p.to.scale_y)
        } else {
            scale_y
        };
        let clamp_scale = |s: i32| {
            if free_deform || (operation == 1 && s == -1_000_000) {
                s
            } else {
                // WOLF games routinely scale 1x1 solid textures by 80,000%+ (800x+) to cover
                // 800x600 / 1280x720 / 1920x1080 viewports (e.g. Kalwud no Tori #32). Keep safely
                // inside `±999_999` so `-1_000_000` remains unambiguous as the "keep" sentinel.
                s.clamp(-999_999, 999_999)
            }
        };
        let scale_x = clamp_scale(scale_x);
        let scale_y = clamp_scale(scale_y);
        let opacity_arg = if args[6] == -1_000_000 {
            -1_000_000
        } else {
            args[6].clamp(0, 255)
        };
        let rotation_arg = if free_deform || args[10] == -1_000_000 {
            args[10]
        } else if args[10].unsigned_abs() > 36_000 {
            args[10] % 36_000
        } else {
            args[10]
        };
        let coord_x = if args[7] == -1_000_000 {
            -1_000_000
        } else {
            args[7].clamp(-1_000_000, 1_000_000)
        };
        let coord_y = if args[8] == -1_000_000 {
            -1_000_000
        } else {
            args[8].clamp(-1_000_000, 1_000_000)
        };

        if range {
            if !matches!(operation, 0 | 1) || args.len() < 15 {
                return Err(PictureError::InvalidArgs(
                    "150 range requires extended show or move".into(),
                ));
            }
            let end = args[14];
            let (lo, hi) = (id.min(end), id.max(end));
            let ids: Vec<i32> = if operation == 0 {
                validate_picture_layer(end)?;
                let count = i64::from(hi) - i64::from(lo) + 1;
                if count > MAX_PICTURES as i64 {
                    return Err(PictureError::LimitExceeded(format!(
                        "150 ranged show span {count} exceeds limit {MAX_PICTURES}"
                    )));
                }
                (lo..=hi).collect()
            } else {
                self.pictures
                    .range(lo..=hi)
                    .map(|(&pic_id, _)| pic_id)
                    .collect()
            };
            let mut one_raw = raw.to_vec();
            let mut one_args = args.to_vec();
            one_raw[0] &= !0x0100_0000;
            one_args[0] &= !0x0100_0000;
            one_raw[14] = 0;
            one_args[14] = 0;
            let range_sharp = if operation == 0 {
                std::mem::take(&mut self.next_picture_sharp)
            } else {
                false
            };
            let range_dynamic_rgba = if operation == 0 {
                self.pending_dynamic_rgba.take()
            } else {
                None
            };
            for pic_id in ids {
                if operation == 0 {
                    self.next_picture_sharp = range_sharp;
                    if let Some(img) = &range_dynamic_rgba {
                        self.pending_dynamic_rgba = Some(img.clone());
                    }
                }
                one_args[1] = pic_id;
                self.execute_picture_inner(&one_raw, &one_args, text, None, image_dimensions)?;
            }
            if operation == 0 {
                self.next_picture_sharp = false;
                self.pending_dynamic_rgba = None;
            }
            return Ok(MediaOutcome::Applied);
        }

        if operation == 1 && !self.pictures.contains_key(&id) {
            return Ok(MediaOutcome::Applied);
        }

        if delay > 0 {
            if self.queued.len() >= MAX_QUEUED {
                return Err(PictureError::LimitExceeded(
                    "queued picture command limit".into(),
                ));
            }
            if operation == 0
                && self.pictures.len() >= MAX_PICTURES
                && !self.pictures.contains_key(&id)
            {
                return Err(PictureError::LimitExceeded("picture count limit".into()));
            }
            let prepared_source = if operation == 0 {
                if !text_picture
                    && (trimmed_effective.is_empty()
                        || (!generated
                            && !screenshot
                            && !xy_image
                            && trimmed_effective.starts_with('<')))
                {
                    if trimmed_effective.is_empty() {
                        // Native WOLF (`1969年のゼロデイ` unarmed HUD): `op=150` Show with an
                        // empty path clears any existing picture in `id` before failing load.
                        self.pictures.remove(&id);
                    }
                    return Err(PictureError::AssetLookup(format!(
                        "150 requires a resolved resource path (got {trimmed_effective:?})"
                    )));
                }
                let src = self.build_source(
                    id,
                    if screenshot || xy_image {
                        trimmed_effective
                    } else {
                        effective_text
                    },
                    args,
                    generated,
                    text_picture,
                    screenshot,
                    xy_image,
                    cut_rect,
                    image_dimensions,
                )?;
                Some(src)
            } else {
                None
            };

            if let Some(src) = prepared_source
                .as_ref()
                .filter(|_| !self.pictures.contains_key(&id))
            {
                let empty = Geometry {
                    x: 0,
                    y: 0,
                    scale: 100,
                    scale_y: 100,
                    rotation: 0,
                    opacity: 0,
                    color: [0; 3],
                };
                let frames = if !generated && !text_picture && (div_x > 1 || div_y > 1) {
                    let frames = FrameAnimation {
                        columns: div_x,
                        rows: div_y,
                        base: init_cell,
                        first: 1,
                        last: 1,
                        current: init_cell,
                        remaining: 0,
                        duration: 0,
                        mode: 0,
                    };
                    frames.validate(src.full_dimensions())?;
                    Some(frames)
                } else {
                    None
                };
                self.pictures.insert(
                    id,
                    PictureEntry {
                        source: src.clone(),
                        frames,
                        text_reveal: None,
                        path: text.to_owned(),
                        anchor: 0,
                        blend: BlendMode::Normal,
                        from: empty,
                        to: empty,
                        duration: 0,
                        remaining: 0,
                        deleting: false,
                        swing: None,
                        scale_effect: AxisTween::constant([100, 100]),
                        zoom: ZoomTween::default(),
                        scale_pulse: None,
                        offset_effect: AxisTween::constant([0, 0]),
                        rot_scale_offset: AxisTween::constant([0, 0]),
                        opacity_effect: AxisTween::constant([0, 0]),
                        rotation_effect: AxisTween::constant([0, 0]),
                        color_effect: None,
                        color_flash: None,
                        color_overlay: None,
                        color_transition: ColorTransition::default(),
                        pending: true,
                        masked: false,
                        map_relative: false,
                        from_corners: None,
                        to_corners: None,
                        conversion_filters: PictureFilter::new(),
                        draw_priority: 0,
                        sharp: std::mem::take(&mut self.next_picture_sharp),
                        attached_actor: None,
                        attached_offset: [0, 0],
                        ignore_map_zoom: false,
                        attached_actor_present: true,
                        attached_actor_orphaned: false,
                        elapsed_frames: 0,
                    },
                );
            }

            let mut queued_raw = raw.to_vec();
            let mut queued_args = args.to_vec();
            queued_raw[13] = 0;
            queued_args[13] = 0;
            self.queued.push(QueuedCommand {
                opcode: 150,
                raw: queued_raw,
                args: queued_args,
                text: text.to_owned(),
                prepared_source,
                text_reveal: self.pending_text_reveal.clone(),
                delay,
            });
            return Ok(MediaOutcome::Applied);
        }

        let mut to = Geometry {
            x: coord_x,
            y: coord_y,
            scale: scale_x,
            scale_y,
            rotation: rotation_arg,
            opacity: opacity_arg,
            color: if has_rgb_tint {
                std::array::from_fn(|i| {
                    if args[15 + i] == -1_000_000 {
                        -1_000_000
                    } else {
                        (f64::from(args[15 + i].clamp(0, 200) - 100) * 2.55) as i32
                    }
                })
            } else if keep_rgb_tint {
                [-1_000_000; 3]
            } else {
                [0; 3]
            },
        };

        // WOLF 150 Free-Deform (`flags & 0x0400_0000`, `args.len() >= 25`):
        // Wire order is `[TL=(7,8), TR=(19,20), BL=(21,22), BR=(23,24)]`;
        // reorder to clockwise `[TL, TR, BR, BL]` for `QuadGeometry::FreeCorners`.
        let parsed_corners: Option<[[i32; 2]; 4]> = free_deform.then(|| {
            [
                [args[7], args[8]],
                [args[19], args[20]],
                [args[23], args[24]],
                [args[21], args[22]],
            ]
        });

        if operation == 0 {
            let previous = self.pictures.get(&id);
            if to.opacity == -1_000_000 {
                to.opacity = previous.map_or(255, |p| p.to.opacity);
            }
            if to.rotation == -1_000_000 {
                to.rotation = previous.map_or(0, |p| p.to.rotation);
            }
            if to.x == -1_000_000 {
                to.x = previous.map_or(0, |p| p.to.x);
            }
            if to.y == -1_000_000 {
                to.y = previous.map_or(0, |p| p.to.y);
            }
            for i in 0..3 {
                if to.color[i] == -1_000_000 {
                    to.color[i] = if has_rgb_tint || keep_rgb_tint {
                        previous.map_or(0, |p| p.to.color[i])
                    } else {
                        0
                    };
                }
            }
        }

        if operation == 1 {
            if self.pictures.get(&id).is_some_and(|e| e.pending) {
                if let Some(create_delay) = self
                    .queued
                    .iter()
                    .filter(|q| q.opcode == 150 && (q.args[0] & 0xF) == 0 && q.picture_id() == id)
                    .map(|q| q.delay)
                    .max()
                {
                    if self.queued.len() >= MAX_QUEUED {
                        return Err(PictureError::LimitExceeded(
                            "queued picture command limit".into(),
                        ));
                    }
                    let mut queued_raw = raw.to_vec();
                    let mut queued_args = args.to_vec();
                    if queued_raw.len() > 13 {
                        queued_raw[13] = 0;
                    }
                    if queued_args.len() > 13 {
                        queued_args[13] = 0;
                    }
                    self.queued.push(QueuedCommand {
                        opcode: 150,
                        raw: queued_raw,
                        args: queued_args,
                        text: text.to_owned(),
                        prepared_source: None,
                        text_reveal: None,
                        delay: create_delay,
                    });
                }
                return Ok(MediaOutcome::Applied);
            }
            let Some(entry) = self.pictures.get_mut(&id) else {
                return Ok(MediaOutcome::Applied);
            };
            if entry.deleted() {
                return Ok(MediaOutcome::Applied);
            }
            entry.from = entry.current();
            if to.opacity == -1_000_000 {
                to.opacity = entry.to.opacity;
            }
            if to.scale == -1_000_000 || to.scale_y == -1_000_000 {
                to.scale = entry.to.scale;
                to.scale_y = entry.to.scale_y;
            }
            if to.rotation == -1_000_000 {
                to.rotation = entry.to.rotation;
            }
            let keep_x = to.x == -1_000_000;
            let keep_y = to.y == -1_000_000;
            if keep_x {
                to.x = entry.to.x;
            }
            if keep_y {
                to.y = entry.to.y;
            }
            for i in 0..3 {
                if to.color[i] == -1_000_000 {
                    to.color[i] = entry.to.color[i];
                }
            }
            if flags & 0x10000 != 0 {
                to.x = entry
                    .from
                    .x
                    .checked_add(to.x)
                    .ok_or_else(|| PictureError::Overflow("relative move X overflow".into()))?;
                to.y = entry
                    .from
                    .y
                    .checked_add(to.y)
                    .ok_or_else(|| PictureError::Overflow("relative move Y overflow".into()))?;
            } else if entry.map_relative {
                if !keep_x {
                    to.x = to.x.checked_add(self.camera_offset[0]).ok_or_else(|| {
                        PictureError::Overflow("map-relative move X overflow".into())
                    })?;
                }
                if !keep_y {
                    to.y = to.y.checked_add(self.camera_offset[1]).ok_or_else(|| {
                        PictureError::Overflow("map-relative move Y overflow".into())
                    })?;
                }
            }
            if let Some(mut corners) = parsed_corners {
                let prev_corners = entry.current_corners().unwrap_or(corners);
                if flags & 0x10000 != 0 {
                    for c in 0..4 {
                        corners[c][0] = prev_corners[c][0].saturating_add(corners[c][0]);
                        corners[c][1] = prev_corners[c][1].saturating_add(corners[c][1]);
                    }
                }
                if entry.map_relative && flags & 0x10000 == 0 {
                    for pt in &mut corners {
                        pt[0] = pt[0].saturating_add(self.camera_offset[0]);
                        pt[1] = pt[1].saturating_add(self.camera_offset[1]);
                    }
                }
                entry.from_corners = Some(prev_corners);
                entry.to_corners = Some(corners);
            } else {
                entry.from_corners = None;
                entry.to_corners = None;
            }
            entry.to = to;
            // Native WOLF `op=150` Move (`operation == 1`): `args[5]` selects a 1-based sprite-sheet
            // pattern cell on divided pictures (`0` / `-1_000_000` keeps the current cell, e.g.
            // `光の精霊が死んだ` CE#782[91]/[94] title button hover `1 -> 2 -> 1`).
            let move_pattern = args[5];
            if move_pattern > 0
                && move_pattern != -1_000_000
                && let Some(frames) = entry.frames.as_mut()
            {
                let total = frames.columns.saturating_mul(frames.rows).max(1);
                let cell = move_pattern.clamp(1, total);
                if frames.duration == 0 || cell != frames.base {
                    frames.base = cell;
                    frames.current = cell;
                }
            }
            if let Some(b) = BlendMode::from_wolf_code(blend_raw) {
                entry.blend = b;
            }
            entry.duration = duration;
            entry.remaining = duration;
            // Native WOLF (`Game.exe` 2.x `0x4a8570` / 3.31 `0x6b1d80`): `Move` (`op=1`) NEVER
            // clears `entry.deleting` (only `Create` `op=0` does). If `Move` sets `duration == 0`
            // on an already-deleting picture, collect it immediately.
            let expired = entry.deleted();
            if expired {
                self.collect_deleted();
            }
            return Ok(MediaOutcome::Applied);
        }

        if !text_picture
            && (trimmed_effective.is_empty()
                || (!generated && !screenshot && !xy_image && trimmed_effective.starts_with('<')))
        {
            if trimmed_effective.is_empty() {
                // Native WOLF (`1969年のゼロデイ` unarmed HUD): `op=150` Show with an empty path
                // clears any existing picture in `id` before failing load in `compat` mode.
                self.pictures.remove(&id);
            }
            return Err(PictureError::AssetLookup(format!(
                "150 requires a resolved resource path (got {trimmed_effective:?})"
            )));
        }
        if self.pictures.len() >= MAX_PICTURES && !self.pictures.contains_key(&id) {
            return Err(PictureError::LimitExceeded("picture count limit".into()));
        }

        let source = match preloaded_source {
            Some(src) => src,
            None => self.build_source(
                id,
                if screenshot || xy_image {
                    trimmed_effective
                } else {
                    effective_text
                },
                args,
                generated,
                text_picture,
                screenshot,
                xy_image,
                cut_rect,
                image_dimensions,
            )?,
        };
        let frames = if !generated && !text_picture && (div_x > 1 || div_y > 1) {
            let mut frames = FrameAnimation {
                columns: div_x,
                rows: div_y,
                base: init_cell,
                first: 1,
                last: 1,
                current: init_cell,
                remaining: 0,
                duration: 0,
                mode: 0,
            };
            frames.validate(source.full_dimensions())?;
            if let Some(previous) = self.pictures.get(&id).filter(|p| p.pending)
                && let Some(pending) = previous.frames.as_ref().filter(|f| f.duration > 0)
            {
                frames.first = pending.first;
                frames.last = pending.last;
                frames.current = pending.current;
                frames.remaining = pending.remaining;
                frames.duration = pending.duration;
                frames.mode = pending.mode;
            }
            frames.validate(source.full_dimensions())?;
            Some(frames)
        } else {
            None
        };

        let _dims = if let Some(f) = &frames {
            f.cell_dimensions(source.full_dimensions())
        } else {
            source.full_dimensions()
        };

        let previous = self.pictures.get(&id);
        let blend = if blend_raw == 15 {
            previous.map_or(BlendMode::Normal, |p| p.blend)
        } else {
            BlendMode::from_wolf_code(blend_raw).unwrap_or(BlendMode::Normal)
        };
        let map_relative = flags & 0x0200_0000 != 0;
        let relative = flags & 0x10000 != 0;
        let was_map_relative = previous.is_some_and(|p| p.map_relative);
        let camera_sign = if map_relative && !(relative && was_map_relative) {
            1_i64
        } else if !map_relative && was_map_relative && relative {
            -1
        } else {
            0
        };
        to.x = i32::try_from(i64::from(to.x) + camera_sign * i64::from(self.camera_offset[0]))
            .map_err(|_| PictureError::Overflow("map-relative create X overflow".into()))?;
        to.y = i32::try_from(i64::from(to.y) + camera_sign * i64::from(self.camera_offset[1]))
            .map_err(|_| PictureError::Overflow("map-relative create Y overflow".into()))?;

        let from = if let Some(prev) = previous.filter(|p| !p.pending) {
            prev.current()
        } else {
            Geometry { opacity: 0, ..to }
        };
        if relative && let Some(prev) = previous {
            let current = prev.current();
            to.x = current
                .x
                .checked_add(to.x)
                .ok_or_else(|| PictureError::Overflow("relative create X overflow".into()))?;
            to.y = current
                .y
                .checked_add(to.y)
                .ok_or_else(|| PictureError::Overflow("relative create Y overflow".into()))?;
        }

        let (from_corners, to_corners) = if let Some(mut corners) = parsed_corners {
            for pt in &mut corners {
                pt[0] = (i64::from(pt[0]) + camera_sign * i64::from(self.camera_offset[0])) as i32;
                pt[1] = (i64::from(pt[1]) + camera_sign * i64::from(self.camera_offset[1])) as i32;
            }
            let prev_c = previous
                .filter(|p| !p.pending)
                .and_then(PictureEntry::current_corners)
                .unwrap_or(corners);
            if relative {
                for c in 0..4 {
                    corners[c][0] = prev_c[c][0].saturating_add(corners[c][0]);
                    corners[c][1] = prev_c[c][1].saturating_add(corners[c][1]);
                }
            }
            (Some(prev_c), Some(corners))
        } else {
            (None, None)
        };

        let swing = previous.and_then(|p| p.swing);
        let scale_effect = previous.map_or(AxisTween::constant([100, 100]), |p| p.scale_effect);
        let scale_pulse = previous.and_then(|p| p.scale_pulse);
        let offset_effect = previous.map_or(AxisTween::constant([0, 0]), |p| p.offset_effect);
        let rot_scale_offset = previous.map_or(AxisTween::constant([0, 0]), |p| p.rot_scale_offset);
        let color_effect = previous.and_then(|p| p.color_effect);
        let color_flash = previous.and_then(|p| p.color_flash);
        let color_overlay = previous.and_then(|p| p.color_overlay);
        let opacity_effect = previous.map_or(AxisTween::constant([0, 0]), |p| p.opacity_effect);
        let rotation_effect = previous.map_or(AxisTween::constant([0, 0]), |p| p.rotation_effect);
        let color_transition = previous.map(|p| p.color_transition).unwrap_or_default();
        let zoom = previous.map(|p| p.zoom).unwrap_or_default();
        let masked = previous.is_some_and(|p| p.masked);
        // Conversion filters belong to the loaded texture handle: preserve them only if a delayed
        // creation had queued `290` filters while pending; recreating with a fresh image resets them.
        let pending_prev = previous.filter(|p| p.pending);
        let conversion_filters =
            pending_prev.map_or_else(PictureFilter::new, |p| p.conversion_filters.clone());
        let draw_priority = pending_prev.map_or(0, |p| p.draw_priority);
        let sharp =
            pending_prev.is_some_and(|p| p.sharp) || std::mem::take(&mut self.next_picture_sharp);

        self.pictures.insert(
            id,
            PictureEntry {
                source,
                frames,
                text_reveal: if text_picture {
                    self.pending_text_reveal.clone()
                } else {
                    None
                },
                path: text.to_owned(),
                anchor,
                blend,
                from,
                to,
                duration,
                remaining: duration,
                deleting: false,
                swing,
                scale_effect,
                zoom,
                scale_pulse,
                offset_effect,
                rot_scale_offset,
                opacity_effect,
                rotation_effect,
                color_effect,
                color_flash,
                color_overlay,
                color_transition,
                pending: false,
                masked,
                map_relative,
                from_corners,
                to_corners,
                conversion_filters,
                draw_priority,
                sharp,
                attached_actor: previous.and_then(|p| p.attached_actor),
                attached_offset: previous.map_or([0, 0], |p| p.attached_offset),
                ignore_map_zoom: previous.is_some_and(|p| p.ignore_map_zoom),
                attached_actor_present: previous.is_none_or(|p| p.attached_actor_present),
                attached_actor_orphaned: previous.is_some_and(|p| p.attached_actor_orphaned),
                elapsed_frames: if operation == 1 {
                    previous.map_or(0, |p| p.elapsed_frames)
                } else {
                    0
                },
            },
        );
        Ok(MediaOutcome::Applied)
    }

    fn delete_picture(
        &mut self,
        flags: u32,
        args: &[i32],
        _text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        let range = flags & 0x0100_0000 != 0;
        if flags & !0x0771_ff7f != 0 || args.len() < 3 || args.len() > 6 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported delete form {flags:#x}"
            )));
        }
        let delay = args.get(3).copied().unwrap_or(0).max(0);
        validate_duration(delay)?;
        let end = if range {
            if args.len() >= 6 {
                args[5]
            } else if args.len() == 5 {
                args[4]
            } else {
                args[1]
            }
        } else {
            args[1]
        };
        let first = args[1].min(end);
        let last = args[1].max(end);
        if last < first {
            return Ok(MediaOutcome::Applied);
        }
        if delay > 0 {
            if self.queued.len() >= MAX_QUEUED {
                return Err(PictureError::LimitExceeded(
                    "queued picture command limit".into(),
                ));
            }
            // Enqueue delayed `150 op=2` deletes unconditionally without pre-filtering against
            // `self.pictures` so pictures created or recreated during the delay window are still
            // deleted when the timer expires.
            let command = if range {
                vec![flags as i32, first, args[2], 0, 0, last]
            } else {
                vec![2, first, args[2]]
            };
            self.queued.push(QueuedCommand {
                opcode: 150,
                raw: command.clone(),
                args: command,
                text: String::new(),
                prepared_source: None,
                text_reveal: None,
                delay,
            });
            return Ok(MediaOutcome::Applied);
        }
        let ids: Vec<_> = self
            .pictures
            .range(first..=last)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            let entry = self
                .pictures
                .get_mut(&id)
                .expect("selected existing picture");
            // 996790: an already deleting object does not restart its timer.
            // Preserve `opacity` in `entry.to` so `current()` fades `to.opacity * remaining / duration`
            // and a subsequent `Move` keeping opacity (`-1_000_000`) retains the visible alpha.
            if !entry.deleting {
                entry.from = entry.current();
                entry.to = Geometry {
                    color: [0; 3],
                    ..entry.from
                };
                if let Some(cur_c) = entry.current_corners() {
                    entry.from_corners = Some(cur_c);
                    entry.to_corners = Some(cur_c);
                }
                entry.duration = args[2];
                entry.remaining = args[2];
                entry.deleting = true;
                if entry.deleted() {
                    entry.swing = None;
                }
            }
        }
        // Native WOLF (`sub_996790`/`sub_996B80`): defer final map removal to `tick()` so
        // same-tick `124 0x4000` queries can still read the erased picture's final coordinates
        // (`emit_render_scene` skips `entry.deleted()` and `tick()` runs `collect_deleted()`).
        Ok(MediaOutcome::Applied)
    }

    fn collect_deleted(&mut self) {
        self.pictures.retain(|id, p| {
            !p.deleted()
                || self
                    .queued
                    .iter()
                    .any(|q| !q.is_delete() && q.overlaps_cancel_range(*id, *id))
        });
    }

    /// Advances all picture tweens, delay queues, text reveals, effects, screen tone/flash,
    /// scene zoom, and transition timers by `step` host ticks (`996B80` / `9652B0`).
    ///
    /// Returns `true` if any visible state changed.
    pub fn tick(&mut self, step: i32) -> Result<bool, PictureError> {
        if !(0..=MAX_DURATION).contains(&step) {
            return Err(PictureError::InvalidArgs("invalid media host step".into()));
        }
        let mut changed = self.screen.tick(step);

        // 996B80: test delay before subtracting; a delay reaching zero fires next tick.
        for cmd in &mut self.queued {
            cmd.delay = if cmd.delay > 0 {
                (cmd.delay - step).max(0)
            } else {
                -1
            };
        }
        while let Some(index) = self.queued.iter().position(|cmd| cmd.delay < 0) {
            let cmd = self.queued.remove(index);
            if cmd.opcode == 290 {
                self.execute_picture_effect(&cmd.raw, &cmd.args, &cmd.text)?;
            } else {
                self.pending_text_reveal = cmd.text_reveal;
                let res = self.execute_picture_inner(
                    &cmd.raw,
                    &cmd.args,
                    &cmd.text,
                    cmd.prepared_source,
                    &mut |_| Err("queued command unexpectedly requested dimensions".into()),
                );
                self.pending_text_reveal = None;
                res?;
            }
            changed = true;
        }

        let mut next_text_revision = self.next_text_revision.max(1);
        for entry in self.pictures.values_mut() {
            let was_dynamic = entry.is_dynamic();
            if !entry.pending
                && let Some(text) = &mut entry.text_reveal
                && text.tick(step)
            {
                if let PictureSource::DynamicText { revision, .. } = &mut entry.source {
                    *revision = next_text_revision;
                    next_text_revision = next_text_revision.saturating_add(1);
                }
                changed = true;
            }
            if let Some(frames) = &mut entry.frames
                && frames.tick()?
            {
                changed = true;
            }
            if !entry.pending {
                entry.elapsed_frames = entry.elapsed_frames.saturating_add(step.max(0) as u32);
            }
            entry.remaining = entry.remaining.saturating_sub(step).max(0);
            if let Some(swing) = &mut entry.swing {
                swing.tick();
            }
            entry.scale_effect.tick();
            if let Some(pulse) = &mut entry.scale_pulse {
                pulse.tick();
            }
            entry.offset_effect.tick();
            entry.rot_scale_offset.tick();
            entry.opacity_effect.tick();
            entry.rotation_effect.tick();
            entry.zoom.remaining = (entry.zoom.remaining - 1).max(0);
            entry.color_transition.remaining = (entry.color_transition.remaining - 1).max(0);
            if let Some(color) = &mut entry.color_effect {
                color.tick();
            }
            if let Some(flash) = &mut entry.color_flash {
                flash.remaining = (flash.remaining - 1).max(0);
            }
            if let Some(overlay) = &mut entry.color_overlay {
                overlay.remaining = (overlay.remaining - 1).max(0);
            }
            if !entry.pending
                && !entry.deleted()
                && let PictureSource::Video {
                    paused: false,
                    speed_pct,
                    position_ms,
                    ..
                } = &mut entry.source
            {
                let delta_ms =
                    (i64::from(step.max(0)) * 1000 * i64::from((*speed_pct).max(0))) / 6000;
                *position_ms = position_ms.saturating_add(delta_ms as i32);
            }
            changed |= was_dynamic || entry.is_dynamic();
        }
        self.next_text_revision = next_text_revision;

        let scene_zoom_was = self.scene_zoom.remaining > 0;
        self.scene_zoom.remaining = (self.scene_zoom.remaining - 1).max(0);
        let map_hsb_was = self.map_hsb_filter.remaining > 0;
        self.map_hsb_filter.tick();
        let map_blur_was = self.map_blur_filter.remaining > 0;
        self.map_blur_filter.tick();
        let screen_hsb_was = self.screen_hsb_filter.remaining > 0;
        self.screen_hsb_filter.tick();
        let screen_blur_was = self.screen_blur_filter.remaining > 0;
        self.screen_blur_filter.tick();
        changed |= scene_zoom_was
            || self.scene_zoom.remaining > 0
            || map_hsb_was
            || self.map_hsb_filter.remaining > 0
            || map_blur_was
            || self.map_blur_filter.remaining > 0
            || screen_hsb_was
            || self.screen_hsb_filter.remaining > 0
            || screen_blur_was
            || self.screen_blur_filter.remaining > 0;

        self.collect_deleted();

        if self.transition.active {
            self.transition.timer = self.transition.timer.saturating_sub(step).max(-10);
            // 9652B0 uses the newly updated main timer, not the old draw_timer.
            self.transition.draw_timer = self.transition.timer.saturating_sub(step).max(-10);
            changed = true;
        }

        Ok(changed)
    }

    /// Completes the draw stage of an active transition (`964370`).
    ///
    /// Call once per rendered frame after [`Self::emit_render_scene`] so transitions that
    /// reached `draw_timer < 0` advance 2-phase black fades (mode 2) or clear `active`
    /// and release `vm_blocked()`.
    pub fn complete_transition_frame(&mut self) {
        if self.transition.active
            && (self.transition.draw_timer < 0 || self.transition.active_duration <= 0)
        {
            if self.transition.black_backdrop
                && !self.transition.fade_in_from_black
                && self.transition.active_duration > 0
            {
                // Phase 1 (old scene -> black) complete: enter Phase 2 (black -> new scene).
                self.transition.black_backdrop = false;
                self.transition.fade_in_from_black = true;
                self.transition.prepared_capture = None;
                self.transition.active_mask_path = None;
                self.transition.timer = self.transition.active_duration;
                self.transition.draw_timer = self.transition.active_duration;
            } else {
                self.transition.active = false;
                self.transition.black_backdrop = false;
                self.transition.fade_in_from_black = false;
                self.transition.prepared_capture = None;
                self.transition.active_mask_path = None;
            }
        }
    }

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
        scene.screen_mask_ops = self.screen_mask_ops.clone();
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

        // Exact `964370` draw condition (`draw_timer >= 0`), plus single-frame emit for
        // `active_duration == 1` on its completion tick (`timer == 0, draw_timer == -1`) so
        // 1-tick transitions render 1 visible frame before `complete_transition_frame()` clears them.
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
                    scene.quads.push(DrawQuad {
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
            // Phase 1 -> Phase 2 handoff frame of `130` mode 2 black fade (`draw_timer < 0`
            // just before `complete_transition_frame()` enters `fade_in_from_black`): keep the
            // screen completely black so the destination map never flashes for 1 frame.
            scene.quads.push(DrawQuad {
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
                opacity: 255,
                rgb_tint: [-255, -255, -255],
                blend: BlendMode::Normal,
                masked: false,
            });
        } else if !self.transition.active
            && let Some(capture_id) = self.transition.prepared_capture
        {
            // GamePro.exe `0x4c2376`: `161` prepared capture freezes the old framebuffer on screen
            // until `162` (or `130` mode 1/2) transitions it away — preventing 1-frame flashes.
            scene.transition = Some(TransitionState {
                kind: TransitionKind::Fade,
                captured: TextureRef::ScreenCapture { capture_id },
                progress: 0.0,
                opacity: 255,
                ink_offset: TransitionState::compute_ink_offset(255),
                black_backdrop: false,
            });
        }

        Ok(scene)
    }

    fn emit_picture_quads(
        &self,
        id: i32,
        entry: &PictureEntry,
        out: &mut Vec<DrawQuad>,
        text_overlays: &mut Vec<DynamicTextOverlay>,
    ) -> Result<(), PictureError> {
        let mut current = entry.current();
        current.opacity = (current.opacity as f32 + entry.opacity_effect.current()[0]) as i32;
        if current.opacity <= 0 {
            return Ok(());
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
        let attached_zoom = if entry.attached_actor.is_some() {
            if let Some(z) = self.current_scene_zoom() {
                let mz = f64::from(z.scale_percent) / 100.0;
                let zcx = f64::from(z.center[0]);
                let zcy = f64::from(z.center[1]);
                if !entry.ignore_map_zoom {
                    current.x = (zcx
                        + (f64::from(current.x.saturating_add(entry.attached_offset[0])) - zcx)
                            * mz) as i32;
                    current.y = (zcy
                        + (f64::from(current.y.saturating_add(entry.attached_offset[1])) - zcy)
                            * mz) as i32;
                    mz
                } else {
                    let ax = (zcx + (f64::from(entry.attached_offset[0]) - zcx) * mz) as i32;
                    let ay = (zcy + (f64::from(entry.attached_offset[1]) - zcy) * mz) as i32;
                    current.x = current.x.saturating_add(ax);
                    current.y = current.y.saturating_add(ay);
                    1.0
                }
            } else {
                current.x = current.x.saturating_add(entry.attached_offset[0]);
                current.y = current.y.saturating_add(entry.attached_offset[1]);
                1.0
            }
        } else {
            1.0
        };

        let [w, h] = entry.logical_dimensions();
        let eff_scales = Self::entry_effective_scales(entry);
        let mut signed_size = [
            f64::from(w) * eff_scales[0] / 100.0 * attached_zoom,
            f64::from(h) * eff_scales[1] / 100.0 * attached_zoom,
        ];
        let zoom = entry.zoom.current();
        let factor = f64::from(zoom[2]) / 100.0;
        current.x =
            (f64::from(zoom[0]) + (f64::from(current.x) - f64::from(zoom[0])) * factor) as i32;
        current.y =
            (f64::from(zoom[1]) + (f64::from(current.y) - f64::from(zoom[1])) * factor) as i32;
        signed_size = signed_size.map(|s| (s * factor).clamp(-32768.0, 32768.0));

        let (sx, sy) = entry.swing.map(SwingState::offset).unwrap_or((0, 0));
        let offset = entry.offset_effect.current();
        let effective_rot = self.effective_rotation(entry, current.rotation);
        let rso = self.rot_scale_offset_delta(
            entry,
            effective_rot,
            [eff_scales[0] * attached_zoom, eff_scales[1] * attached_zoom],
        );

        let color_pulse = entry
            .color_effect
            .map(ColorEffect::current)
            .unwrap_or([0; 3]);
        let overlay = entry
            .color_overlay
            .map(ColorOverlay::current)
            .unwrap_or([0; 3]);
        let tint = std::array::from_fn(|i| current.color[i] + color_pulse[i] + overlay[i]);
        let tint = entry.color_flash.map_or(tint, |flash| flash.apply(tint));
        let transition_tint = entry.color_transition.current();
        let rgb_tint: [i16; 3] = std::array::from_fn(|i| {
            (tint[i] + transition_tint[i]).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        });

        let opacity = current.opacity.clamp(0, 255) as u8;
        if entry.attached_actor.is_some() && !entry.attached_actor_present {
            return Ok(());
        }
        let layer = match entry.attached_actor {
            Some((_, layer_mode)) if layer_mode < 0 => RenderLayer::MapFloorPicture(id),
            Some(_) => RenderLayer::MapAttachedPicture(id),
            None => RenderLayer::for_picture_id(id),
        };
        if matches!(&entry.source, PictureSource::Gradient(spec) if spec.is_empty()) {
            return Ok(());
        }

        // 4-corner free deformation (`150` flags `0x0400_0000`) emits exact `FreeCorners` geometry.
        if let Some(mut corners) = entry.current_corners() {
            if factor.abs() < 0.0001 {
                return Ok(());
            }
            if entry.map_relative {
                for pt in &mut corners {
                    pt[0] = pt[0].saturating_sub(self.camera_offset[0]);
                    pt[1] = pt[1].saturating_sub(self.camera_offset[1]);
                }
            }
            let attached_zoom_opt = if entry.attached_actor.is_some() {
                self.current_scene_zoom()
            } else {
                None
            };
            let f_corners: [[f32; 2]; 4] = corners.map(|[cx, cy]| {
                let (mut bx, mut by) = (f64::from(cx), f64::from(cy));
                if entry.attached_actor.is_some() {
                    if let Some(z) = attached_zoom_opt {
                        let mz = f64::from(z.scale_percent) / 100.0;
                        let zcx = f64::from(z.center[0]);
                        let zcy = f64::from(z.center[1]);
                        if !entry.ignore_map_zoom {
                            bx = zcx + (bx + f64::from(entry.attached_offset[0]) - zcx) * mz;
                            by = zcy + (by + f64::from(entry.attached_offset[1]) - zcy) * mz;
                        } else {
                            let ax = zcx + (f64::from(entry.attached_offset[0]) - zcx) * mz;
                            let ay = zcy + (f64::from(entry.attached_offset[1]) - zcy) * mz;
                            bx += ax;
                            by += ay;
                        }
                    } else {
                        bx += f64::from(entry.attached_offset[0]);
                        by += f64::from(entry.attached_offset[1]);
                    }
                }
                let zx = f64::from(zoom[0]) + (bx - f64::from(zoom[0])) * factor;
                let zy = f64::from(zoom[1]) + (by - f64::from(zoom[1])) * factor;
                [
                    (zx + f64::from(sx) + f64::from(offset[0]) + rso[0]) as f32,
                    (zy + f64::from(sy) + f64::from(offset[1]) + rso[1]) as f32,
                ]
            });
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
                        tint_to_rgba(rgb_tint, opacity),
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
                .map(FrameAnimation::uv_rect)
                .unwrap_or(UvRect::FULL);
            let uv = entry.source.source_uv(frame_uv);
            out.push(DrawQuad {
                layer,
                texture,
                uv,
                geometry: QuadGeometry::FreeCorners(f_corners),
                rotation: 0.0,
                opacity,
                rgb_tint,
                blend: entry.blend,
                masked: entry.masked,
            });
            return Ok(());
        }

        // Native WOLF `<LINE>` / `<LINE-n>` (`owh_game_exe` `sub_48F3E0` `0x498f4b..0x498f88`):
        // draws a segment of thickness `n` from anchored start to `start + signed_delta * scale`,
        // permitting 0 or negative `dx`/`dy` (e.g. horizontal/vertical dividers with `h = 0`).
        if let PictureSource::Shape {
            kind: ShapeKind::Line,
            thickness,
            signed_delta,
            width,
            height,
        } = &entry.source
        {
            let [dx_raw, dy_raw] = signed_delta.unwrap_or([*width as i32, *height as i32]);
            let sx_fac = eff_scales[0] / 100.0 * attached_zoom * factor;
            let sy_fac = eff_scales[1] / 100.0 * attached_zoom * factor;
            let vx = f64::from(dx_raw) * sx_fac;
            let vy = f64::from(dy_raw) * sy_fac;
            let pos_x = f64::from(current.x) + f64::from(sx) + f64::from(offset[0]) + rso[0];
            let pos_y = f64::from(current.y) + f64::from(sy) + f64::from(offset[1]) + rso[1];
            let (ax2, ay2) = anchor_offset(entry.anchor, 2, 2);
            let fx = f64::from(ax2) * 0.5;
            let fy = f64::from(ay2) * 0.5;
            let mut p0 = [pos_x - fx * vx, pos_y - fy * vy];
            let mut p1 = [p0[0] + vx, p0[1] + vy];
            if effective_rot != 0 {
                let rad = f64::from(DrawQuad::wolf_tenths_to_radians(effective_rot));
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
            let t = f64::from((*thickness).max(1)) * factor.abs().max(0.01);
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
                layer,
                texture: TextureRef::SolidWhite,
                uv: UvRect::FULL,
                geometry: QuadGeometry::FreeCorners(corners),
                rotation: 0.0,
                opacity,
                rgb_tint,
                blend: entry.blend,
                masked: entry.masked,
            });
            return Ok(());
        }

        let transformed = signed_size[0] <= 0.0 || signed_size[1] <= 0.0 || effective_rot != 0;

        if transformed && (signed_size[0].abs() < 0.0001 || signed_size[1].abs() < 0.0001) {
            return Ok(());
        }

        let (rect_x, rect_y, rect_w, rect_h, rotation) = if transformed {
            let (ax, ay) = anchor_offset(entry.anchor, w, h);
            let pos_x = f64::from(current.x) + f64::from(sx) + f64::from(offset[0]) + rso[0];
            let pos_y = f64::from(current.y) + f64::from(sy) + f64::from(offset[1]) + rso[1];
            let cx = pos_x + (0.5 - f64::from(ax) / f64::from(w)) * signed_size[0];
            let cy = pos_y + (0.5 - f64::from(ay) / f64::from(h)) * signed_size[1];
            (
                (cx - signed_size[0] * 0.5) as f32,
                (cy - signed_size[1] * 0.5) as f32,
                signed_size[0] as f32,
                signed_size[1] as f32,
                DrawQuad::wolf_tenths_to_radians(effective_rot),
            )
        } else {
            let width = (signed_size[0].clamp(1.0, 32768.0)) as u32;
            let height = (signed_size[1].clamp(1.0, 32768.0)) as u32;
            let (ax, ay) = anchor_offset(entry.anchor, width, height);
            let x = current
                .x
                .checked_sub(ax)
                .and_then(|v| v.checked_add(sx))
                .ok_or_else(|| PictureError::Overflow("picture X overflow".into()))?;
            let y = current
                .y
                .checked_sub(ay)
                .and_then(|v| v.checked_add(sy))
                .ok_or_else(|| PictureError::Overflow("picture Y overflow".into()))?;
            let x = (f64::from(x) + f64::from(offset[0]) + rso[0]) as i32;
            let y = (f64::from(y) + f64::from(offset[1]) + rso[1]) as i32;
            (x as f32, y as f32, width as f32, height as f32, 0.0)
        };

        // 9-slice window expands directly into up to 9 GPU DrawQuads (zero CPU copy!).
        // Matches native `imouto_game.exe` (`0x491957..0x492194`): corner extents use unclamped
        // `cw = sw / 3, ch = sh / 3` (bounded only by `full_w / full_h`, NOT `0.5 * full`),
        // skipping middle strips whenever `end <= start`, and emitting in native order
        // `0, 2, 6, 8, 3, 5, 1, 4, 7` (corners before edges/center; bottom overlaps top cleanly).
        if let PictureSource::NineSlice(spec) = &entry.source {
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

            const NATIVE_ORDER: [(usize, usize); 9] = [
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
            for (col, row) in NATIVE_ORDER {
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
                    layer,
                    texture: TextureRef::ImagePath(spec.skin_path.clone()),
                    uv: UvRect {
                        u_min: u_edges[col],
                        v_min: v_edges[row],
                        u_max: u_edges[col + 1],
                        v_max: v_edges[row + 1],
                    },
                    geometry,
                    rotation: 0.0,
                    opacity,
                    rgb_tint,
                    blend: entry.blend,
                    masked: entry.masked,
                });
            }
            return Ok(());
        }

        // Built-in simple-window procedural shapes (`<SQUARE>`, `<CIRCLE>`, `<TRI-*>`, `<LINE>`).
        if let PictureSource::Shape { kind, .. } = &entry.source {
            emit_shape_quads(
                *kind,
                layer,
                [rect_x, rect_y, rect_w, rect_h],
                rotation,
                opacity,
                rgb_tint,
                entry.blend,
                entry.masked,
                out,
            );
            return Ok(());
        }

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
                // Anchor on unpadded logical `(w, h)` (`reveal.width`/`reveal.height`), then expand
                // the drawn quad by `(-pad_x * sx, -pad_y * sy)` to the padded raster canvas so
                // glyph `(0, 0)` lands at exact logical `(rect_x, rect_y)` without outline/descent shift.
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
                    tint_to_rgba(rgb_tint, opacity),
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
            .map(FrameAnimation::uv_rect)
            .unwrap_or(UvRect::FULL);
        let uv = entry.source.source_uv(frame_uv);

        out.push(DrawQuad {
            layer,
            texture,
            uv,
            geometry: QuadGeometry::Rect {
                x: quad_x,
                y: quad_y,
                width: quad_w,
                height: quad_h,
            },
            rotation,
            opacity,
            rgb_tint,
            blend: entry.blend,
            masked: entry.masked,
        });
        Ok(())
    }
}

fn validate_picture_layer(_id: i32) -> Result<(), PictureError> {
    // All picture IDs (including negative map-background / interleaved IDs) map cleanly via
    // `RenderLayer::for_picture_id`.
    Ok(())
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

/// Parses WOLF 3.x `<CUT/X{x1}-{x2}/Y{y1}-{y2}>` source-crop prefix (`kalwud_372` `sub_972D00`
/// `0x973c7c..0x974127`), returning `(Some([x1, x2 - x1, y1, y2 - y1]), remainder)`.
fn parse_cut_prefix(text: &str) -> (Option<[i32; 4]>, &str) {
    let Some(head) = text.get(..6) else {
        return (None, text);
    };
    if !head.eq_ignore_ascii_case("<CUT/X") {
        return (None, text);
    }
    let Some(gt) = text.find('>') else {
        return (None, text);
    };
    let body = &text[6..gt];
    let upper = body.to_ascii_uppercase();
    let Some(slash_y) = upper.find("/Y") else {
        return (None, text);
    };
    let x_part = &body[..slash_y];
    let y_part = &body[slash_y + 2..];
    let parse_span = |part: &str| -> Option<(i32, i32)> {
        let dash = part.get(1..)?.find('-').map(|idx| idx + 1)?;
        let a: i32 = part[..dash].trim().parse().ok()?;
        let b: i32 = part[dash + 1..].trim().parse().ok()?;
        Some((a, b.saturating_sub(a)))
    };
    let Some((x1, cw)) = parse_span(x_part) else {
        return (None, text);
    };
    let Some((y1, ch)) = parse_span(y_part) else {
        return (None, text);
    };
    (Some([x1, cw, y1, ch]), &text[gt + 1..])
}

/// Clamps `<CUT/X{x1}-{x2}/Y{y1}-{y2}>` against `[base_w, base_h]` (`kalwud_372` `0x974377..0x97443b`).
fn clamp_cut_rect(cut: [i32; 4], base: [u32; 2]) -> [u32; 4] {
    let bw = base[0].max(1) as i32;
    let bh = base[1].max(1) as i32;
    let cx = cut[0].clamp(0, bw - 1);
    let cy = cut[2].clamp(0, bh - 1);
    let max_w = (bw - cx).max(1);
    let max_h = (bh - cy).max(1);
    let cw = cut[1].clamp(1, max_w);
    let ch = cut[3].clamp(1, max_h);
    [cx as u32, cy as u32, cw as u32, ch as u32]
}

fn parse_generated_window_spec(
    trimmed: &str,
    width: i32,
    height: i32,
) -> Result<PictureSource, PictureError> {
    let upper = trimmed.to_ascii_uppercase();
    // Native WOLF 3.72 (`kalwud_372` `0x970f1b..0x97148c`) checks shape prefixes in exact order
    // (`<SQUARE>`, `<LINE>`, `<LINE-n>`, `<CIRCLE>`, `<TRI-*>`, `<GRADX-`, `<GRADY-`) and tests
    // `.contains("FRAME")` on shape forms, ignoring any trailing tags (e.g. Go Down, B-Girl!'s
    // composite `<SQUARE>FRAME<GRADX-000-999>`, #40).
    const MAX_SHAPE_AXIS: i32 = 16_777_216;
    let has_frame = upper.contains("FRAME");
    if upper.starts_with("<SQUARE>") {
        let w = width.clamp(1, MAX_SHAPE_AXIS) as u32;
        let h = height.clamp(1, MAX_SHAPE_AXIS) as u32;
        return Ok(PictureSource::Shape {
            kind: if has_frame {
                ShapeKind::SquareFrame
            } else {
                ShapeKind::Square
            },
            width: w,
            height: h,
            thickness: 1,
            signed_delta: None,
        });
    }
    if upper.starts_with("<LINE>") || upper.starts_with("<LINE-") {
        let thickness = if upper.starts_with("<LINE>") {
            1
        } else {
            let after = &upper["<LINE-".len()..];
            let num_part = after.split('>').next().unwrap_or(after).trim();
            num_part.parse::<i32>().unwrap_or(1).clamp(1, 512) as u32
        };
        let dx = width.clamp(-MAX_SHAPE_AXIS, MAX_SHAPE_AXIS);
        let dy = height.clamp(-MAX_SHAPE_AXIS, MAX_SHAPE_AXIS);
        return Ok(PictureSource::Shape {
            kind: ShapeKind::Line,
            width: dx.unsigned_abs().max(thickness).min(MAX_SHAPE_AXIS as u32),
            height: dy.unsigned_abs().max(thickness).min(MAX_SHAPE_AXIS as u32),
            thickness,
            signed_delta: Some([dx, dy]),
        });
    }
    if upper.starts_with("<CIRCLE>") {
        let w = width.clamp(1, MAX_SHAPE_AXIS) as u32;
        let h = height.clamp(1, MAX_SHAPE_AXIS) as u32;
        return Ok(PictureSource::Shape {
            kind: if has_frame {
                ShapeKind::CircleFrame
            } else {
                ShapeKind::Circle
            },
            width: w,
            height: h,
            thickness: 1,
            signed_delta: None,
        });
    }
    if let Some(after_tri) = upper.strip_prefix("<TRI-") {
        let w = width.clamp(1, MAX_SHAPE_AXIS) as u32;
        let h = height.clamp(1, MAX_SHAPE_AXIS) as u32;
        let kind = if after_tri.starts_with("UP>") {
            if has_frame {
                ShapeKind::TriUpFrame
            } else {
                ShapeKind::TriUp
            }
        } else if after_tri.starts_with("DOWN>") {
            if has_frame {
                ShapeKind::TriDownFrame
            } else {
                ShapeKind::TriDown
            }
        } else if after_tri.starts_with("LEFT>") {
            if has_frame {
                ShapeKind::TriLeftFrame
            } else {
                ShapeKind::TriLeft
            }
        } else if after_tri.starts_with("RIGHT>") {
            if has_frame {
                ShapeKind::TriRightFrame
            } else {
                ShapeKind::TriRight
            }
        } else if has_frame {
            ShapeKind::SquareFrame
        } else {
            ShapeKind::Square
        };
        return Ok(PictureSource::Shape {
            kind,
            width: w,
            height: h,
            thickness: 1,
            signed_delta: None,
        });
    }
    if upper.starts_with("<GRADX-") || upper.starts_with("<GRADY-") {
        let spec = GradientSpec::parse(&upper, width, height).map_err(PictureError::InvalidArgs)?;
        return Ok(PictureSource::Gradient(spec));
    }
    let w = width.clamp(1, MAX_SHAPE_AXIS) as u32;
    let h = height.clamp(1, MAX_SHAPE_AXIS) as u32;
    Ok(PictureSource::Shape {
        kind: if has_frame {
            ShapeKind::SquareFrame
        } else {
            ShapeKind::Square
        },
        width: w,
        height: h,
        thickness: 1,
        signed_delta: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_shape_quads(
    kind: ShapeKind,
    layer: RenderLayer,
    rect: [f32; 4],
    rotation: f32,
    opacity: u8,
    rgb_tint: [i16; 3],
    blend: BlendMode,
    masked: bool,
    out: &mut Vec<DrawQuad>,
) {
    let [x, y, w, h] = rect;
    let cx = f64::from(x) + f64::from(w) * 0.5;
    let cy = f64::from(y) + f64::from(h) * 0.5;
    let (sin, cos) = f64::from(rotation).sin_cos();
    let rotate_pt = |px: f32, py: f32| -> [f32; 2] {
        if rotation == 0.0 {
            [px, py]
        } else {
            let lx = f64::from(px) - cx;
            let ly = f64::from(py) - cy;
            [
                (cx + lx * cos - ly * sin) as f32,
                (cy + lx * sin + ly * cos) as f32,
            ]
        }
    };
    let push_quad = |geometry: QuadGeometry, rot: f32, out: &mut Vec<DrawQuad>| {
        out.push(DrawQuad {
            layer,
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry,
            rotation: rot,
            opacity,
            rgb_tint,
            blend,
            masked,
        });
    };

    match kind {
        ShapeKind::Square | ShapeKind::Line => {
            push_quad(
                QuadGeometry::Rect {
                    x,
                    y,
                    width: w,
                    height: h,
                },
                rotation,
                out,
            );
        }
        ShapeKind::SquareFrame => {
            // Hollow 1px-border frame (4 edge quads) matching `<SQUARE><FRAME>`.
            let t = 1.0_f32.min(w.abs() * 0.5).min(h.abs() * 0.5).max(1.0);
            let edges = [
                [x, y, w, t],
                [x, y + h - t, w, t],
                [x, y + t, t, (h - 2.0 * t).max(0.0)],
                [x + w - t, y + t, t, (h - 2.0 * t).max(0.0)],
            ];
            for [ex, ey, ew, eh] in edges {
                if ew.abs() > 0.0 && eh.abs() > 0.0 {
                    let corners = [
                        rotate_pt(ex, ey),
                        rotate_pt(ex + ew, ey),
                        rotate_pt(ex + ew, ey + eh),
                        rotate_pt(ex, ey + eh),
                    ];
                    push_quad(QuadGeometry::FreeCorners(corners), 0.0, out);
                }
            }
        }
        ShapeKind::TriUp => {
            let tc = rotate_pt(x + w * 0.5, y);
            let br = rotate_pt(x + w, y + h);
            let bl = rotate_pt(x, y + h);
            push_quad(QuadGeometry::FreeCorners([tc, tc, br, bl]), 0.0, out);
        }
        ShapeKind::TriDown => {
            let tl = rotate_pt(x, y);
            let tr = rotate_pt(x + w, y);
            let bc = rotate_pt(x + w * 0.5, y + h);
            push_quad(QuadGeometry::FreeCorners([tl, tr, bc, bc]), 0.0, out);
        }
        ShapeKind::TriLeft => {
            let ml = rotate_pt(x, y + h * 0.5);
            let tr = rotate_pt(x + w, y);
            let br = rotate_pt(x + w, y + h);
            push_quad(QuadGeometry::FreeCorners([ml, tr, br, ml]), 0.0, out);
        }
        ShapeKind::TriRight => {
            let tl = rotate_pt(x, y);
            let mr = rotate_pt(x + w, y + h * 0.5);
            let bl = rotate_pt(x, y + h);
            push_quad(QuadGeometry::FreeCorners([tl, mr, mr, bl]), 0.0, out);
        }
        ShapeKind::Circle => {
            // 16-segment triangle fan around ellipse center using degenerate FreeCorners quads.
            const SEGMENTS: usize = 16;
            let rx = f64::from(w) * 0.5;
            let ry = f64::from(h) * 0.5;
            let center = [cx as f32, cy as f32];
            for i in 0..SEGMENTS {
                let a0 = 2.0 * WOLF_PI * (i as f64) / (SEGMENTS as f64);
                let a1 = 2.0 * WOLF_PI * ((i + 1) as f64) / (SEGMENTS as f64);
                let p0 = rotate_pt((cx + rx * a0.cos()) as f32, (cy + ry * a0.sin()) as f32);
                let p1 = rotate_pt((cx + rx * a1.cos()) as f32, (cy + ry * a1.sin()) as f32);
                push_quad(
                    QuadGeometry::FreeCorners([center, p0, p1, center]),
                    0.0,
                    out,
                );
            }
        }
        ShapeKind::CircleFrame => {
            // Crisp hollow 1px-stroke elliptical ring (32 watertight non-overlapping segments).
            const SEGMENTS: usize = 32;
            const STROKE: f64 = 1.0;
            let rx = f64::from(w).abs() * 0.5;
            let ry = f64::from(h).abs() * 0.5;
            if rx <= 0.0 || ry <= 0.0 {
                return;
            }
            let irx = (rx - STROKE).max(0.0);
            let iry = (ry - STROKE).max(0.0);
            for i in 0..SEGMENTS {
                let a0 = 2.0 * WOLF_PI * (i as f64) / (SEGMENTS as f64);
                let a1 = 2.0 * WOLF_PI * ((i + 1) as f64) / (SEGMENTS as f64);
                let (s0, c0) = a0.sin_cos();
                let (s1, c1) = a1.sin_cos();
                let o0 = rotate_pt((cx + rx * c0) as f32, (cy + ry * s0) as f32);
                let o1 = rotate_pt((cx + rx * c1) as f32, (cy + ry * s1) as f32);
                let i1 = rotate_pt((cx + irx * c1) as f32, (cy + iry * s1) as f32);
                let i0 = rotate_pt((cx + irx * c0) as f32, (cy + iry * s0) as f32);
                push_quad(QuadGeometry::FreeCorners([o0, o1, i1, i0]), 0.0, out);
            }
        }
        ShapeKind::TriUpFrame
        | ShapeKind::TriDownFrame
        | ShapeKind::TriLeftFrame
        | ShapeKind::TriRightFrame => {
            // Hollow 1px-stroke triangle outline (3 mitered non-overlapping edge quads).
            // Scaling each vertex toward the incenter by `(r_in - t) / r_in` insets all 3 sides
            // by an exact uniform perpendicular thickness `t = 1.0` with watertight corners.
            const STROKE: f64 = 1.0;
            let x0 = f64::from(x);
            let y0 = f64::from(y);
            let wf = f64::from(w);
            let hf = f64::from(h);
            let outer: [[f64; 2]; 3] = match kind {
                ShapeKind::TriUpFrame => [[x0 + wf * 0.5, y0], [x0 + wf, y0 + hf], [x0, y0 + hf]],
                ShapeKind::TriDownFrame => [[x0, y0], [x0 + wf, y0], [x0 + wf * 0.5, y0 + hf]],
                ShapeKind::TriLeftFrame => [[x0, y0 + hf * 0.5], [x0 + wf, y0], [x0 + wf, y0 + hf]],
                ShapeKind::TriRightFrame => [[x0, y0], [x0 + wf, y0 + hf * 0.5], [x0, y0 + hf]],
                _ => unreachable!(),
            };
            let dist = |p: [f64; 2], q: [f64; 2]| (q[0] - p[0]).hypot(q[1] - p[1]);
            let a = dist(outer[1], outer[2]);
            let b = dist(outer[2], outer[0]);
            let c = dist(outer[0], outer[1]);
            let perimeter = a + b + c;
            if perimeter <= f64::EPSILON {
                return;
            }
            let double_area = ((outer[1][0] - outer[0][0]) * (outer[2][1] - outer[0][1])
                - (outer[1][1] - outer[0][1]) * (outer[2][0] - outer[0][0]))
                .abs();
            let inradius = double_area / perimeter;
            let incenter = [
                (a * outer[0][0] + b * outer[1][0] + c * outer[2][0]) / perimeter,
                (a * outer[0][1] + b * outer[1][1] + c * outer[2][1]) / perimeter,
            ];
            let inset_scale = if inradius > STROKE {
                (inradius - STROKE) / inradius
            } else {
                0.0
            };
            let inner: [[f64; 2]; 3] = std::array::from_fn(|idx| {
                [
                    incenter[0] + (outer[idx][0] - incenter[0]) * inset_scale,
                    incenter[1] + (outer[idx][1] - incenter[1]) * inset_scale,
                ]
            });
            for idx in 0..3 {
                let next = (idx + 1) % 3;
                let o0 = rotate_pt(outer[idx][0] as f32, outer[idx][1] as f32);
                let o1 = rotate_pt(outer[next][0] as f32, outer[next][1] as f32);
                let i1 = rotate_pt(inner[next][0] as f32, inner[next][1] as f32);
                let i0 = rotate_pt(inner[idx][0] as f32, inner[idx][1] as f32);
                push_quad(QuadGeometry::FreeCorners([o0, o1, i1, i0]), 0.0, out);
            }
        }
    }
}

fn validate_duration(duration: i32) -> Result<(), PictureError> {
    if !(0..=MAX_DURATION).contains(&duration) {
        Err(PictureError::InvalidArgs(
            "duration outside supported range 0..=1_000_000".into(),
        ))
    } else {
        Ok(())
    }
}

/// IDA-verified picture anchor offset (`98C5DC` jump table + extended middle-left/right).
pub fn anchor_offset(anchor: u32, width: u32, height: u32) -> (i32, i32) {
    let (w, h) = (width as i32, height as i32);
    match anchor {
        0 => (0, 0),
        1 => (w / 2, h / 2),
        2 => (0, h),
        3 => (w, 0),
        4 => (w, h),
        5 => (w / 2, 0),
        6 => (w / 2, h),
        7 => (0, h / 2),
        8 => (w, h / 2),
        _ => (0, 0),
    }
}

/// Case-specific `_loop.` / `_LOOP.` check for looping video picture names (`9851F0`).
pub fn native_loop_name(path: &str) -> bool {
    path.contains("_loop.") || path.contains("_LOOP.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_fade_move_and_erase_emit_expected_quads_and_tombstones() {
        let mut mgr = PictureManager::new(320, 240).unwrap();
        let create = [0, 100, 20, 1, 1, 1, 255, 10, 20, 100, 0];
        mgr.execute(150, &create, &create, "Picture/a.png", |_| Ok([40, 30]))
            .unwrap();
        // Opacity starts at 0 on duration=20 create
        let scene0 = mgr.emit_render_scene(vec![]).unwrap();
        assert!(scene0.quads.is_empty());

        mgr.tick(10).unwrap();
        let scene10 = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(scene10.quads.len(), 1);
        assert_eq!(scene10.quads[0].opacity, 128);

        mgr.tick(10).unwrap();
        let scene20 = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(scene20.quads[0].opacity, 255);

        // Erase over 20 ticks
        let erase = [2, 100, 20];
        mgr.execute(150, &erase, &erase, "", |_| unreachable!())
            .unwrap();
        mgr.tick(10).unwrap();
        assert_eq!(mgr.picture_count(), 1);
        assert_eq!(mgr.emit_render_scene(vec![]).unwrap().quads[0].opacity, 127);

        mgr.tick(10).unwrap();
        assert_eq!(mgr.picture_count(), 0);
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
    }

    #[test]
    fn triangle_swing_matches_native_truncation_sequence() {
        let mut mgr = PictureManager::new(16, 16).unwrap();
        let create = [0, 10, 0, 1, 1, 1, 255, 6, 6, 100, 0];
        mgr.execute(150, &create, &create, "p.png", |_| Ok([1, 1]))
            .unwrap();
        let swing = [48, 3, 10, 10, 2, -2, 2, 0];
        mgr.execute(290, &swing, &swing, "", |_| unreachable!())
            .unwrap();
        let expected = [
            [6, 6],
            [5, 7],
            [4, 8],
            [4, 8],
            [5, 7],
            [6, 6],
            [6, 6],
            [7, 5],
            [8, 4],
            [8, 4],
            [7, 5],
            [6, 6],
            [6, 6],
        ];
        for (i, pos) in expected.into_iter().enumerate() {
            if i != 0 {
                mgr.tick(1).unwrap();
            }
            assert_eq!(
                mgr.picture_effect_position(10).unwrap(),
                Some(pos),
                "tick {i}"
            );
        }
    }

    #[test]
    fn delayed_create_move_and_queue_clear_follow_predecrement_semantics() {
        let mut mgr = PictureManager::new(20, 20).unwrap();
        let create = [
            4096,
            100,
            0,
            1,
            1,
            1,
            255,
            5,
            5,
            100,
            0,
            0,
            0x0200_0000,
            2,
            0,
            100,
            100,
            100,
        ];
        let movement = [
            0x10001,
            100,
            0,
            0,
            0,
            1,
            255,
            2,
            -2,
            100,
            0,
            0,
            0x0200_0000,
            2,
            0,
            100,
            100,
            100,
        ];
        mgr.execute(150, &create, &create, "p.png", |_| Ok([2, 2]))
            .unwrap();
        mgr.execute(150, &movement, &movement, "", |_| unreachable!())
            .unwrap();
        mgr.tick(2).unwrap();
        assert!(mgr.picture_exists(100));
        assert_eq!(mgr.picture_dimensions(100), Some([0, 0]));
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

        // Delay reaches 0 on tick 2, fires on tick 3
        mgr.tick(1).unwrap();
        let scene = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(scene.quads.len(), 1);
        // Center (5+2, 5-2) = (7, 3) minus origin (1, 1) -> (6, 2)
        assert_eq!(
            scene.quads[0].geometry,
            QuadGeometry::Rect {
                x: 6.0,
                y: 2.0,
                width: 2.0,
                height: 2.0,
            }
        );
    }

    #[test]
    fn horizontal_strip_and_nine_slice_and_gradient_emit_pure_quads() {
        let mut mgr = PictureManager::new(1280, 720).unwrap();

        // 3-column strip selecting cell 2 (1-based)
        let strip = [0, 1, 0, 3, 1, 2, 255, 0, 0, 100, 0];
        mgr.execute(150, &strip, &strip, "strip.png", |_| Ok([30, 10]))
            .unwrap();
        assert_eq!(mgr.picture_dimensions(1), Some([10, 10]));

        // 9-slice window (7x5 from 3x3 skin)
        let window = [48, 2, 0, 7, 5, 1, 255, 10, 20, 100, 0];
        mgr.execute(150, &window, &window, "win.png", |_| Ok([3, 3]))
            .unwrap();

        // Gradient multiply layer
        let grad = [816, 3, 0, 1280, 720, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &grad, &grad, "<GRADY-555-555>", |_| unreachable!())
            .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        // 1 strip quad + 9 window quads + 1 gradient quad = 11 quads
        assert_eq!(scene.quads.len(), 11);
        assert!((scene.quads[0].uv.u_min - 1.0 / 3.0).abs() < 1e-6);
        assert!((scene.quads[0].uv.u_max - 2.0 / 3.0).abs() < 1e-6);
        assert_eq!(scene.quads[10].blend, BlendMode::Multiply);
        assert!(matches!(scene.quads[10].texture, TextureRef::Gradient(_)));

        // Animate strip 1..=3 every 2 ticks
        let anim = [144, 2, 1, 1, 1, 3, 0, 0];
        mgr.execute(290, &anim, &anim, "", |_| unreachable!())
            .unwrap();
        assert!((mgr.emit_render_scene(vec![]).unwrap().quads[0].uv.u_min - 0.0).abs() < 1e-6);
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert!(
            (mgr.emit_render_scene(vec![]).unwrap().quads[0].uv.u_min - 1.0 / 3.0).abs() < 1e-6
        );
    }

    #[test]
    fn screen_tone_flash_and_transition_state_emitted_cleanly() {
        let mut mgr = PictureManager::new(64, 64).unwrap();
        // Tone 151 to 0% RGB over duration 1 (inclusive -> 2 ticks)
        mgr.execute(151, &[0, 1], &[0, 1], "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().screen_tone,
            [0, 0, 0, 0]
        );
        mgr.tick(1).unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().screen_tone,
            [-128, -128, -128, 0]
        );

        // Configure mask transition (160/161/162)
        mgr.execute(
            160,
            &[2, 0x10000, 4],
            &[2, 0x10000, 4],
            "tr_ink.png",
            |_| Ok([64, 64]),
        )
        .unwrap();
        mgr.execute(161, &[], &[], "", |_| unreachable!()).unwrap();
        mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();
        assert!(mgr.vm_blocked());
        assert_eq!(mgr.take_pending_captures().len(), 1);
        mgr.tick(1).unwrap(); // timer=3, draw_timer=2 -> opacity=127
        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let tr = scene.transition.unwrap();
        assert_eq!(tr.opacity, 127);
        assert!(matches!(tr.kind, TransitionKind::Mask { .. }));

        mgr.tick(3).unwrap();
        assert!(mgr.transition_active());
        mgr.complete_transition_frame();
        assert!(!mgr.transition_active());
        assert!(!mgr.vm_blocked());
    }

    #[test]
    fn manager_state_json_round_trip() {
        let mut mgr = PictureManager::new(320, 240).unwrap();
        let create = [0, 5, 0, 1, 1, 1, 255, 10, 20, 100, 0];
        mgr.execute(150, &create, &create, "Picture/hero.png", |_| Ok([64, 64]))
            .unwrap();
        let json = serde_json::to_string(&mgr).unwrap();
        let restored: PictureManager = serde_json::from_str(&json).unwrap();
        assert_eq!(mgr, restored);
    }

    #[test]
    fn divided_2d_sheet_shapes_free_corners_dynamic_text_and_extended_124_getters() {
        use crate::host::FixedTextMetrics;
        use crate::rich_text::{LayoutOptions, layout_rich_text_lenient};

        let mut mgr = PictureManager::new(640, 480).unwrap();

        // 1. 2D 3x2 divided sheet selecting cell 5 (row=1, col=1) + 290 anim with non-zero args[6]
        let sheet = [0, 1, 0, 3, 2, 5, 200, 10, 20, 150, 0];
        mgr.execute(150, &sheet, &sheet, "sheet.png", |_| Ok([90, 40]))
            .unwrap();
        assert_eq!(mgr.picture_dimensions(1), Some([30, 20]));
        assert_eq!(mgr.picture_scaled_dimensions(1), Some([45, 30]));
        assert_eq!(mgr.picture_opacity(1), Some(200));
        assert_eq!(mgr.picture_scale(1), Some([150, 150]));
        assert_eq!(mgr.picture_pattern_cell(1), Some(5));
        assert_eq!(mgr.picture_text_finished(1), -1);
        assert_eq!(mgr.picture_text_finished(999), -1);
        let s0 = mgr.emit_render_scene(vec![]).unwrap();
        assert!((s0.quads[0].uv.u_min - 1.0 / 3.0).abs() < 1e-6);
        assert!((s0.quads[0].uv.v_min - 0.5).abs() < 1e-6);
        assert!((s0.quads[0].uv.v_max - 1.0).abs() < 1e-6);

        // 290 pattern anim across 2D cells 1..=6 with non-zero args[6]=1 (loop count / repeat arg)
        let anim_2d = [0x90, 1, 1, 1, 1, 6, 1, 0];
        mgr.execute(290, &anim_2d, &anim_2d, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_pattern_cell(1), Some(1));
        for _ in 0..3 {
            mgr.tick(1).unwrap();
        }
        assert_eq!(mgr.picture_pattern_cell(1), Some(4)); // row=1, col=0

        // 2. Procedural shapes (<SQUARE>, <SQUARE><FRAME>, <CIRCLE>, <TRI-UP>, <LINE>) + negative ID
        let shape_sq = [0x30, -5, 0, 40, 20, 1, 255, 10, 10, 100, 0];
        mgr.execute(150, &shape_sq, &shape_sq, "<SQUARE> ", |_| unreachable!())
            .unwrap();
        let shape_frame = [0x30, 2, 0, 40, 20, 1, 255, 50, 10, 100, 0];
        mgr.execute(
            150,
            &shape_frame,
            &shape_frame,
            "<SQUARE><FRAME>",
            |_| unreachable!(),
        )
        .unwrap();
        let shape_tri = [0x30, 3, 0, 30, 30, 1, 255, 100, 10, 100, 0];
        mgr.execute(150, &shape_tri, &shape_tri, "<TRI-UP>", |_| unreachable!())
            .unwrap();
        let shape_circle = [0x30, 4, 0, 24, 24, 1, 255, 140, 10, 100, 0];
        mgr.execute(
            150,
            &shape_circle,
            &shape_circle,
            "<CIRCLE>",
            |_| unreachable!(),
        )
        .unwrap();
        let shape_line = [0x30, 5, 0, 30, 10, 1, 255, 180, 10, 100, 0];
        mgr.execute(150, &shape_line, &shape_line, "<LINE>", |_| unreachable!())
            .unwrap();
        assert!(mgr.picture_exists(-5));
        let s1 = mgr.emit_render_scene(vec![]).unwrap();
        assert!(
            s1.quads
                .iter()
                .any(|q| matches!(q.texture, TextureRef::SolidWhite))
        );
        assert!(
            s1.quads
                .iter()
                .any(|q| matches!(q.geometry, QuadGeometry::FreeCorners(_)))
        );

        // 3. Variant 4 (windowString) 9-slice window
        let win4 = [0x40, 6, 0, 24, 24, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &win4, &win4, "win.png", |_| Ok([9, 9]))
            .unwrap();
        assert_eq!(mgr.picture_dimensions(6), Some([24, 24]));

        // 4. 25-arg free 4-corner deform (0x0400_0000) + raw[12] RGB tint gating & -1_000_000 sentinel
        // WOLF order: TL=(10,20), TR=(110,25), BL=(15,90), BR=(120,95)
        // Expected QuadGeometry::FreeCorners clockwise: [TL, TR, BR, BL]
        let mut free_args = [0i32; 25];
        free_args[0] = 0x0400_0000;
        free_args[1] = 7;
        free_args[3] = 1;
        free_args[4] = 1;
        free_args[5] = 1;
        free_args[6] = 255;
        free_args[7] = 10;
        free_args[8] = 20;
        free_args[9] = 100;
        free_args[12] = 0x0100_0000; // RGB tint bit 0x0200_0000 NOT set -> args[15..=17]=0 ignored!
        free_args[19] = 110;
        free_args[20] = 25;
        free_args[21] = 15;
        free_args[22] = 90;
        free_args[23] = 120;
        free_args[24] = 95;
        mgr.execute(150, &free_args, &free_args, "quad.png", |_| Ok([64, 64]))
            .unwrap();
        let s2 = mgr.emit_render_scene(vec![]).unwrap();
        let free_quad = s2
            .quads
            .iter()
            .find(|q| matches!(&q.texture, TextureRef::ImagePath(p) if p == "quad.png"))
            .unwrap();
        assert_eq!(free_quad.rgb_tint, [0, 0, 0]);
        assert_eq!(
            free_quad.geometry,
            QuadGeometry::FreeCorners([[10.0, 20.0], [110.0, 25.0], [120.0, 95.0], [15.0, 90.0],])
        );

        // Preserve sentinel -1_000_000 on move keeps existing opacity & rotation
        let mut mv = [0i32; 18];
        mv[0] = 1; // op = move
        mv[1] = 1; // pic 1 (opacity 200)
        mv[2] = 4; // duration 4
        mv[6] = -1_000_000;
        mv[7] = 40;
        mv[8] = 50;
        mv[9] = -1_000_000;
        mv[10] = -1_000_000; // rotation preserved
        mv[12] = 0x0200_0000;
        mv[15] = -1_000_000;
        mv[16] = -1_000_000;
        mv[17] = -1_000_000;
        mgr.execute(150, &mv, &mv, "", |_| unreachable!()).unwrap();
        assert_eq!(mgr.picture_remaining_ticks(1), Some(4));
        mgr.tick(4).unwrap();
        assert_eq!(mgr.picture_opacity(1), Some(200));

        // 5. Variant 2 dynamic text picture emits DynamicTextOverlay into RenderScene
        let mut metrics = FixedTextMetrics::default();
        let layout = layout_rich_text_lenient(
            r"\c[2]\EHello",
            LayoutOptions {
                default_font_size: 16,
                progressive: true,
                ..Default::default()
            },
            &mut metrics,
        )
        .unwrap();
        let mut reveal = TextReveal::from_layout(&layout, 30);
        reveal.tick(2); // "He"
        let txt_args = [0x20, 8, 0, 1, 1, 1, 255, 32, 48, 100, 0];
        mgr.execute_text(&txt_args, &txt_args, r"\c[2]\EHello", reveal)
            .unwrap();
        assert_eq!(mgr.picture_text_finished(8), 0);
        let s3 = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(s3.text_overlays.len(), 1);
        assert_eq!(s3.text_overlays[0].picture_id, 8);
        assert_eq!(s3.text_overlays[0].text, "He");
        for _ in 0..6 {
            mgr.tick(1).unwrap();
        }
        assert_eq!(mgr.picture_text_finished(8), 1);
        let s4 = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(s4.text_overlays[0].text, "Hello");
        let first_rev = match &s4
            .quads
            .iter()
            .find(|q| matches!(q.texture, TextureRef::DynamicText { picture_id: 8, .. }))
            .unwrap()
            .texture
        {
            TextureRef::DynamicText { revision, .. } => *revision,
            _ => unreachable!(),
        };

        // Delete picture 8 and recreate a new DynamicText at the SAME picture_id 8:
        // revision must be strictly greater than first_rev (no stale renderer cache collision!).
        let del8 = [2, 8, 0];
        mgr.execute(150, &del8, &del8, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.picture_exists(8));
        let layout2 = layout_rich_text_lenient(
            "World",
            LayoutOptions {
                default_font_size: 16,
                progressive: true,
                ..Default::default()
            },
            &mut metrics,
        )
        .unwrap();
        let mut reveal2 = TextReveal::from_layout(&layout2, 30);
        reveal2.reveal_all();
        mgr.execute_text(&txt_args, &txt_args, "World", reveal2)
            .unwrap();
        let s5 = mgr.emit_render_scene(vec![]).unwrap();
        let recreated_rev = match &s5
            .quads
            .iter()
            .find(|q| matches!(q.texture, TextureRef::DynamicText { picture_id: 8, .. }))
            .unwrap()
            .texture
        {
            TextureRef::DynamicText { revision, .. } => *revision,
            _ => unreachable!(),
        };
        assert!(
            recreated_rev > first_rev,
            "recreated DynamicText revision {recreated_rev} must exceed previous {first_rev}"
        );
        assert_eq!(s5.text_overlays[0].text, "World");
    }

    #[test]
    fn milestone3_290_extended_effects_and_styled_text_overlay() {
        use crate::host::ProportionalTextMetrics;
        use crate::render_scene::DynamicTextRunKind;
        use crate::rich_text::{LayoutOptions, layout_rich_text_lenient};

        let mut mgr = PictureManager::new(640, 480).unwrap();
        let create = [0, 10, 0, 1, 1, 1, 255, 100, 100, 100, 0];
        mgr.execute(150, &create, &create, "card.png", |_| Ok([64, 64]))
            .unwrap();

        // 290 0x60 auto-color-flash + zero reset
        let fx60 = [0x60, 100, 10, 10, 50, 50, 50];
        mgr.execute(290, &fx60, &fx60, "", |_| unreachable!())
            .unwrap();
        let fx60_reset = [0x60, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx60_reset, &fx60_reset, "", |_| unreachable!())
            .unwrap();

        // 290 0x0D0 additive rotation effect (IDA `0x98B5F0`: separate additive rotation tween;
        // `0x100` is Move Picture ID, NOT auto-rotate!)
        let fx0d0 = [0x0D0, 2, 10, 10, 30, 0, 0];
        mgr.execute(290, &fx0d0, &fx0d0, "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(mgr.picture_rotation(10), Some(30));

        // 290 0x160 HSB grayscale + lightness dimming (-255, -100) + 0x170 blur + 0x180 invert + 0x1A0 Level + 0x1B0 conversion reset
        let fx160 = [0x160, 0, 10, 10, 240, -255, -100]; // unwrapped absolute H=240
        mgr.execute(290, &fx160, &fx160, "", |_| unreachable!())
            .unwrap();
        let fx170 = [0x170, 0, 10, 10, 5, 0, 0];
        mgr.execute(290, &fx170, &fx170, "", |_| unreachable!())
            .unwrap();
        let fx180 = [0x180, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx180, &fx180, "", |_| unreachable!())
            .unwrap();
        // IDA `0x98C0B0`: 0x1A0 Level uses `[Min=args[4], Max=args[5], AfterMin=args[6], AfterMax=args[1]]`
        let fx1a0 = [0x1a0, 200, 10, 10, 10, 220, 20];
        mgr.execute(290, &fx1a0, &fx1a0, "", |_| unreachable!())
            .unwrap();
        let filtered = mgr.emit_render_scene(vec![]).unwrap();
        let qf = filtered.quad_filter(&filtered.quads[0]).unwrap();
        assert_eq!(qf.hsb, [240.0, -255.0, -100.0]);
        assert_eq!(qf.blur_radius, 5);
        assert!(filtered.quad_invert(&filtered.quads[0]));
        assert_eq!(
            filtered.quad_level(&filtered.quads[0]),
            Some([10, 220, 20, 200])
        );
        assert_eq!(
            filtered.quad_conversion_ops(&filtered.quads[0]).as_ref(),
            &[
                ConversionFilterOp::HsbAbsolute {
                    hue_deg: 240,
                    sat_delta: -255,
                    bright_delta: -100,
                },
                ConversionFilterOp::GaussianBlur { radius: 5 },
                ConversionFilterOp::Invert,
                ConversionFilterOp::Level {
                    min: 10,
                    max: 220,
                    after_min: 20,
                    after_max: 200,
                },
            ]
        );

        // 0x1B0 resets ONLY conversion filters (HSB, blur, invert, level) and preserves 0x0D0 rotation effect!
        let fx1b0 = [0x1b0, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx1b0, &fx1b0, "", |_| unreachable!())
            .unwrap();
        let restored = mgr.emit_render_scene(vec![]).unwrap();
        assert!(restored.quad_filter(&restored.quads[0]).is_none());
        assert!(!restored.quad_invert(&restored.quads[0]));
        assert!(restored.quad_level(&restored.quads[0]).is_none());
        assert!(restored.quad_conversion_ops(&restored.quads[0]).is_empty());
        assert_eq!(mgr.picture_rotation(10), Some(30));

        // 0x190 stops ALL non-conversion picture effects (resetting 0x0D0 rotation effect to 0)
        let fx190 = [0x190, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx190, &fx190, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_rotation(10), Some(0));

        // Styled DynamicText picture carries structured runs & padded canvas matching DrawQuad
        let mut metrics = ProportionalTextMetrics;
        let palette = [[255, 255, 255], [255, 50, 50]];
        let layout = layout_rich_text_lenient(
            r"\c[1]\E\f[24]ver1.59",
            LayoutOptions {
                default_font_size: 18,
                progressive: false,
                ..Default::default()
            },
            &mut metrics,
        )
        .unwrap();
        let mut reveal = TextReveal::from_layout_styled(&layout, 1_000_000, &palette, 0);
        reveal.reveal_all();
        let txt_args = [0x20, 20, 0, 1, 1, 1, 255, 400, 400, 100, 0];
        mgr.execute_text(&txt_args, &txt_args, r"\c[1]\E\f[24]ver1.59", reveal)
            .unwrap();
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        let ov = sc
            .text_overlays
            .iter()
            .find(|o| o.picture_id == 20)
            .unwrap();
        assert_eq!(ov.text, "ver1.59");
        assert_eq!(ov.font_size, 24);
        assert!(ov.canvas_size[0] >= layout.width + 4);
        assert!(ov.canvas_size[1] >= layout.height + 4);
        assert_eq!(ov.rect[2] as u32, ov.canvas_size[0]);
        assert_eq!(ov.rect[3] as u32, ov.canvas_size[1]);
        assert_eq!(ov.runs.len(), 1);
        assert!(matches!(
            &ov.runs[0].kind,
            DynamicTextRunKind::Text {
                text,
                font_size: 24,
                color_rgb: [255, 50, 50],
                outline_width: 1,
                ..
            } if text == "ver1.59"
        ));
    }

    #[test]
    fn oversized_square_shape_uses_solid_white_without_bitmap_pixel_budget_error() {
        let mut mgr = PictureManager::new(1280, 720).unwrap();
        // `flags = 0x30` (variant 3: generated window / shape), `10_000 x 10_000` = 100M pixels (> 16M)
        let args = [0x30, 1, 0, 10_000, 10_000, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &args, &args, "<SQUARE>", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_dimensions(1), Some([10_000, 10_000]));
        let scene = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(scene.quads.len(), 1);
        assert_eq!(scene.quads[0].texture, TextureRef::SolidWhite);
        assert!(matches!(
            scene.quads[0].geometry,
            QuadGeometry::Rect { width, height, .. }
                if (width - 10_000.0).abs() < 0.01 && (height - 10_000.0).abs() < 0.01
        ));

        // Animated opening 9-slice window smaller than `2 * corner` collapses to 4 corner quads
        // cleanly without negative widths or panics.
        let win_args = [0x30, 2, 0, 12, 10, 1, 255, 50, 60, 100, 0];
        mgr.execute(150, &win_args, &win_args, "Window.png", |_| Ok([48, 48]))
            .unwrap();
        let sc2 = mgr.emit_render_scene(vec![]).unwrap();
        let win_quads: Vec<_> = sc2
            .quads
            .iter()
            .filter(|q| q.texture == TextureRef::ImagePath("Window.png".into()))
            .collect();
        assert_eq!(win_quads.len(), 4);
        assert!(win_quads.iter().all(|q| matches!(
            q.geometry,
            QuadGeometry::Rect { width, height, .. } if width > 0.0 && height > 0.0
        )));

        // 290 Character effects (`0x321`/`0x331`/`0x51`), Map effects (`0x102`/`0xa2`),
        // and extended screen mask modes (`0x73`/`0x83`) accepted cleanly.
        for args in [
            [0x321, 0, -2, 0, 0, 0, 0],
            [0x331, 0, -2, 0, 1, 0, 0],
            [0x51, 0, -2, 0, 16, 0, 0],
            [0x102, 0, 0, 0, -50, 20, -50],
            [0xa2, 0, 0, 0, 0, 0, 0],
            [0x73, 0, 10, 10, 0, 0, 0],
            [0x83, 0, 0, 9999, 0, 0, 0],
        ] {
            mgr.execute(290, &args, &args, "CharaChip/aki.png", |_| unreachable!())
                .unwrap();
        }

        // 150 Move (`operation == 1`) on absent or already-deleted/tombstoned picture is a safe no-op
        let create_p1 = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        let delete_p1 = [2, 1, 0];
        let move_p1 = [1, 1, 10, 0, 0, 1, 128, 10, 20, 100, 0];
        let move_absent = [1, 999, 10, 0, 0, 1, 128, 10, 20, 100, 0];
        mgr.execute(150, &create_p1, &create_p1, "p.png", |_| Ok([16, 16]))
            .unwrap();
        mgr.execute(150, &delete_p1, &delete_p1, "", |_| unreachable!())
            .unwrap();
        // Before `tick()` collects tombstone, `entry.deleted()` is true — move must be a clean no-op!
        assert_eq!(
            mgr.execute(150, &move_p1, &move_p1, "", |_| unreachable!())
                .unwrap(),
            MediaOutcome::Applied
        );
        assert_eq!(
            mgr.execute(150, &move_absent, &move_absent, "", |_| unreachable!())
                .unwrap(),
            MediaOutcome::Applied
        );

        // Picture pointer hit-test (`124 0x4000` selector 8): centered anchor & transparent hitbox
        let create_hitbox = [0x1000, 50, 0, 1, 1, 1, 0, 100, 200, 100, 0]; // center anchor, opacity 0!
        mgr.execute(150, &create_hitbox, &create_hitbox, "btn.png", |_| {
            Ok([40, 20])
        })
        .unwrap();
        assert!(mgr.picture_contains_point(50, [100.0, 200.0]));
        assert!(mgr.picture_contains_point(50, [81.0, 191.0]));
        assert!(!mgr.picture_contains_point(50, [79.0, 200.0]));
        assert!(!mgr.picture_contains_point(79, [100.0, 200.0]));

        // 150 out-of-range opacity/scale/rotation clamp cleanly instead of aborting VM (Drago Noka)
        let clamped = [0, 51, 0, 1, 1, 1, 310, 10, 20, 2500, 72_900];
        mgr.execute(150, &clamped, &clamped, "zoom.png", |_| Ok([64, 64]))
            .unwrap();
        assert_eq!(mgr.picture_opacity(51), Some(255));
        assert_eq!(mgr.picture_scale(51), Some([2500, 2500]));
        assert_eq!(mgr.picture_rotation(51), Some(900));
        let neg_op = [
            1, 51, 0, 0, 0, 1, -40, -1_000_000, -1_000_000, -1_000_000, -1_000_000,
        ];
        mgr.execute(150, &neg_op, &neg_op, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_opacity(51), Some(0));
        assert_eq!(mgr.picture_scale(51), Some([2500, 2500])); // sentinel preserved!
        assert_eq!(mgr.picture_rotation(51), Some(900)); // sentinel preserved!
    }

    #[test]
    fn cat0_and_cat2_290_full_coverage_hsb_blur_reset_and_map_zoom_zero() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        // Divided 3x2 sheet picture 10
        let create = [0, 10, 0, 3, 2, 1, 255, 100, 100, 100, 0];
        mgr.execute(150, &create, &create, "sheet.png", |_| Ok([96, 64]))
            .unwrap();

        // Start pattern loop (0x90), swing (0x30), additive rotation (0x0D0 over 4 ticks), offset (0x20),
        // scale (0xc0), opacity (0xe0), and instant conversion filters: HSB (0x160), blur (0x170), Level (0x1a0).
        // IDA `sub_98C0B0`: `0x150`/`0x160`/`0x170`/`0x180`/`0x1A0`/`0x1B0` are instant (`dur` ignored).
        for args in [
            [0x90, 1, 10, 10, 1, 6, 0],
            [0x30, 2, 10, 10, 8, 0, 10],
            [0xd0, 4, 10, 10, 40, 0, 0],
            [0x20, 0, 10, 10, 12, -4, 0],
            [0xc0, 0, 10, 10, 150, 150, 0],
            [0xe0, 0, 10, 10, -20, 0, 0],
            [0x160, 4, 10, 10, 210, -255, -100],
            [0x170, 0, 10, 10, 25, 0, 0],      // clamps to 16
            [0x1a0, 200, 10, 10, 16, 240, 32], // Level: [Min=16, Max=240, AfterMin=32, AfterMax=200]
        ] {
            mgr.execute(290, &args, &args, "", |_| unreachable!())
                .unwrap();
        }
        // Conversion filters are instant (visible before ticking); 0x0D0 tweens over 4 ticks:
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        let mid = mgr.emit_render_scene(vec![]).unwrap();
        let qf_mid = mid.quad_filter(&mid.quads[0]).unwrap();
        assert_eq!(qf_mid.hsb, [210.0, -255.0, -100.0]);
        assert_eq!(qf_mid.blur_radius, 16);
        assert_eq!(mid.quad_level(&mid.quads[0]), Some([16, 240, 32, 200]));
        assert_eq!(mgr.picture_rotation(10), Some(20));

        // Finish 0x0D0 rotation tween
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(mgr.picture_rotation(10), Some(40));
        assert!(mgr.picture_pattern_cell(10).unwrap() > 1);

        // 0x1b0 clears ONLY conversion filters (hsb, blur, level), keeping pattern anim/swing/0x0D0!
        let cell_before = mgr.picture_pattern_cell(10).unwrap();
        let fx1b0 = [0x1b0, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx1b0, &fx1b0, "", |_| unreachable!())
            .unwrap();
        let after_1b0 = mgr.emit_render_scene(vec![]).unwrap();
        assert!(after_1b0.quad_filter(&after_1b0.quads[0]).is_none());
        assert!(after_1b0.quad_level(&after_1b0.quads[0]).is_none());
        mgr.tick(1).unwrap();
        assert_ne!(mgr.picture_pattern_cell(10).unwrap(), cell_before);
        assert_eq!(mgr.picture_rotation(10), Some(40));

        // 0x190 stops ALL non-conversion picture effects (pattern anim, swing, offset, scale, opacity, 0x0D0)
        let fx190 = [0x190, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx190, &fx190, "", |_| unreachable!())
            .unwrap();
        let cell_stopped = mgr.picture_pattern_cell(10).unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(mgr.picture_pattern_cell(10).unwrap(), cell_stopped);
        assert_eq!(mgr.picture_rotation(10), Some(0));
        assert_eq!(mgr.picture_effect_position(10).unwrap(), Some([100, 100]));
        assert_eq!(mgr.picture_opacity(10), Some(255));

        // Cat 2 Map 0x02 zoom == 0 shrinks map cleanly to 0% (no rewrite to 100%);
        // same-tick `0` followed by `100` (`CE#89[293..294]`) resets cleanly to neutral (`None`).
        let zoom_in = [0x02, 0, 0, 0, 320, 240, 200];
        mgr.execute(290, &zoom_in, &zoom_in, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().scene_zoom,
            Some(SceneZoom {
                center: [320.0, 240.0],
                scale_percent: 200.0
            })
        );
        let zoom_zero = [0x02, 0, 0, 0, 320, 240, 0];
        mgr.execute(290, &zoom_zero, &zoom_zero, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().scene_zoom,
            Some(SceneZoom {
                center: [320.0, 240.0],
                scale_percent: 0.0
            })
        );
        let zoom_reset = [0x02, 0, 0, 0, 320, 240, 100];
        mgr.execute(290, &zoom_reset, &zoom_reset, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.emit_render_scene(vec![]).unwrap().scene_zoom, None);

        // Tweened `100% -> 0%` shrink (`Drago Noka` `CE#405[280]`) and `0% -> 100%` grow (`CE#405[422..423]`)
        let shrink = [0x02, 4, 0, 0, 640, 360, 0];
        mgr.execute(290, &shrink, &shrink, "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        let mid_zoom = mgr.emit_render_scene(vec![]).unwrap().scene_zoom.unwrap();
        assert!((mid_zoom.scale_percent - 50.0).abs() < 0.01);
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        let end_zoom = mgr.emit_render_scene(vec![]).unwrap().scene_zoom.unwrap();
        assert_eq!(end_zoom.scale_percent, 0.0);
        let grow = [0x02, 4, 0, 0, 640, 360, 100];
        mgr.execute(290, &grow, &grow, "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        let grow_mid = mgr.emit_render_scene(vec![]).unwrap().scene_zoom.unwrap();
        assert!((grow_mid.scale_percent - 50.0).abs() < 0.01);
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(mgr.emit_render_scene(vec![]).unwrap().scene_zoom, None);

        // Cat 2 Map 0xB2 (map relative HSB), 0xC2 (map hue-lock), 0xD2 (map blur),
        // 0x102 (screen relative HSB), 0x112 (screen hue-lock), 0x122 (screen blur), and 0xA2 (instant reset)
        let map_hsb = [0xB2, 0, 0, 0, -50, 20, -50];
        mgr.execute(290, &map_hsb, &map_hsb, "", |_| unreachable!())
            .unwrap();
        let map_blur = [0xD2, 0, 0, 0, 6, 0, 0];
        mgr.execute(290, &map_blur, &map_blur, "", |_| unreachable!())
            .unwrap();
        let screen_hsb = [0x112, 4, 0, 0, 0, 50, 100];
        mgr.execute(290, &screen_hsb, &screen_hsb, "", |_| unreachable!())
            .unwrap();
        let screen_blur = [0x122, 4, 0, 0, 8, 0, 0];
        mgr.execute(290, &screen_blur, &screen_blur, "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        let sc_hsb = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc_hsb.map_hsb_filter, [-50.0, 20.0, -50.0]);
        assert!(!sc_hsb.map_hsb_hue_lock);
        assert_eq!(sc_hsb.map_blur_radius, 6);
        assert!(sc_hsb.screen_hsb_hue_lock);
        assert!((sc_hsb.screen_hsb_filter[1] - 25.0).abs() < 1e-4);
        assert!((sc_hsb.screen_hsb_filter[2] - 50.0).abs() < 1e-4);
        assert_eq!(sc_hsb.screen_blur_radius, 4);

        // 0xC2 map HueLock at (0,0,0) stays active (colorizes map red); 0x102 screen Relative overwrites HueLock!
        let map_hlock_zero = [0xC2, 0, 0, 0, 0, 0, 0];
        mgr.execute(
            290,
            &map_hlock_zero,
            &map_hlock_zero,
            "",
            |_| unreachable!(),
        )
        .unwrap();
        let screen_rel_zero = [0x102, 0, 0, 0, 0, 0, 0];
        mgr.execute(
            290,
            &screen_rel_zero,
            &screen_rel_zero,
            "",
            |_| unreachable!(),
        )
        .unwrap();
        let sc_modes = mgr.emit_render_scene(vec![]).unwrap();
        assert!(sc_modes.has_map_hsb_filter() && sc_modes.map_hsb_hue_lock);
        assert!(!sc_modes.has_screen_hsb_filter() && !sc_modes.screen_hsb_hue_lock);

        // 0xA2 ignores duration and instantly resets ALL map & screen HSB + blur!
        let reset_a2 = [0xA2, 30, 0, 0, 0, 0, 0];
        mgr.execute(290, &reset_a2, &reset_a2, "", |_| unreachable!())
            .unwrap();
        let sc_reset = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc_reset.map_hsb_filter, [0.0, 0.0, 0.0]);
        assert!(!sc_reset.map_hsb_hue_lock);
        assert_eq!(sc_reset.map_blur_radius, 0);
        assert_eq!(sc_reset.screen_hsb_filter, [0.0, 0.0, 0.0]);
        assert!(!sc_reset.screen_hsb_hue_lock);
        assert_eq!(sc_reset.screen_blur_radius, 0);

        // Picture 0x160 (HueType=1) at (0,0,0) is active; 0x150 (HueType=0) at (0,0,0) deactivates;
        // 0x1B0 clears HueType=1 as well.
        let pic_hlock = [0x160, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &pic_hlock, &pic_hlock, "", |_| unreachable!())
            .unwrap();
        let sc_pic_hl = mgr.emit_render_scene(vec![]).unwrap();
        assert!(sc_pic_hl.quad_hsb_hue_lock(&sc_pic_hl.quads[0]));
        assert!(sc_pic_hl.quad_filter(&sc_pic_hl.quads[0]).is_some());
        let fx1b0_again = [0x1b0, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &fx1b0_again, &fx1b0_again, "", |_| unreachable!())
            .unwrap();
        let sc_pic_cleared = mgr.emit_render_scene(vec![]).unwrap();
        assert!(!sc_pic_cleared.quad_hsb_hue_lock(&sc_pic_cleared.quads[0]));
        assert!(
            sc_pic_cleared
                .quad_filter(&sc_pic_cleared.quads[0])
                .is_none()
        );

        // Checkpoint compatibility (`#316`): PictureManager JSON without hue_lock / map_blur_filter / screen_blur_filter
        let mut mgr_val = serde_json::to_value(&mgr).unwrap();
        let obj = mgr_val.as_object_mut().unwrap();
        obj.remove("map_blur_filter");
        obj.remove("screen_blur_filter");
        obj.get_mut("map_hsb_filter")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("hue_lock");
        obj.get_mut("screen_hsb_filter")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("hue_lock");
        let legacy_mgr: PictureManager = serde_json::from_value(mgr_val).unwrap();
        let legacy_sc = legacy_mgr.emit_render_scene(vec![]).unwrap();
        assert!(!legacy_sc.map_hsb_hue_lock && !legacy_sc.screen_hsb_hue_lock);
        assert_eq!(legacy_sc.map_blur_radius, 0);
        assert_eq!(legacy_sc.screen_blur_radius, 0);

        // Cat 3 ScreenMask 0x73/0x83 must NOT toggle picture.masked (only 0x13/0x23 toggle pictures)
        let mask_73 = [0x73, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &mask_73, &mask_73, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.emit_render_scene(vec![]).unwrap().quads[0].masked);
        let mask_13 = [0x13, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &mask_13, &mask_13, "", |_| unreachable!())
            .unwrap();
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads[0].masked);
        let mask_83 = [0x83, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &mask_83, &mask_83, "", |_| unreachable!())
            .unwrap();
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads[0].masked); // unaffected by 0x83!
        let mask_23 = [0x23, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &mask_23, &mask_23, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.emit_render_scene(vec![]).unwrap().quads[0].masked);
    }

    #[test]
    fn screenshot_respects_base_screen_scale_for_hd_2x_50_percent_draws() {
        // Default 1x viewport: <SCREENSHOT> at 100% covers full 640x360.
        let mut mgr1x = PictureManager::new(640, 360).unwrap();
        assert_eq!(mgr1x.base_screen_scale(), 1);
        let ss100 = [0, 100, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr1x
            .execute(150, &ss100, &ss100, "<SCREENSHOT>", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr1x.picture_dimensions(100), Some([640, 360]));
        let scene1x = mgr1x.emit_render_scene(vec![]).unwrap();
        assert_eq!(
            scene1x.quads[0].geometry,
            QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 360.0,
            }
        );

        // HD 2x base_screen_scale (e.g. WOLF 3.17 640x360 [2倍] = 1280x720):
        // <SCREENSHOT> created at 50% covers full 640x360 logical viewport 1:1.
        let mut mgr2x = PictureManager::new(640, 360).unwrap();
        mgr2x.set_base_screen_scale(2);
        assert_eq!(mgr2x.base_screen_scale(), 2);
        let ss50 = [0, 91_000, 0, 1, 1, 1, 255, 0, 0, 50, 0];
        mgr2x
            .execute(150, &ss50, &ss50, "<SCREENSHOT>", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr2x.picture_dimensions(91_000), Some([1280, 720]));
        let darken = [
            4_267_777, 91_000, 0, 0, 0, -1_000_000, -1_000_000, 0, 0, -1_000_000, -1_000_000, 0,
            33_554_432, 0, 0, 30, 30, 30,
        ];
        mgr2x
            .execute(150, &darken, &darken, "", |_| unreachable!())
            .unwrap();
        let blur = [0x170, 0, 91_000, 91_000, 5, 0, 0];
        mgr2x
            .execute(290, &blur, &blur, "", |_| unreachable!())
            .unwrap();

        let scene2x = mgr2x.emit_render_scene(vec![]).unwrap();
        assert_eq!(scene2x.quads.len(), 1);
        assert_eq!(
            scene2x.quads[0].geometry,
            QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 360.0,
            }
        );
        assert_eq!(scene2x.quads[0].rgb_tint, [-178, -178, -178]);
        assert_eq!(
            scene2x.quad_filter(&scene2x.quads[0]).unwrap().blur_radius,
            5
        );
    }

    #[test]
    fn milestone6_move_rgb_reset_vs_keep_and_delayed_delete_recreated_target() {
        let mut mgr = PictureManager::new(640, 480).unwrap();

        // Create picture 10 at neutral tint [0, 0, 0]
        let create = [0, 10, 0, 1, 1, 1, 255, 100, 100, 100, 0];
        mgr.execute(150, &create, &create, "Picture/opt.png", |_| Ok([64, 24]))
            .unwrap();

        // 1. Move with `arg12 = 0x0200_0000` sets explicit red tint [150, 0, 0] -> [+127, -255, -255]
        let set_red = [
            0x0041_0f21,
            10,
            0,
            0,
            0,
            -1_000_000,
            -1_000_000,
            0,
            0,
            -1_000_000,
            -1_000_000,
            0,
            0x0200_0000,
            0,
            0,
            150,
            0,
            0,
        ];
        mgr.execute(150, &set_red, &set_red, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().quads[0].rgb_tint,
            [127, -254, -254]
        );

        // 2. Move with `arg12 = 0x0100_0000` ("同値" keep-RGB bit) preserves red tint while moving
        let keep_rgb = [
            0x0041_0f01,
            10,
            0,
            0,
            0,
            -1_000_000,
            200,
            0,
            0,
            -1_000_000,
            -1_000_000,
            0,
            0x0100_0000,
        ];
        mgr.execute(150, &keep_rgb, &keep_rgb, "", |_| unreachable!())
            .unwrap();
        let sc_kept = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc_kept.quads[0].rgb_tint, [127, -254, -254]);
        assert_eq!(sc_kept.quads[0].opacity, 200);

        // 3. Standard 11-arg Move (`arg12 = 0`, no keep-RGB bit) resets tint back to neutral [0, 0, 0]
        let reset_white = [
            0x0041_0f01,
            10,
            0,
            0,
            0,
            -1_000_000,
            -1_000_000,
            0,
            0,
            -1_000_000,
            -1_000_000,
        ];
        mgr.execute(150, &reset_white, &reset_white, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().quads[0].rgb_tint,
            [0, 0, 0]
        );

        // 4. Delayed `150 op=2` delete enqueued BEFORE picture 93000 exists must still delete
        //    picture 93000 if it gets created during the delay window!
        let del_delayed = [2, 93_000, 0, 1];
        mgr.execute(150, &del_delayed, &del_delayed, "", |_| unreachable!())
            .unwrap();
        let create_93k = [0, 93_000, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &create_93k, &create_93k, "Picture/pt.png", |_| {
            Ok([80, 20])
        })
        .unwrap();
        assert!(mgr.picture_exists(93_000));
        // Pre-decrement semantics: tick 1 drops delay 1->0, tick 2 fires queued delete!
        mgr.tick(1).unwrap();
        assert!(mgr.picture_exists(93_000));
        mgr.tick(1).unwrap();
        assert!(
            !mgr.picture_exists(93_000),
            "delayed op=2 delete must remove recreated picture"
        );

        // 5. Delayed range delete (`0x0100_0002`) also fires on pictures created during delay,
        //    and `150 op=3` cancels queued range deletes cleanly.
        let del_range = [0x0100_0002, 93_100, 0, 1, 0, 93_102];
        mgr.execute(150, &del_range, &del_range, "", |_| unreachable!())
            .unwrap();
        let create_93101 = [0, 93_101, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &create_93101, &create_93101, "Picture/r.png", |_| {
            Ok([10, 10])
        })
        .unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert!(!mgr.picture_exists(93_101));

        // Enqueue another delayed range delete and cancel it via op=3 before it fires
        mgr.execute(150, &del_range, &del_range, "", |_| unreachable!())
            .unwrap();
        mgr.execute(150, &create_93101, &create_93101, "Picture/r.png", |_| {
            Ok([10, 10])
        })
        .unwrap();
        let cancel_q = [3, 93_101];
        mgr.execute(150, &cancel_q, &cancel_q, "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert!(mgr.picture_exists(93_101));
    }

    #[test]
    fn wave2_non_divisible_nine_slice_emits_exact_integer_corner_uvs_and_collapses_tiny_skins() {
        let mut mgr = PictureManager::new(640, 360).unwrap();
        // 1. 640x360 non-3-divisible fullscreen effect skin (e.g. `Effect/Eff_hiiro.png`):
        //    cw = 640/3 = 213, ch = 360/3 = 120 -> u_steps = [0, 213/640, 427/640, 1].
        let args_hd = [0x30, 10, 0, 640, 360, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &args_hd, &args_hd, "Effect/Eff_hiiro.png", |_| {
            Ok([640, 360])
        })
        .unwrap();
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc.quads.len(), 9);
        // Native `imouto_game.exe` draw order `0,2,6,8,3,5,1,4,7`:
        // quads[0]=TL(0), quads[1]=TR(2), quads[6]=TM(1).
        assert!((sc.quads[0].uv.u_max - 213.0 / 640.0).abs() < 1e-6);
        assert!((sc.quads[6].uv.u_min - 213.0 / 640.0).abs() < 1e-6);
        assert!((sc.quads[6].uv.u_max - 427.0 / 640.0).abs() < 1e-6);
        assert!((sc.quads[1].uv.u_min - 427.0 / 640.0).abs() < 1e-6);
        assert!((sc.quads[0].uv.v_max - 120.0 / 360.0).abs() < 1e-6);

        // 2. Tiny 2x2 skin: cw = 0, ch = 0 -> corners collapse cleanly to 1 full-UV quad (no fault!)
        let mut mgr2 = PictureManager::new(320, 240).unwrap();
        let args_tiny = [0x30, 11, 0, 64, 32, 1, 255, 10, 20, 100, 0];
        mgr2.execute(150, &args_tiny, &args_tiny, "tiny.png", |_| Ok([2, 2]))
            .unwrap();
        let sc2 = mgr2.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc2.quads.len(), 1);
        assert_eq!(sc2.quads[0].uv, UvRect::FULL);

        // 3. Wave 8 (`Imouto! Life` `imouto_game.exe 0x491957..0x492194`): short window (`h < 2*ch`)
        //    keeps unclamped corner height `ch = 24` on a `3x72` skin inside a `92x30` window,
        //    skipping middle vertical strips (`row=1`) and drawing bottom slices `[486..510]` AFTER
        //    top slices `[480..504]` so bottom overlaps top cleanly with zero 9px gap.
        let mut mgr3 = PictureManager::new(1024, 576).unwrap();
        let args_short = [0x30, 12, 0, 92, 30, 1, 255, 222, 480, 100, 0];
        mgr3.execute(150, &args_short, &args_short, "name_base.png", |_| {
            Ok([3, 72])
        })
        .unwrap();
        let sc3 = mgr3.emit_render_scene(vec![]).unwrap();
        assert_eq!(
            sc3.quads.len(),
            6,
            "middle vertical row must be skipped when h < 2*ch"
        );
        // Verify bottom-mid (last quad in `0,2,6,8,3,5,1,4,7`) covers exact y=486..510 (height=24)
        let last = sc3.quads.last().unwrap();
        assert!((last.uv.v_min - 2.0 / 3.0).abs() < 1e-6);
        assert!((last.uv.v_max - 1.0).abs() < 1e-6);
        match last.geometry {
            QuadGeometry::Rect {
                x,
                y,
                width,
                height,
            } => {
                assert!((x - 223.0).abs() < 1e-4);
                assert!((y - 486.0).abs() < 1e-4);
                assert!((width - 90.0).abs() < 1e-4);
                assert!((height - 24.0).abs() < 1e-4);
            }
            _ => panic!("expected rect geometry"),
        }
    }

    #[test]
    fn wave7_transitions_161_freeze_130_mode2_162_dur1_290_delay_150_move_and_legacy_serde() {
        // 1. `161` freeze emits captured TransitionState at opacity=255 while `!transition_active()`.
        let mut mgr = PictureManager::new(320, 240).unwrap();
        mgr.execute(160, &[-1, 3], &[-1, 3], "", |_| unreachable!())
            .unwrap();
        mgr.execute(161, &[], &[], "", |_| unreachable!()).unwrap();
        assert!(!mgr.transition_active());
        assert!(mgr.transition_blocks_player_control());
        let frozen = mgr.emit_render_scene(vec![]).unwrap();
        let tr_frozen = frozen
            .transition
            .expect("161 must freeze screen before 162");
        assert_eq!(tr_frozen.opacity, 255);
        assert!(matches!(tr_frozen.kind, TransitionKind::Fade));
        assert_eq!(mgr.take_pending_captures().len(), 1);

        // `map_transition(0)` (mode 0) is a no-op returning `Ok(true)` without clearing `161` capture!
        assert!(mgr.map_transition(0).unwrap());
        assert!(!mgr.transition_active());
        assert!(mgr.emit_render_scene(vec![]).unwrap().transition.is_some());

        // `162` consumes the prepared capture and completes cleanly.
        mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();
        assert!(mgr.transition_active());
        for _ in 0..3 {
            mgr.tick(1).unwrap();
            let _ = mgr.emit_render_scene(vec![]).unwrap();
            mgr.complete_transition_frame();
        }
        assert!(!mgr.transition_active());

        // 2. `162` with `duration == 1` renders 1 visible transition frame before clearing on Tick 1.
        mgr.execute(160, &[-1, 1], &[-1, 1], "", |_| unreachable!())
            .unwrap();
        mgr.execute(162, &[], &[], "", |_| unreachable!()).unwrap();
        mgr.tick(1).unwrap();
        let dur1_scene = mgr.emit_render_scene(vec![]).unwrap();
        assert!(
            dur1_scene.transition.is_some(),
            "duration == 1 must still emit 1 visible transition frame"
        );
        mgr.complete_transition_frame();
        assert!(!mgr.transition_active());

        // 3. `130` mode 2 (`flags = 32`) runs 2-phase black fade (Phase 1 fade-out -> handoff black
        //    -> Phase 2 black ScreenOverlay fade-in) with ZERO unmasked destination flash!
        mgr.execute(160, &[-1, 2], &[-1, 2], "", |_| unreachable!())
            .unwrap();
        assert!(mgr.map_transition(32).unwrap());
        assert!(mgr.vm_blocked());
        assert!(!mgr.map_transition(16).unwrap()); // blocked while active
        // Phase 1 Tick 1 (`draw_timer = 0`, black_backdrop = true)
        mgr.tick(1).unwrap();
        let p1_t1 = mgr.emit_render_scene(vec![]).unwrap();
        assert!(p1_t1.transition.as_ref().is_some_and(|t| t.black_backdrop));
        mgr.complete_transition_frame();
        assert!(mgr.vm_blocked());
        // Phase 1 Tick 2 (`draw_timer = -1`): handoff frame emits full black ScreenOverlay (opacity 255)
        mgr.tick(1).unwrap();
        let p1_handoff = mgr.emit_render_scene(vec![]).unwrap();
        assert!(
            p1_handoff
                .quads
                .iter()
                .any(|q| { q.layer == RenderLayer::ScreenOverlay(i32::MAX) && q.opacity == 255 })
        );
        mgr.complete_transition_frame();
        assert!(mgr.transition_active());
        assert!(mgr.vm_blocked());
        // Phase 2 Tick 1 (`draw_timer = 0`) & Tick 2 (`draw_timer = -1`) -> completes cleanly!
        mgr.tick(1).unwrap();
        let _ = mgr.emit_render_scene(vec![]).unwrap();
        mgr.complete_transition_frame();
        mgr.tick(1).unwrap();
        let p2_done = mgr.emit_render_scene(vec![]).unwrap();
        assert!(p2_done.transition.is_none());
        mgr.complete_transition_frame();
        assert!(!mgr.transition_active());
        assert!(!mgr.vm_blocked());

        // 4. `290` `delay > 0` preserves `[first, last]` range for pictures created AFTER enqueue,
        //    and `150` queue-clear (`op=3`) cancels overlapping ranged `290` commands.
        let mut mgr2 = PictureManager::new(320, 240).unwrap();
        // Enqueue delayed `290` opacity effect (`0xe0`) on range `10..=12` BEFORE pic 11 exists!
        let eff_290 = [0xe0, 0, 10, 12, -100, 0, 0, 2];
        mgr2.execute(290, &eff_290, &eff_290, "", |_| unreachable!())
            .unwrap();
        // Create pic 11 immediately (opacity 255) -> after 3 ticks delayed `290` drops opacity by 100!
        let create_11 = [0, 11, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr2.execute(150, &create_11, &create_11, "a.png", |_| Ok([10, 10]))
            .unwrap();
        mgr2.tick(1).unwrap();
        mgr2.tick(1).unwrap();
        assert_eq!(mgr2.picture_opacity(11), Some(255));
        mgr2.tick(1).unwrap();
        assert_eq!(mgr2.picture_opacity(11), Some(155));

        // Verify `150 op=3` queue clear cancels overlapping ranged `290`!
        let eff_290_b = [0xe0, 0, 20, 25, -200, 0, 0, 2];
        mgr2.execute(290, &eff_290_b, &eff_290_b, "", |_| unreachable!())
            .unwrap();
        let create_22 = [0, 22, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr2.execute(150, &create_22, &create_22, "b.png", |_| Ok([10, 10]))
            .unwrap();
        mgr2.execute(150, &[3, 22], &[3, 22], "", |_| unreachable!())
            .unwrap();
        for _ in 0..4 {
            mgr2.tick(1).unwrap();
        }
        assert_eq!(mgr2.picture_opacity(22), Some(255));

        // 5. `150 op=1` absolute move on `map_relative` picture adds `camera_offset` ONLY on
        //    non-sentinel axes (never double-adding `-1_000_000` kept axes).
        mgr2.set_camera_offset([100, 200]);
        let create_mr = [0x0200_0000, 30, 0, 1, 1, 1, 255, 10, 20, 100, 0];
        mgr2.execute(150, &create_mr, &create_mr, "m.png", |_| Ok([8, 8]))
            .unwrap();
        assert_eq!(mgr2.picture_position(30).unwrap(), Some([10, 20]));
        mgr2.set_camera_offset([150, 250]);
        // Move X to screen 40, keep Y (`-1_000_000`) -> screen X=40, screen Y=(220-250)=-30!
        let move_mr = [1, 30, 0, 0, 0, 1, 255, 40, -1_000_000, 100, 0];
        mgr2.execute(150, &move_mr, &move_mr, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr2.picture_position(30).unwrap(), Some([40, -30]));

        // 6. `150 op=1` (`delay == 0`) on a `pending: true` stub defers cleanly after the queued create.
        mgr2.set_camera_offset([0, 0]);
        let delayed_create = [0, 40, 0, 1, 1, 1, 255, 10, 15, 100, 0, 0, 0, 2, 0];
        mgr2.execute(150, &delayed_create, &delayed_create, "p.png", |_| {
            Ok([8, 8])
        })
        .unwrap();
        let immediate_move = [0x10001, 40, 0, 0, 0, 1, 255, 5, -5, 100, 0];
        mgr2.execute(
            150,
            &immediate_move,
            &immediate_move,
            "",
            |_| unreachable!(),
        )
        .unwrap();
        mgr2.tick(2).unwrap();
        assert_eq!(mgr2.picture_dimensions(40), Some([0, 0])); // still pending
        mgr2.tick(1).unwrap();
        assert_eq!(mgr2.picture_dimensions(40), Some([8, 8]));
        assert_eq!(mgr2.picture_position(40).unwrap(), Some([15, 10]));

        // 7. `#316` legacy JSON without `fade_in_from_black` on `TransitionSlot`.
        let mut mgr_json = serde_json::to_value(&mgr).unwrap();
        mgr_json["transition"]
            .as_object_mut()
            .unwrap()
            .remove("fade_in_from_black");
        let restored: PictureManager = serde_json::from_value(mgr_json).unwrap();
        assert!(!restored.transition_active());
    }

    #[test]
    fn wave9_opcode_150_ranged_show_creates_all_ids_in_span_and_enforces_limit() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        // Pre-create picture #2 with custom scale=150 so `-1_000_000` (scale_mode=4) preserves it
        // independently while newly created IDs 1, 3, 4 default to 100.
        let seed_2 = [0, 2, 0, 1, 1, 1, 255, 10, 20, 150, 0];
        mgr.execute(150, &seed_2, &seed_2, "Picture/seed.png", |_| Ok([64, 64]))
            .unwrap();

        // Exact real-world pattern (`0x0140_0000`: range=1, scale_mode=4, op=0 Show, id=1..=4,
        // color_mode=0x0200_0000, RGB=(100,100,100)).
        let ranged_show = [
            0x0140_0000,
            1,
            0,
            1,
            1,
            1,
            255,
            360,
            88,
            -1_000_000,
            0,
            0,
            0x0200_0000,
            0,
            4,
            100,
            100,
            100,
        ];
        mgr.execute(150, &ranged_show, &ranged_show, "Picture/wall.png", |_| {
            Ok([128, 96])
        })
        .unwrap();

        for pic_id in 1..=4 {
            assert_eq!(mgr.picture_dimensions(pic_id), Some([128, 96]));
            assert_eq!(mgr.picture_position(pic_id).unwrap(), Some([360, 88]));
            assert_eq!(mgr.picture_opacity(pic_id), Some(255));
        }
        assert_eq!(mgr.pictures.get(&1).unwrap().to.scale, 100);
        assert_eq!(mgr.pictures.get(&2).unwrap().to.scale, 150);
        assert_eq!(mgr.pictures.get(&3).unwrap().to.scale, 100);
        assert_eq!(mgr.pictures.get(&4).unwrap().to.scale, 100);

        // Span exceeding `MAX_PICTURES` returns `LimitExceeded` cleanly.
        let mut huge = ranged_show;
        huge[1] = 1;
        huge[14] = (MAX_PICTURES as i32) + 10;
        let err = mgr
            .execute(150, &huge, &huge, "Picture/wall.png", |_| Ok([16, 16]))
            .unwrap_err();
        assert!(matches!(err, PictureError::LimitExceeded(_)));
    }

    #[test]
    fn wave10_290_scale_effect_zero_negative_flip_and_bounds_clamping() {
        let mut mgr = PictureManager::new(1280, 720).unwrap();
        // Centered dialog picture (`Don't Return to Wonderland Demo` CE#18 / `Thicc Rogue Demo`)
        let show = [0x1000, 10, 0, 1, 1, 1, 255, 640, 360, 100, 0];
        mgr.execute(150, &show, &show, "dialog.png", |_| Ok([200, 100]))
            .unwrap();

        // 1. Scale Y -> 0% (`[192, 0, 10, 10, 100, 0, 0, 0]`): valid, collapses cleanly to 0 quads!
        let zero_y = [0xc0, 0, 10, 10, 100, 0, 0, 0];
        mgr.execute(290, &zero_y, &zero_y, "", |_| unreachable!())
            .unwrap();
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());

        // 2. Scale Y -> -100% (`[192, 0, 10, 10, 100, -100, 0, 0]`): vertical flip without crashing!
        let flip_y = [0xc0, 0, 10, 10, 100, -100, 0, 0];
        mgr.execute(290, &flip_y, &flip_y, "", |_| unreachable!())
            .unwrap();
        let flipped = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(flipped.quads.len(), 1);
        match flipped.quads[0].geometry {
            QuadGeometry::Rect { width, height, .. } => {
                assert!((width - 200.0).abs() < 0.01);
                assert!((height - (-100.0)).abs() < 0.01);
            }
            other => panic!("expected flipped Rect, got {other:?}"),
        }

        // 3. Extreme percentages, non-zero extra arg[6], negative duration, and scale pulse/offset/swing clamp cleanly.
        for args in [
            [0xc0, -5, 10, 10, 50_000, -50_000, 99],
            [0x70, 4, 10, 10, 5_000, -5_000, 0],
            [0x20, 2, 10, 10, 99_999, -99_999, 0],
            [0x30, 0, 10, 10, 99_999, -99_999, 2],
        ] {
            mgr.execute(290, &args, &args, "", |_| unreachable!())
                .unwrap();
        }
        // Reset scale effect to 100% -> normal 200x100 quad restored.
        let restore = [0xc0, 0, 10, 10, 100, 100, 0, 0];
        mgr.execute(290, &restore, &restore, "", |_| unreachable!())
            .unwrap();
        let clear = [0x190, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &clear, &clear, "", |_| unreachable!())
            .unwrap();
        let normal = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(normal.quads.len(), 1);
        assert!(matches!(
            normal.quads[0].geometry,
            QuadGeometry::Rect { width, height, .. } if (width - 200.0).abs() < 0.01 && (height - 100.0).abs() < 0.01
        ));
    }

    #[test]
    fn wave10_unpadded_text_anchor_sys21_drop_shadow_and_legacy_text_reveal_serde() {
        use crate::host::ProportionalTextMetrics;
        use crate::render_scene::DynamicTextRunKind;
        use crate::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

        let mut metrics = ProportionalTextMetrics;
        let palette = [[255, 255, 255], [255, 50, 50]];
        let layout = layout_rich_text_lenient(
            r"\E\f[18]Title",
            LayoutOptions {
                default_font_size: 18,
                progressive: false,
                ..Default::default()
            },
            &mut metrics,
        )
        .unwrap();

        // 1. Unpadded logical dimensions + TopLeft anchor (`Misao Title` at y=148)
        let mut reveal_tl =
            TextReveal::from_layout_styled_with_shadow(&layout, 1_000_000, &palette, 0, 0);
        reveal_tl.reveal_all();
        assert_eq!(reveal_tl.width, layout.width);
        assert_eq!(reveal_tl.height, layout.height);
        assert!(reveal_tl.canvas_size[0] >= layout.width + 4);
        assert!(reveal_tl.canvas_size[1] >= layout.height + 4);
        assert_eq!(reveal_tl.pad, [1, 2]); // outline=1 on x, outline=1 + top_margin=1 on y

        let mut mgr = PictureManager::new(640, 480).unwrap();
        // TopLeft anchor (`flags = 0x20`) at (100, 148)
        let args_tl = [0x20, 1, 0, 1, 1, 1, 255, 100, 148, 100, 0];
        mgr.execute_text(&args_tl, &args_tl, r"\E\f[18]Title", reveal_tl)
            .unwrap();
        assert_eq!(
            mgr.picture_dimensions(1),
            Some([layout.width, layout.height])
        );

        // 2. Center anchor (`Imouto 妈妈` / `Wonderland [決定]OK`) with `Sys[21] = 1` drop shadow
        let plain_layout = layout_rich_text_lenient(
            "OK",
            LayoutOptions {
                default_font_size: 12,
                progressive: false,
                ..Default::default()
            },
            &mut metrics,
        )
        .unwrap();
        let mut reveal_c =
            TextReveal::from_layout_styled_with_shadow(&plain_layout, 1_000_000, &palette, 0, 1);
        reveal_c.reveal_all();
        let args_c = [0x1020, 2, 0, 1, 1, 1, 255, 320, 240, 100, 0]; // 0x1000 = Center, 0x20 = Text
        mgr.execute_text(&args_c, &args_c, "OK", reveal_c).unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let ov_tl = scene
            .text_overlays
            .iter()
            .find(|o| o.picture_id == 1)
            .unwrap();
        // Quad shifts by (-pad_x, -pad_y) so glyph origin lands at exact (100, 148)!
        assert!((ov_tl.rect[0] + ov_tl.runs[0].x as f32 - 100.0).abs() < 0.01);
        assert!((ov_tl.rect[1] + ov_tl.runs[0].y as f32 - 148.0).abs() < 0.01);

        let ov_c = scene
            .text_overlays
            .iter()
            .find(|o| o.picture_id == 2)
            .unwrap();
        // Sys[21] = 1 emits 2 runs: pure-black zero-outline shadow at (+1,+1) FIRST, then foreground!
        assert_eq!(ov_c.runs.len(), 2);
        assert!(matches!(
            &ov_c.runs[0].kind,
            DynamicTextRunKind::Text {
                text,
                color_rgb: [0, 0, 0],
                outline_width: 0,
                ..
            } if text == "OK"
        ));
        assert!(matches!(
            &ov_c.runs[1].kind,
            DynamicTextRunKind::Text {
                text,
                color_rgb: [255, 255, 255],
                outline_width: 0,
                ..
            } if text == "OK"
        ));
        assert_eq!(ov_c.runs[0].x, ov_c.runs[1].x);
        assert_eq!(ov_c.runs[0].y, ov_c.runs[1].y);
        assert_eq!(ov_c.runs[0].backbuffer_offset, [1, 1]);
        assert_eq!(ov_c.runs[1].backbuffer_offset, [0, 0]);
        // Logical center of foreground glyph box matches exact (320, 240)!
        let fg_x = ov_c.rect[0] + ov_c.runs[1].x as f32;
        let fg_y = ov_c.rect[1] + ov_c.runs[1].y as f32;
        assert!(((fg_x + plain_layout.width as f32 * 0.5) - 320.0).abs() <= 0.51);
        assert!(((fg_y + plain_layout.height as f32 * 0.5) - 240.0).abs() <= 0.51);

        // 3. #316 checkpoint compat: legacy TextReveal JSON without canvas_size/pad/shadow_offset deserializes cleanly
        let legacy_json = r#"{
            "width": 80,
            "height": 24,
            "run_thresholds": [1],
            "units": 1,
            "instant_ranges": [],
            "wait_points": [],
            "rate": 30,
            "accumulator": 1.0,
            "last_step": 1,
            "visible": 1,
            "next_wait_index": 0,
            "wait_remaining": 0,
            "runs": []
        }"#;
        let decoded: TextReveal = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded.canvas_size, [0, 0]);
        assert_eq!(decoded.pad, [0, 0]);
        assert_eq!(decoded.shadow_offset, 0);
        assert_eq!(decoded.effective_canvas_size(), [80, 24]);
    }

    #[test]
    fn wave10_delete_then_move_preserves_deleting_snaps_to_static_target_and_expires() {
        // Reproduces `Grand Intention Adjustment` `CE#63[280..284]` (`#578`):
        // `Delete(19506, dur=5)` followed on the SAME tick by `Move(19506, dur=4, op=255, x=320, y=560)`
        // MUST keep `deleting == true`, snap geometry immediately to static `to = (320, 560)` (no
        // diagonal fly-by from `(36, 344)` across screen center!), fade opacity `to.opacity * rem / dur`,
        // and expire cleanly after 4 ticks.
        let mut mgr = PictureManager::new(640, 480).unwrap();
        let show = [0x00, 19506, 0, 1, 1, 1, 255, 36, 344, 100, 0];
        mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
            .unwrap();

        // 1. Delete over 5 frames + same-tick Move to off-screen (320, 560) over 4 frames
        let del = [0x02, 19506, 5];
        mgr.execute(150, &del, &del, "", |_| unreachable!())
            .unwrap();
        let mv = [0x01, 19506, 4, 0, 0, 0, 255, 320, 560, 100, 0];
        mgr.execute(150, &mv, &mv, "", |_| unreachable!()).unwrap();

        // Every frame before expiration must stay statically at (320, 560) while fading linearly!
        for (step, expected_op) in [(0, 255u8), (1, 191), (2, 127), (3, 63)] {
            let sc = mgr.emit_render_scene(vec![]).unwrap();
            assert_eq!(
                sc.quads.len(),
                1,
                "step {step} must still be visible while fading"
            );
            assert_eq!(sc.quads[0].opacity, expected_op, "step {step} opacity");
            match sc.quads[0].geometry {
                QuadGeometry::Rect { x, y, .. } => {
                    assert!(
                        (x - 320.0).abs() < 0.01,
                        "step {step} x={x} must not interpolate"
                    );
                    assert!(
                        (y - 560.0).abs() < 0.01,
                        "step {step} y={y} must not interpolate"
                    );
                }
                other => panic!("expected Rect, got {other:?}"),
            }
            mgr.tick(1).unwrap();
        }
        // After 4 ticks, picture must be permanently deleted!
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
        assert_eq!(mgr.picture_dimensions(19506), None);

        // 2. `Move(dur=0)` on a deleting picture collects immediately; `Create(op=0)` clears `deleting`.
        mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
            .unwrap();
        mgr.execute(150, &del, &del, "", |_| unreachable!())
            .unwrap();
        let mv_zero = [0x01, 19506, 0, 0, 0, 0, 255, 320, 560, 100, 0];
        mgr.execute(150, &mv_zero, &mv_zero, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_dimensions(19506), None);

        mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
            .unwrap();
        mgr.execute(150, &del, &del, "", |_| unreachable!())
            .unwrap();
        // Recreate (`op=0`) resets `deleting = false` so the recreated picture survives past 5 ticks.
        mgr.execute(150, &show, &show, "speaker.png", |_| Ok([60, 20]))
            .unwrap();
        for _ in 0..6 {
            mgr.tick(1).unwrap();
        }
        assert_eq!(mgr.picture_dimensions(19506), Some([60, 20]));
    }

    #[test]
    fn wave10_op290_0x1c0_draw_priority_sorts_within_layer_resets_and_legacy_serde() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        let show10 = [0x00, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        let show20 = [0x00, 20, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        let show_ui = [0x00, 100_010, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &show10, &show10, "a.png", |_| Ok([32, 32]))
            .unwrap();
        mgr.execute(150, &show20, &show20, "b.png", |_| Ok([32, 32]))
            .unwrap();
        mgr.execute(150, &show_ui, &show_ui, "u.png", |_| Ok([32, 32]))
            .unwrap();

        let layers_of = |m: &PictureManager| -> Vec<RenderLayer> {
            m.emit_render_scene(vec![])
                .unwrap()
                .quads
                .into_iter()
                .map(|q| q.layer)
                .collect()
        };
        assert_eq!(
            layers_of(&mgr),
            vec![
                RenderLayer::MapPicture(10),
                RenderLayer::MapPicture(20),
                RenderLayer::UiPicture(100_010),
            ]
        );

        // 1. Set `draw_priority = 1` on pic 10 (`op=290 flags=0x1c0`): pic 10 sorts AFTER pic 20
        // within MapPicture, while staying strictly BELOW UiPicture(100_010)!
        let prio_hi = [0x1c0, 0, 10, 10, 1, 0, 0];
        mgr.execute(290, &prio_hi, &prio_hi, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            layers_of(&mgr),
            vec![
                RenderLayer::MapPicture(20),
                RenderLayer::MapPicture(10),
                RenderLayer::UiPicture(100_010),
            ]
        );

        // 2. Delayed `0x1c0` (`args[7] = 2`, 996B80 pre-decrement: 2->1, 1->0, 0->-1 fires on tick 3!)
        let prio_delayed = [0x1c0, 0, 10, 10, -1, 0, 0, 2];
        mgr.execute(290, &prio_delayed, &prio_delayed, "", |_| unreachable!())
            .unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20)); // delay 2->1
        mgr.tick(1).unwrap();
        assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20)); // delay 1->0
        mgr.tick(1).unwrap();
        assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(10)); // fires: now prio -1!

        // 3. IDA `0x98B5F0`: `0x190` preserves `draw_priority` (only Create `op=0` resets it to 0!).
        mgr.execute(290, &prio_hi, &prio_hi, "", |_| unreachable!())
            .unwrap();
        assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20));
        let reset_all = [0x190, 0, 10, 10, 0, 0, 0];
        mgr.execute(290, &reset_all, &reset_all, "", |_| unreachable!())
            .unwrap();
        assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(20));

        mgr.execute(150, &show10, &show10, "a.png", |_| Ok([32, 32]))
            .unwrap();
        assert_eq!(layers_of(&mgr)[0], RenderLayer::MapPicture(10));

        // 4. #316 checkpoint compat: legacy JSON without `draw_priority` / `picture_priorities` deserializes cleanly.
        let json = serde_json::to_string(&mgr).unwrap();
        let legacy_json = json.replace(",\"draw_priority\":0", "");
        let restored: PictureManager = serde_json::from_str(&legacy_json).unwrap();
        assert_eq!(layers_of(&restored), layers_of(&mgr));
    }

    #[test]
    fn wave11_rotation_suppressed_on_nine_slice_and_wolf2x_text_pictures_but_kept_on_wolf3x_and_legacy_serde()
     {
        use crate::host::FixedTextMetrics;
        use crate::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

        let mut mgr = PictureManager::new(640, 480).unwrap();
        mgr.set_allow_text_picture_rotation(false); // WOLF 2.x (e.g. Thicc Rogue Demo)

        // 1. Image pic 1 with +45° rotation (450 tenth-degrees)
        let img_args = [0x00, 1, 0, 1, 1, 1, 255, 100, 100, 100, 450];
        mgr.execute(150, &img_args, &img_args, "frame.png", |_| Ok([64, 64]))
            .unwrap();
        // 2. NineSlice window pic 2 with +45° rotation (`0x30` = variant 3 Window)
        let win_args = [0x30, 2, 0, 120, 60, 1, 255, 200, 100, 100, 450];
        mgr.execute(150, &win_args, &win_args, "skin.png", |_| Ok([18, 18]))
            .unwrap();
        // 3. DynamicText pic 3 with +45° rotation (`0x20` = String)
        let mut metrics = FixedTextMetrics::default();
        let layout =
            layout_rich_text_lenient("EXAMGAMES", LayoutOptions::default(), &mut metrics).unwrap();
        let mut reveal = TextReveal::from_layout(&layout, 1_000_000);
        reveal.reveal_all();
        let txt_args = [0x20, 3, 0, 1, 1, 1, 255, 300, 100, 100, 450];
        mgr.execute_text(&txt_args, &txt_args, "EXAMGAMES", reveal)
            .unwrap();

        // Stored numeric angle stays 450 on all three pictures.
        assert_eq!(mgr.picture_rotation(1), Some(450));
        assert_eq!(mgr.picture_rotation(2), Some(450));
        assert_eq!(mgr.picture_rotation(3), Some(450));

        // WOLF 2.x (`allow_text_picture_rotation == false`): Image rotates, NineSlice & DynamicText stay 0.0!
        let sc2 = mgr.emit_render_scene(vec![]).unwrap();
        let img_q = sc2
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(1))
            .unwrap();
        assert!((img_q.rotation - DrawQuad::wolf_tenths_to_radians(450)).abs() < 1e-5);
        for win_q in sc2
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::MapPicture(2))
        {
            assert_eq!(win_q.rotation, 0.0);
            assert!(matches!(win_q.geometry, QuadGeometry::Rect { .. }));
        }
        let txt_q2 = sc2
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(3))
            .unwrap();
        assert_eq!(txt_q2.rotation, 0.0);

        // WOLF 3.x (`allow_text_picture_rotation == true`): DynamicText rotates, NineSlice STILL stays 0.0!
        mgr.set_allow_text_picture_rotation(true);
        let sc3 = mgr.emit_render_scene(vec![]).unwrap();
        let txt_q3 = sc3
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(3))
            .unwrap();
        assert!((txt_q3.rotation - DrawQuad::wolf_tenths_to_radians(450)).abs() < 1e-5);
        for win_q in sc3
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::MapPicture(2))
        {
            assert_eq!(win_q.rotation, 0.0);
            assert!(matches!(win_q.geometry, QuadGeometry::Rect { .. }));
        }

        // #316 legacy JSON without `allow_text_picture_rotation` deserializes cleanly to `true`.
        let json = serde_json::to_string(&mgr).unwrap();
        let legacy_json = json.replace(",\"allow_text_picture_rotation\":true", "");
        let restored: PictureManager = serde_json::from_str(&legacy_json).unwrap();
        assert!(restored.allow_text_picture_rotation());
    }

    #[test]
    fn wave12_circle_and_triangle_frame_shapes_emit_hollow_outlines_and_serde_roundtrip() {
        let mut mgr = PictureManager::new(640, 480).unwrap();

        // 1. `<CIRCLE>FRAME` (e.g. expanding circular click ripple 20x20 -> 40x40, opacity=15,
        //    anchor=1 Center via `0x1030` = bits 12..15) and `<CIRCLE><FRAME>` must parse to
        //    `ShapeKind::CircleFrame` and emit 32 hollow ring quads.
        let circle_frame = [0x1030, 10, 0, 20, 20, 1, 15, 200, 150, 100, 0];
        mgr.execute(
            150,
            &circle_frame,
            &circle_frame,
            "<CIRCLE>FRAME",
            |_| unreachable!(),
        )
        .unwrap();
        let circle_frame_alt = [0x1030, 11, 0, 40, 40, 1, 200, 300, 200, 100, 450];
        mgr.execute(
            150,
            &circle_frame_alt,
            &circle_frame_alt,
            "<CIRCLE><FRAME>",
            |_| unreachable!(),
        )
        .unwrap();
        // Also verify Top-Left anchor (`0x30`) places the ring around `(x + w/2, y + h/2)`.
        let circle_frame_tl = [0x30, 12, 0, 20, 20, 1, 15, 200, 150, 100, 0];
        mgr.execute(
            150,
            &circle_frame_tl,
            &circle_frame_tl,
            "<CIRCLE>FRAME",
            |_| unreachable!(),
        )
        .unwrap();

        // 2. `<TRI-*>FRAME` and `<TRI-*><FRAME>` must emit 3 hollow mitered edge quads.
        let tri_specs = [
            (20, "<TRI-UP>FRAME", ShapeKind::TriUpFrame),
            (21, "<TRI-UP><FRAME>", ShapeKind::TriUpFrame),
            (22, "<TRI-DOWN>FRAME", ShapeKind::TriDownFrame),
            (23, "<TRI-DOWN><FRAME>", ShapeKind::TriDownFrame),
            (24, "<TRI-LEFT>FRAME", ShapeKind::TriLeftFrame),
            (25, "<TRI-LEFT><FRAME>", ShapeKind::TriLeftFrame),
            (26, "<TRI-RIGHT>FRAME", ShapeKind::TriRightFrame),
            (27, "<TRI-RIGHT><FRAME>", ShapeKind::TriRightFrame),
        ];
        for (pid, tag, expected_kind) in tri_specs {
            let args = [0x30, pid, 0, 40, 40, 1, 180, 100, 100, 100, 0];
            mgr.execute(150, &args, &args, tag, |_| unreachable!())
                .unwrap();
            assert_eq!(
                mgr.pictures.get(&pid).map(|e| &e.source),
                Some(&PictureSource::Shape {
                    kind: expected_kind,
                    width: 40,
                    height: 40,
                    thickness: 1,
                    signed_delta: None,
                })
            );
        }

        let scene = mgr.emit_render_scene(vec![]).unwrap();

        // Verify `<CIRCLE>FRAME` (pic 10: 20x20 centered at (200, 150) -> r_out=10, r_in=9)
        let ring10: Vec<&DrawQuad> = scene
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::MapPicture(10))
            .collect();
        assert_eq!(
            ring10.len(),
            32,
            "expected 32 hollow ring quads for <CIRCLE>FRAME"
        );
        for q in &ring10 {
            assert_eq!(q.texture, TextureRef::SolidWhite);
            assert_eq!(q.opacity, 15);
            assert_eq!(q.blend, BlendMode::Normal);
            assert_eq!(q.rotation, 0.0);
            let QuadGeometry::FreeCorners([o0, o1, i1, i0]) = q.geometry else {
                panic!("expected FreeCorners ring segment, never filled Rect");
            };
            // Outer vertices lie on radius 10.0 around (200, 150); inner vertices lie on radius 9.0
            // so the entire interior (< 9px from center) remains 100% hollow.
            for [px, py] in [o0, o1] {
                let r = ((px - 200.0).powi(2) + (py - 150.0).powi(2)).sqrt();
                assert!((r - 10.0).abs() < 1e-3, "outer radius={r}");
            }
            for [px, py] in [i0, i1] {
                let r = ((px - 200.0).powi(2) + (py - 150.0).powi(2)).sqrt();
                assert!((r - 9.0).abs() < 1e-3, "inner radius={r}");
            }
        }

        // Verify Top-Left `<CIRCLE>FRAME` (pic 12: 20x20 at TL (200, 150) -> center (210, 160))
        let ring12: Vec<&DrawQuad> = scene
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::MapPicture(12))
            .collect();
        assert_eq!(ring12.len(), 32);
        for q in &ring12 {
            let QuadGeometry::FreeCorners([o0, o1, i1, i0]) = q.geometry else {
                panic!("expected FreeCorners ring segment for TL circle frame");
            };
            for [px, py] in [o0, o1] {
                let r = ((px - 210.0).powi(2) + (py - 160.0).powi(2)).sqrt();
                assert!((r - 10.0).abs() < 1e-3, "TL outer radius={r}");
            }
            for [px, py] in [i0, i1] {
                let r = ((px - 210.0).powi(2) + (py - 160.0).powi(2)).sqrt();
                assert!((r - 9.0).abs() < 1e-3, "TL inner radius={r}");
            }
        }

        // Verify `<CIRCLE><FRAME>` (pic 11: 40x40 centered at (300, 200), rotated 45°)
        let ring11: Vec<&DrawQuad> = scene
            .quads
            .iter()
            .filter(|q| q.layer == RenderLayer::MapPicture(11))
            .collect();
        assert_eq!(ring11.len(), 32);
        for q in &ring11 {
            let QuadGeometry::FreeCorners([o0, o1, i1, i0]) = q.geometry else {
                panic!("expected FreeCorners ring segment");
            };
            for [px, py] in [o0, o1] {
                let r = ((px - 300.0).powi(2) + (py - 200.0).powi(2)).sqrt();
                assert!((r - 20.0).abs() < 1e-3, "rotated outer radius={r}");
            }
            for [px, py] in [i0, i1] {
                let r = ((px - 300.0).powi(2) + (py - 200.0).powi(2)).sqrt();
                assert!((r - 19.0).abs() < 1e-3, "rotated inner radius={r}");
            }
        }

        // Verify all 8 triangle frame pictures emit 3 hollow FreeCorners edge quads whose vertices
        // stay strictly outside the triangle center (no filled interior).
        for (pid, _, _) in tri_specs {
            let edges: Vec<&DrawQuad> = scene
                .quads
                .iter()
                .filter(|q| q.layer == RenderLayer::MapPicture(pid))
                .collect();
            assert_eq!(edges.len(), 3, "expected 3 hollow edge quads for pic {pid}");
            for q in &edges {
                assert_eq!(q.texture, TextureRef::SolidWhite);
                assert_eq!(q.opacity, 180);
                let QuadGeometry::FreeCorners([o0, o1, i1, i0]) = q.geometry else {
                    panic!("expected FreeCorners edge quad for pic {pid}");
                };
                // Outer edge and inner edge must be parallel at perpendicular distance ~1.0px.
                let ex = f64::from(o1[0] - o0[0]);
                let ey = f64::from(o1[1] - o0[1]);
                let elen = ex.hypot(ey);
                assert!(elen > 10.0);
                for pt in [i0, i1] {
                    let cross =
                        (ex * f64::from(pt[1] - o0[1]) - ey * f64::from(pt[0] - o0[0])).abs();
                    let perp = cross / elen;
                    assert!(
                        (perp - 1.0).abs() < 1e-3,
                        "pic {pid}: expected 1.0px perpendicular stroke thickness, got {perp}"
                    );
                }
            }
        }

        // Verify tiny 2x2 `<CIRCLE>FRAME` and `<TRI-UP>FRAME` collapse safely without NaN/inversion.
        let tiny_circle = [0x30, 30, 0, 2, 2, 1, 255, 50, 50, 100, 0];
        mgr.execute(
            150,
            &tiny_circle,
            &tiny_circle,
            "<CIRCLE>FRAME",
            |_| unreachable!(),
        )
        .unwrap();
        let tiny_tri = [0x30, 31, 0, 2, 2, 1, 255, 60, 50, 100, 0];
        mgr.execute(
            150,
            &tiny_tri,
            &tiny_tri,
            "<TRI-UP>FRAME",
            |_| unreachable!(),
        )
        .unwrap();
        let tiny_scene = mgr.emit_render_scene(vec![]).unwrap();
        for q in tiny_scene
            .quads
            .iter()
            .filter(|q| matches!(q.layer, RenderLayer::MapPicture(30 | 31)))
        {
            if let QuadGeometry::FreeCorners(pts) = q.geometry {
                for [px, py] in pts {
                    assert!(px.is_finite() && py.is_finite());
                }
            }
        }

        // #316 serde round-trip for all new ShapeKind variants + existing variants.
        let json = serde_json::to_string(&mgr).unwrap();
        let restored: PictureManager = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.picture_count(), mgr.picture_count());
        assert_eq!(
            restored.pictures.get(&10).map(|e| &e.source),
            Some(&PictureSource::Shape {
                kind: ShapeKind::CircleFrame,
                width: 20,
                height: 20,
                thickness: 1,
                signed_delta: None,
            })
        );
        for (pid, _, expected_kind) in tri_specs {
            assert_eq!(
                restored.pictures.get(&pid).map(|e| &e.source),
                Some(&PictureSource::Shape {
                    kind: expected_kind,
                    width: 40,
                    height: 40,
                    thickness: 1,
                    signed_delta: None,
                })
            );
        }
        // Existing pre-Wave-12 ShapeKind JSON variants deserialize cleanly unchanged.
        for legacy in [
            "\"Square\"",
            "\"SquareFrame\"",
            "\"Circle\"",
            "\"TriUp\"",
            "\"Line\"",
        ] {
            let _: ShapeKind = serde_json::from_str(legacy).unwrap();
        }
    }

    #[test]
    fn wave13_dynamic_text_per_run_shadows_and_cfg14_integer_snap_with_legacy_serde() {
        use crate::host::FixedTextMetrics;
        use crate::rich_text::{LayoutOptions, TextReveal, layout_rich_text_lenient};

        let mut metrics = FixedTextMetrics::default();
        let palette = [[255, 255, 255], [220, 40, 60], [30, 80, 200]];

        // 1. DynamicText with `\sh+\cS[1]Hi\sh-No` and Sys[21]=0 emits colored shadow ONLY on "Hi".
        let layout = layout_rich_text_lenient(
            r"\f[16]\sh+\cS[1]Hi\sh-No",
            LayoutOptions::default(),
            &mut metrics,
        )
        .unwrap();
        let mut reveal =
            TextReveal::from_layout_styled_with_shadow(&layout, 1_000_000, &palette, 0, 0);
        reveal.reveal_all();
        assert_eq!(reveal.run_shadows.len(), 2);

        let mut mgr = PictureManager::new(640, 480).unwrap();
        // Centered odd-scale (50%) at (100, 50) yields fractional quad_x/quad_y when unsnapped.
        let args = [0x1020, 40, 0, 1, 1, 1, 255, 100, 50, 50, 0];
        mgr.execute_text(&args, &args, r"\f[16]\sh+\cS[1]Hi\sh-No", reveal)
            .unwrap();

        let scene_unsnapped = mgr.emit_render_scene(vec![]).unwrap();
        let ov = scene_unsnapped
            .text_overlays
            .iter()
            .find(|o| o.picture_id == 40)
            .unwrap();
        // 1 shadow run ("Hi" in palette[1]) + 2 foreground runs ("Hi", "No")
        assert_eq!(ov.runs.len(), 3);
        assert!(matches!(
            &ov.runs[0].kind,
            crate::render_scene::DynamicTextRunKind::Text {
                text,
                color_rgb: [220, 40, 60],
                outline_width: 0,
                ..
            } if text == "Hi"
        ));

        // 2. Enabling `set_snap_text_coords(true)` (`cfg[14] >= 1`) snaps DynamicText rect & quad origin
        //    to exact integer pixels when rotation == 0.
        assert!(!mgr.snap_text_coords());
        mgr.set_snap_text_coords(true);
        assert!(mgr.snap_text_coords());
        let scene_snapped = mgr.emit_render_scene(vec![]).unwrap();
        let ov_snapped = scene_snapped
            .text_overlays
            .iter()
            .find(|o| o.picture_id == 40)
            .unwrap();
        assert_eq!(ov_snapped.rect[0], ov_snapped.rect[0].round());
        assert_eq!(ov_snapped.rect[1], ov_snapped.rect[1].round());
        let quad_snapped = scene_snapped
            .quads
            .iter()
            .find(|q| matches!(q.texture, TextureRef::DynamicText { picture_id: 40, .. }))
            .unwrap();
        if let QuadGeometry::Rect { x, y, .. } = quad_snapped.geometry {
            assert_eq!(x, x.round());
            assert_eq!(y, y.round());
        } else {
            panic!("expected Rect geometry for DynamicText quad");
        }

        // 3. #316 serde round-trip preserves `snap_text_coords` & `run_shadows`; legacy JSON missing
        //    both fields deserializes cleanly with `snap_text_coords == false` and empty `run_shadows`.
        let json = serde_json::to_string(&mgr).unwrap();
        let restored: PictureManager = serde_json::from_str(&json).unwrap();
        assert!(restored.snap_text_coords());
        let legacy_json = json
            .replace(",\"snap_text_coords\":true", "")
            .replace("\"snap_text_coords\":true,", "");
        let legacy_restored: PictureManager = serde_json::from_str(&legacy_json).unwrap();
        assert!(!legacy_restored.snap_text_coords());
    }

    #[test]
    fn wave13b_picture_124_free_corners_rgb_tone_metadata_and_sys123_sharp() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        mgr.set_camera_offset([30, 15]);

        // 1. Free-deform + map-relative + RGB tint picture (`flags`: op=0, map_rel=0x0200_0000,
        //    free_deform=0x0400_0000; `args[12]=0x0200_0000` enables RGB args[15..=17]).
        //    Wire corners: TL=(10,20), TR=(110,25), BL=(15,80), BR=(120,90).
        //    RGB tint: R=50, G=100, B=180.
        let mut free_args = [0_i32; 25];
        free_args[0] = 0x0600_0000; // op=0, map_relative | free_deform
        free_args[1] = 5;
        free_args[2] = 0; // duration
        free_args[3] = 4; // div_x
        free_args[4] = 2; // div_y
        free_args[5] = 1; // init cell
        free_args[6] = 255;
        free_args[7] = 10; // TL x
        free_args[8] = 20; // TL y
        free_args[9] = 100;
        free_args[10] = 0;
        free_args[12] = 0x0200_0000; // has_rgb_tint
        free_args[15] = 50; // R
        free_args[16] = 100; // G
        free_args[17] = 180; // B
        free_args[19] = 110; // TR x
        free_args[20] = 25; // TR y
        free_args[21] = 15; // BL x
        free_args[22] = 80; // BL y
        free_args[23] = 120; // BR x
        free_args[24] = 90; // BR y

        mgr.set_next_picture_sharp(true);
        assert!(mgr.next_picture_sharp());
        mgr.execute(150, &free_args, &free_args, "Picture/quad.png", |_| {
            Ok([128, 64])
        })
        .unwrap();
        // One-shot Sys[123] sharp flag consumed and cleared on creation.
        assert!(!mgr.next_picture_sharp());
        assert_eq!(mgr.picture_sharp(5), Some(true));

        // Verify exact WOLF wire order `[TL=0, TR=1, BL=2, BR=3]` (`124 0x4000` sel 13..=20),
        // with map-relative camera offset properly round-tripped back to screen coordinates!
        assert_eq!(mgr.picture_free_corner(5, 0), Some([10, 20])); // sel 13/14 = TL
        assert_eq!(mgr.picture_free_corner(5, 1), Some([110, 25])); // sel 15/16 = TR
        assert_eq!(mgr.picture_free_corner(5, 2), Some([15, 80])); // sel 17/18 = BL
        assert_eq!(mgr.picture_free_corner(5, 3), Some([120, 90])); // sel 19/20 = BR
        assert_eq!(mgr.picture_free_corner(5, 4), None);

        // Moving camera shifts map-relative free-deform corner queries by `-delta_cam`.
        mgr.set_camera_offset([40, 20]);
        assert_eq!(mgr.picture_free_corner(5, 1), Some([100, 20]));
        assert_eq!(mgr.picture_free_corner(5, 3), Some([110, 85]));

        // Verify RGB color tone `27/28/29` (`0..=200`), divisions `25/26`, map_rel `31`, rem `32`.
        assert_eq!(mgr.picture_color_rgb(5), Some([50, 100, 180]));
        assert_eq!(mgr.picture_divisions(5), Some([4, 2]));
        assert_eq!(mgr.picture_map_relative(5), Some(true));
        assert_eq!(mgr.picture_remaining_frames(5), Some(0));
        assert_eq!(mgr.picture_draw_priority(5), Some(0));

        // 2. Move RGB tint over 4 frames (50,100,180 -> 150,0,200) and check midpoint interpolation + remaining frames.
        let mut move_args = [0_i32; 18];
        move_args[0] = 1; // op=1 move
        move_args[1] = 5;
        move_args[2] = 4; // duration
        move_args[6] = -1_000_000;
        move_args[7] = -1_000_000;
        move_args[8] = -1_000_000;
        move_args[9] = -1_000_000;
        move_args[10] = -1_000_000;
        move_args[12] = 0x0200_0000;
        move_args[15] = 150;
        move_args[16] = 0;
        move_args[17] = 200;
        mgr.execute(150, &move_args, &move_args, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_remaining_frames(5), Some(4));
        mgr.tick(2).unwrap();
        assert_eq!(mgr.picture_remaining_frames(5), Some(2));
        assert_eq!(mgr.picture_color_rgb(5), Some([100, 50, 190]));
        // Move without `free_deform` flag cleared `to_corners`, so free corner queries return `None`.
        assert_eq!(mgr.picture_free_corner(5, 0), None);
        mgr.tick(2).unwrap();
        assert_eq!(mgr.picture_color_rgb(5), Some([150, 0, 200]));

        // 3. Non-free-deform standard picture: neutral RGB `[100, 100, 100]`, sharp=false, corners=None.
        let std_args = [0, 6, 0, 1, 1, 1, 255, 20, 30, 100, 0];
        mgr.execute(150, &std_args, &std_args, "Picture/plain.png", |_| {
            Ok([32, 32])
        })
        .unwrap();
        assert_eq!(mgr.picture_sharp(6), Some(false));
        assert_eq!(mgr.picture_color_rgb(6), Some([100, 100, 100]));
        assert_eq!(mgr.picture_free_corner(6, 0), None);
        assert_eq!(mgr.picture_divisions(6), Some([1, 1]));
        assert_eq!(mgr.picture_map_relative(6), Some(false));

        // Absent picture returns None for all getters.
        assert_eq!(mgr.picture_free_corner(999, 0), None);
        assert_eq!(mgr.picture_color_rgb(999), None);
        assert_eq!(mgr.picture_sharp(999), None);

        // 4. Ranged `150` show applies pending `next_picture_sharp` to every created ID, then clears it.
        mgr.set_next_picture_sharp(true);
        let mut range_args = [0_i32; 15];
        range_args[0] = 0x0100_0000; // op=0 | range
        range_args[1] = 20;
        range_args[3] = 1;
        range_args[4] = 1;
        range_args[5] = 1;
        range_args[6] = 255;
        range_args[9] = 100;
        range_args[14] = 22;
        mgr.execute(150, &range_args, &range_args, "Picture/r.png", |_| {
            Ok([16, 16])
        })
        .unwrap();
        assert!(!mgr.next_picture_sharp());
        assert_eq!(mgr.picture_sharp(20), Some(true));
        assert_eq!(mgr.picture_sharp(21), Some(true));
        assert_eq!(mgr.picture_sharp(22), Some(true));

        // 5. #316 serde round-trip preserves `sharp` and `next_picture_sharp` (legacy JSON defaults to false).
        mgr.set_next_picture_sharp(true);
        let json = serde_json::to_string(&mgr).unwrap();
        let restored: PictureManager = serde_json::from_str(&json).unwrap();
        assert!(restored.next_picture_sharp());
        assert_eq!(restored.picture_sharp(5), Some(true));
        assert_eq!(restored.picture_sharp(6), Some(false));
        let legacy_json = json
            .replace(",\"sharp\":true", "")
            .replace(",\"sharp\":false", "")
            .replace(",\"next_picture_sharp\":true", "");
        let legacy: PictureManager = serde_json::from_str(&legacy_json).unwrap();
        assert!(!legacy.next_picture_sharp());
        assert_eq!(legacy.picture_sharp(5), Some(false));
    }

    #[test]
    fn video_picture_lifecycle_commands_limit_and_save_restore() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        let show = |id: i32, delay: i32| {
            let mut a = [0_i32; 14];
            a[1] = id;
            a[3] = 1;
            a[4] = 1;
            a[5] = 1;
            a[6] = 255;
            a[9] = 100;
            a[13] = delay;
            a
        };

        // 1. Immediate show emits Open with native `_loop.` detection.
        let a1 = show(1, 0);
        mgr.execute(150, &a1, &a1, "Movie/title_loop.mp4", |_| Ok([640, 360]))
            .unwrap();
        assert_eq!(
            mgr.sync_video_commands(),
            vec![VideoCommand::Open {
                picture_id: 1,
                path: "Movie/title_loop.mp4".into(),
                looping: true,
            }]
        );
        // Second sync with no changes emits nothing.
        assert!(mgr.sync_video_commands().is_empty());

        // 2. Host frame updates bump frame_index and update dimensions.
        assert_eq!(mgr.update_video_frame(1, [800, 450]), Some(1));
        assert_eq!(mgr.picture_dimensions(1), Some([800, 450]));

        // 3. Delayed show (`delay = 2`) does NOT emit Open until visible.
        let a2 = show(2, 2);
        mgr.execute(150, &a2, &a2, "Movie/op.mp4", |_| Ok([320, 240]))
            .unwrap();
        assert!(mgr.sync_video_commands().is_empty());
        mgr.tick(1).unwrap();
        assert!(mgr.sync_video_commands().is_empty());
        mgr.tick(1).unwrap();
        assert!(mgr.sync_video_commands().is_empty());
        mgr.tick(1).unwrap();
        assert_eq!(
            mgr.sync_video_commands(),
            vec![VideoCommand::Open {
                picture_id: 2,
                path: "Movie/op.mp4".into(),
                looping: false,
            }]
        );

        // 4. Overwriting picture 1 with a new video emits Close then Open.
        let a1_new = show(1, 0);
        mgr.execute(150, &a1_new, &a1_new, "Movie/title_loop.mp4", |_| {
            Ok([640, 360])
        })
        .unwrap();
        assert_eq!(
            mgr.sync_video_commands(),
            vec![
                VideoCommand::Close { picture_id: 1 },
                VideoCommand::Open {
                    picture_id: 1,
                    path: "Movie/title_loop.mp4".into(),
                    looping: true,
                },
            ]
        );

        // 5. Save snapshot + restore closes pre-restore decoders and reopens restored videos.
        let snapshot_json = serde_json::to_string(&mgr).unwrap();
        let del2 = [2, 2, 0];
        mgr.execute(150, &del2, &del2, "", |_| Ok([1, 1])).unwrap();
        assert_eq!(
            mgr.sync_video_commands(),
            vec![VideoCommand::Close { picture_id: 2 }]
        );

        let mut restored: PictureManager = serde_json::from_str(&snapshot_json).unwrap();
        restored.ensure_monotonic_revisions(&mgr);
        assert_eq!(
            restored.sync_video_commands(),
            vec![
                VideoCommand::Close { picture_id: 1 },
                VideoCommand::Open {
                    picture_id: 1,
                    path: "Movie/title_loop.mp4".into(),
                    looping: true,
                },
                VideoCommand::Open {
                    picture_id: 2,
                    path: "Movie/op.mp4".into(),
                    looping: false,
                },
            ]
        );

        // 6. Enforces MAX_ACTIVE_VIDEOS (8) limit.
        for id in 3..=8 {
            let a = show(id, 0);
            restored
                .execute(150, &a, &a, "Movie/clip.mp4", |_| Ok([320, 240]))
                .unwrap();
        }
        let a9 = show(9, 0);
        assert!(matches!(
            restored.execute(150, &a9, &a9, "Movie/clip.mp4", |_| Ok([320, 240])),
            Err(PictureError::LimitExceeded(_))
        ));

        // 7. `close_all_videos` drains all active host decoders.
        let _ = restored.sync_video_commands();
        let closed = restored.close_all_videos();
        assert_eq!(closed.len(), 8);
        assert!(restored.close_all_videos().is_empty());
    }

    #[test]
    fn issues33_34_cut_prefix_screenshot_and_parameterized_line_rendering() {
        let mut mgr = PictureManager::new(960, 720).unwrap();

        // #33: `<CUT/X0-960/Y0-720><SCREENSHOT>` and `<CUT/X10-50/Y20-80>Picture/bg.png`
        let show_ss = [0x00, 10, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(
            150,
            &show_ss,
            &show_ss,
            "<CUT/X0-960/Y0-720><SCREENSHOT>",
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(mgr.picture_dimensions(10), Some([960, 720]));
        assert_eq!(mgr.take_pending_captures().len(), 1);

        let show_cut = [0x00, 11, 0, 1, 1, 1, 255, 100, 50, 100, 0];
        mgr.execute(
            150,
            &show_cut,
            &show_cut,
            "<CUT/X10-50/Y20-80>Picture/bg.png",
            |path| {
                assert_eq!(path, "Picture/bg.png");
                Ok([200, 100])
            },
        )
        .unwrap();
        assert_eq!(mgr.picture_dimensions(11), Some([40, 60]));

        // #34: `<LINE-2>` with `w=380, h=0` (RIMWING CE#91[1318]) and negative delta
        let line_h = [0x30, 12, 0, 380, 0, 1, 255, 10, 20, 100, 0];
        mgr.execute(150, &line_h, &line_h, "<LINE-2>", |_| unreachable!())
            .unwrap();
        let line_neg = [0x30, 13, 0, -40, -30, 1, 255, 100, 100, 100, 0];
        mgr.execute(150, &line_neg, &line_neg, "<LINE-4>", |_| unreachable!())
            .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let cut_q = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(11))
            .expect("cropped image quad");
        assert!((cut_q.uv.u_min - 0.05).abs() < 1e-5);
        assert!((cut_q.uv.u_max - 0.25).abs() < 1e-5);
        assert!((cut_q.uv.v_min - 0.20).abs() < 1e-5);
        assert!((cut_q.uv.v_max - 0.80).abs() < 1e-5);

        let line_q = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(12))
            .expect("line-2 quad");
        match line_q.geometry {
            QuadGeometry::FreeCorners(pts) => {
                let min_x = pts.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
                let max_x = pts.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max);
                let min_y = pts.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
                let max_y = pts.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max);
                assert!((min_x - 10.0).abs() < 1e-3 && (max_x - 390.0).abs() < 1e-3);
                assert!((max_y - min_y - 2.0).abs() < 1e-3);
            }
            other => panic!("expected FreeCorners for <LINE-2>, got {other:?}"),
        }
    }

    #[test]
    fn wolf35_composite_shape_high_scale_actor_attach_and_124_picture_queries() {
        let mut mgr = PictureManager::new(800, 600).unwrap();
        // #40: composite `<SQUARE>FRAME<GRADX-000-999>` parses cleanly as SquareFrame
        let sq_frame = [0x30, 1, 0, 200, 100, 1, 255, 10, 20, 100, 0];
        mgr.execute(
            150,
            &sq_frame,
            &sq_frame,
            "<SQUARE>FRAME<GRADX-000-999>",
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(mgr.picture_dimensions(1), Some([200, 100]));

        // #32: 1x1 black curtain stretched 80,000% x 60,000% -> 800x600 (never clamped to 100x100)
        let curtain = [
            0x0030_0000,
            2,
            0,
            1,
            1,
            1,
            255,
            0,
            0,
            80_000,
            0,
            0,
            0,
            0,
            0,
            100,
            100,
            100,
            60_000,
        ];
        mgr.execute(150, &curtain, &curtain, "Picture/black1x1.png", |_| {
            Ok([1, 1])
        })
        .unwrap();
        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let curtain_q = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(2))
            .expect("curtain quad");
        match curtain_q.geometry {
            QuadGeometry::Rect { width, height, .. } => {
                assert!(
                    (width - 800.0).abs() < 0.01,
                    "expected 800px width, got {width}"
                );
                assert!(
                    (height - 600.0).abs() < 0.01,
                    "expected 600px height, got {height}"
                );
            }
            other => panic!("expected Rect curtain quad, got {other:?}"),
        }
        assert_eq!(
            mgr.picture_filename_for_query(2),
            Some("Picture/black1x1.png")
        );

        // #32: `290[chara] 0x341` attaches picture 2 to actor `-2` with offset and syncs
        mgr.execute_actor_picture_attach(-2, 2, 1);
        mgr.sync_attached_actor_positions(|id| (id == -2).then_some([150, 260]));
        assert_eq!(mgr.picture_position(2).unwrap(), Some([150, 260]));

        // `124:0x4000` selectors 24 (anchor) & 33 (elapsed frames)
        assert_eq!(mgr.picture_anchor_code(2), Some(0));
        assert_eq!(mgr.picture_elapsed_frames(2), Some(0));
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap();
        assert_eq!(mgr.picture_elapsed_frames(2), Some(2));
    }

    #[test]
    fn phase2_124_0x4000_queries_and_frontmost_picture_at() {
        let mut mgr = PictureManager::new(640, 480).unwrap();

        // 1. All 7 WOLF anchor codes (`sel 24`): 0=>0, 1=>11, 2=>2, 3=>20, 4=>22, 5=>10, 6=>12
        let expected_anchors = [(0, 0), (1, 11), (2, 2), (3, 20), (4, 22), (5, 10), (6, 12)];
        for (idx, (raw_anchor, expected)) in expected_anchors.into_iter().enumerate() {
            let pid = 10 + idx as i32;
            let flags = raw_anchor << 12;
            let args = [flags, pid, 0, 1, 1, 1, 255, 0, 0, 100, 0];
            mgr.execute(150, &args, &args, "a.png", |_| Ok([32, 32]))
                .unwrap();
            assert_eq!(mgr.picture_anchor_code(pid), Some(expected));
        }

        // 2. Active existence (`sel 25`), blend mode (`sel 30`), move duration (`sel 32`), remaining (`sel 33`)
        // Create pic 100 with Sub blend (`2 << 8 = 0x200`) and duration 10
        let show100 = [0x200, 100, 10, 1, 1, 1, 255, 50, 50, 100, 0];
        mgr.execute(150, &show100, &show100, "b.png", |_| Ok([40, 40]))
            .unwrap();
        assert!(mgr.picture_exists_active(100));
        assert!(!mgr.picture_exists_active(999));
        assert_eq!(mgr.picture_blend_mode(100), Some(2));
        assert_eq!(mgr.picture_move_duration(100), Some(10));
        assert_eq!(mgr.picture_remaining_frames(100), Some(10));
        mgr.tick(3).unwrap();
        assert_eq!(mgr.picture_remaining_frames(100), Some(7));

        // 3. Delayed create stub is NOT active (`picture_exists_active == false`) until delay expires,
        //    and `min`/`max` delay frames (`sel 34`/`35`) inspect queued delays >= 1.
        let delayed_show = [0, 200, 0, 1, 1, 1, 255, 50, 50, 100, 0, 0, 0, 5];
        mgr.execute(150, &delayed_show, &delayed_show, "c.png", |_| Ok([40, 40]))
            .unwrap();
        assert!(!mgr.picture_exists_active(200));
        let fx_d3 = [0x20, 0, 100, 100, 5, 0, 0, 3];
        let fx_d8 = [0x20, 0, 90, 110, 10, 0, 0, 8];
        mgr.execute(290, &fx_d3, &fx_d3, "", |_| unreachable!())
            .unwrap();
        mgr.execute(290, &fx_d8, &fx_d8, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_min_delay_frames(100), 3);
        assert_eq!(mgr.picture_max_delay_frames(100), 8);
        assert_eq!(mgr.picture_min_delay_frames(10), -1);
        assert_eq!(mgr.picture_max_delay_frames(10), -1);

        // 4. prev_picture_id (`sel 36`) & next_picture_id (`sel 37`) over sorted picture table
        //    (IDA §2.4.2: fallback returns `id` itself; includes pending entries in table!)
        assert_eq!(mgr.prev_picture_id(10), 10);
        assert_eq!(mgr.next_picture_id(16), 100);
        assert_eq!(mgr.prev_picture_id(100), 16);
        assert_eq!(mgr.next_picture_id(100), 200);
        assert_eq!(mgr.next_picture_id(200), 200);

        // 5. frontmost_picture_at (`0x2000 sel 156/157`): priority vs ID & `-2_000_000_000` fallback
        let show101 = [0, 101, 0, 1, 1, 1, 255, 50, 50, 100, 0];
        mgr.execute(150, &show101, &show101, "d.png", |_| Ok([40, 40]))
            .unwrap();
        // Boost pic 100 draw_priority = 5 above pic 101 (priority 0)
        let prio = [0x1c0, 0, 100, 100, 5, 0, 0];
        mgr.execute(290, &prio, &prio, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.frontmost_picture_at(60.0, 60.0, true), 100); // sel 156: highest (priority, id)
        assert_eq!(mgr.frontmost_picture_at(60.0, 60.0, false), 101); // sel 157: highest id
        assert_eq!(mgr.frontmost_picture_at(500.0, 400.0, true), -2_000_000_000);
        assert_eq!(
            mgr.frontmost_picture_at(500.0, 400.0, false),
            -2_000_000_000
        );
    }

    #[test]
    fn phase2_290_copy_move_rot_offset_sawtooth_video_filters_mask_and_attach_zoom() {
        let mut mgr = PictureManager::new(640, 480).unwrap();

        // 1. `0x0F0` Copy & `0x100` Move Picture ID execute immediately (ignoring delay/dur!)
        let show1 = [0, 1, 0, 1, 1, 1, 255, 100, 120, 100, 0];
        mgr.execute(150, &show1, &show1, "hero.png", |_| Ok([32, 32]))
            .unwrap();
        let copy_cmd = [0x0F0, 99, 2, 3, 1, 0, 0, 10]; // delay=10 ignored!
        mgr.execute(290, &copy_cmd, &copy_cmd, "", |_| unreachable!())
            .unwrap();
        assert!(mgr.picture_exists_active(1));
        assert!(mgr.picture_exists_active(2));
        assert!(mgr.picture_exists_active(3));
        assert_eq!(mgr.picture_position(2).unwrap(), Some([100, 120]));
        let move_cmd = [0x100, 99, 4, 5, 1, 0, 0, 10]; // moves 1 -> 4..=5 and deletes 1!
        mgr.execute(290, &move_cmd, &move_cmd, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.picture_exists_active(1));
        assert!(mgr.picture_exists_active(4));
        assert!(mgr.picture_exists_active(5));
        // Self-only & missing source are safe no-ops:
        let self_move = [0x100, 0, 4, 4, 4, 0, 0];
        mgr.execute(290, &self_move, &self_move, "", |_| unreachable!())
            .unwrap();
        assert!(mgr.picture_exists_active(4));
        let missing_copy = [0x0F0, 0, 6, 6, 999, 0, 0];
        mgr.execute(290, &missing_copy, &missing_copy, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.picture_exists_active(6));

        // 2. `0x0B0` Rotation+Scale-Aware Local Offset:
        //    pic 10 centered at (200, 200), scale_x=200%, scale_y=100%, rot=+90° (900 tenths).
        //    Local offset (10, 0) -> (cos(90)*10*2, sin(90)*10*2) = (0, +20)!
        let show10 = [
            0x0030_1000,
            10,
            0,
            1,
            1,
            1,
            255,
            200,
            200,
            200,
            900,
            0,
            0,
            0,
            0,
            100,
            100,
            100,
            100,
        ];
        mgr.execute(150, &show10, &show10, "box.png", |_| Ok([20, 20]))
            .unwrap();
        let fx_rso = [0x0B0, 0, 10, 10, 10, 0, 0];
        mgr.execute(290, &fx_rso, &fx_rso, "", |_| unreachable!())
            .unwrap();
        let sc_rso = mgr.emit_render_scene(vec![]).unwrap();
        let q10 = sc_rso
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(10))
            .unwrap();
        match q10.geometry {
            QuadGeometry::Rect {
                x,
                y,
                width,
                height,
            } => {
                let cx = x + width * 0.5;
                let cy = y + height * 0.5;
                assert!((cx - 200.0).abs() < 0.2, "cx={cx}");
                assert!((cy - 220.0).abs() < 0.2, "cy={cy}");
            }
            other => panic!("expected Rect, got {other:?}"),
        }
        assert!(mgr.picture_contains_point(10, [200.0, 220.0]));
        assert!(!mgr.picture_contains_point(10, [200.0, 195.0]));

        // 3. `0x0D0` Additive Rotation does NOT clobber an active `150` Move rotation or duration!
        let show11 = [0, 11, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &show11, &show11, "a.png", |_| Ok([16, 16]))
            .unwrap();
        let move11 = [1, 11, 4, 0, 0, 1, 255, 0, 0, 100, 400];
        mgr.execute(150, &move11, &move11, "", |_| unreachable!())
            .unwrap();
        let rot11 = [0x0D0, 0, 11, 11, 50, 0, 0];
        mgr.execute(290, &rot11, &rot11, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_remaining_frames(11), Some(4)); // Move duration untouched!
        mgr.tick(2).unwrap();
        assert_eq!(mgr.picture_rotation(11), Some(250)); // 200 (Move) + 50 (0x0D0)
        mgr.tick(2).unwrap();
        assert_eq!(mgr.picture_rotation(11), Some(450)); // 400 (Move) + 50 (0x0D0)

        // 4. `0x060` sawtooth vs `0x050` triangle auto-flash, and clear on dur <= 0
        let fx60 = [0x60, 4, 11, 11, 100, 0, 0];
        mgr.execute(290, &fx60, &fx60, "", |_| unreachable!())
            .unwrap();
        let s0 = mgr.emit_render_scene(vec![]).unwrap();
        let q11_0 = s0
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(11))
            .unwrap();
        assert_eq!(q11_0.rgb_tint[0], 254); // sawtooth peak at phase 0 ((100 * 2.55) as i32 == 254)
        mgr.tick(1).unwrap();
        mgr.tick(1).unwrap(); // phase 2 / 4 => 50%
        let s2 = mgr.emit_render_scene(vec![]).unwrap();
        let q11_2 = s2
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(11))
            .unwrap();
        assert_eq!(q11_2.rgb_tint[0], 127);
        let fx60_stop = [0x60, 0, 11, 11, 100, 100, 100]; // dur <= 0 clears even with non-zero RGB!
        mgr.execute(290, &fx60_stop, &fx60_stop, "", |_| unreachable!())
            .unwrap();
        let s_stop = mgr.emit_render_scene(vec![]).unwrap();
        let q11_s = s_stop
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(11))
            .unwrap();
        assert_eq!(q11_s.rgb_tint[0], 0);

        // 5. `0x120`/`0x130`/`0x140` Video playback commands via `sync_video_commands`
        let show_vid = [0, 30, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(150, &show_vid, &show_vid, "Movie/op.webm", |_| {
            Ok([320, 240])
        })
        .unwrap();
        let open_cmds = mgr.sync_video_commands();
        assert!(matches!(
            open_cmds.as_slice(),
            [VideoCommand::Open { picture_id: 30, .. }]
        ));
        let v_speed = [0x120, 0, 30, 30, 150, 0, 0];
        let v_seek = [0x130, 0, 30, 30, 2500, 0, 0];
        let v_vol = [0x140, 0, 30, 30, 60, 0, 0];
        mgr.execute(290, &v_speed, &v_speed, "", |_| unreachable!())
            .unwrap();
        mgr.execute(290, &v_seek, &v_seek, "", |_| unreachable!())
            .unwrap();
        mgr.execute(290, &v_vol, &v_vol, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_movie_position_ms(30), Some(2500));
        let ctrl_cmds = mgr.sync_video_commands();
        assert!(ctrl_cmds.contains(&VideoCommand::SetSpeed {
            picture_id: 30,
            speed_pct: 150
        }));
        assert!(ctrl_cmds.contains(&VideoCommand::SetPaused {
            picture_id: 30,
            paused: false
        }));
        assert!(ctrl_cmds.contains(&VideoCommand::SeekMs {
            picture_id: 30,
            time_ms: 2500
        }));
        assert!(ctrl_cmds.contains(&VideoCommand::SetVolume {
            picture_id: 30,
            volume_pct: 60
        }));
        // Pause via speed <= 0 stops time advancement
        let v_pause = [0x120, 0, 30, 30, 0, 0, 0];
        mgr.execute(290, &v_pause, &v_pause, "", |_| unreachable!())
            .unwrap();
        let pause_cmds = mgr.sync_video_commands();
        assert!(pause_cmds.contains(&VideoCommand::SetPaused {
            picture_id: 30,
            paused: true
        }));
        mgr.tick(10).unwrap();
        assert_eq!(mgr.picture_movie_position_ms(30), Some(2500));

        // 6. Conversion filters skip Video/Shape/DynamicText & unknown mode > 28 silently no-ops
        let inv_vid = [0x180, 0, 30, 30, 0, 0, 0];
        mgr.execute(290, &inv_vid, &inv_vid, "", |_| unreachable!())
            .unwrap();
        assert!(
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(30)
                .is_empty()
        );
        let unknown_mode = [0x1F0, 0, 11, 11, 1, 2, 3];
        assert_eq!(
            mgr.execute(290, &unknown_mode, &unknown_mode, "", |_| unreachable!())
                .unwrap(),
            MediaOutcome::Applied
        );

        // 7. `290[mask]` modes 9 (`0x93`), 10 (`0xA3`), 0 (`0x03` preserves map_masked!), 11..=15 no-op
        assert!(!mgr.map_masked());
        let m9 = [0x93, 0, 0, 0, 0, 0, 0];
        mgr.execute(290, &m9, &m9, "", |_| unreachable!()).unwrap();
        assert!(mgr.map_masked());
        let m0 = [0x03, 0, 0, 0, 0, 0, 0];
        mgr.execute(290, &m0, &m0, "", |_| unreachable!()).unwrap();
        assert!(mgr.map_masked()); // IDA §3.2.2: 0x03 does NOT clear map_masked!
        let m10 = [0xA3, 0, 0, 0, 0, 0, 0];
        mgr.execute(290, &m10, &m10, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.map_masked());
        for mode in 11..=15 {
            let noop = [(mode << 4) | 3, 0, 0, 0, 0, 0, 0];
            assert_eq!(
                mgr.execute(290, &noop, &noop, "", |_| unreachable!())
                    .unwrap(),
                MediaOutcome::Applied
            );
        }

        // 8. `0x341` attach zoom (`ignore_map_zoom` false vs true) and ground Y (`layer_mode == -1`)
        let show40 = [0, 40, 0, 1, 1, 1, 255, 10, 0, 100, 0];
        let show41 = [0, 41, 0, 1, 1, 1, 255, 10, 0, 100, 0];
        mgr.execute(150, &show40, &show40, "a.png", |_| Ok([20, 20]))
            .unwrap();
        mgr.execute(150, &show41, &show41, "b.png", |_| Ok([20, 20]))
            .unwrap();
        mgr.execute_actor_picture_attach_ext(-2, 40, 1, false); // follows zoom, air pos
        mgr.execute_actor_picture_attach_ext(-2, 41, -1, true); // ignores zoom, ground pos
        mgr.sync_attached_actor_positions_ext(|id, ground_only| {
            (id == -2).then_some(if ground_only { [100, 200] } else { [100, 180] })
        });
        // Activate 200% map zoom around (0, 0)
        let zoom_cmd = [0x02, 0, 0, 0, 0, 0, 200];
        mgr.execute(290, &zoom_cmd, &zoom_cmd, "", |_| unreachable!())
            .unwrap();
        let sc_z = mgr.emit_render_scene(vec![]).unwrap();
        let q40 = sc_z
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapAttachedPicture(40))
            .unwrap();
        let q41 = sc_z
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapFloorPicture(41))
            .unwrap();
        match q40.geometry {
            QuadGeometry::Rect {
                x,
                y,
                width,
                height,
            } => {
                assert!((x - 220.0).abs() < 0.1); // (10 + 100) * 2
                assert!((y - 360.0).abs() < 0.1); // (0 + 180) * 2
                assert!((width - 40.0).abs() < 0.1); // 20 * 2
                assert!((height - 40.0).abs() < 0.1);
            }
            other => panic!("expected Rect for q40, got {other:?}"),
        }
        match q41.geometry {
            QuadGeometry::Rect {
                x,
                y,
                width,
                height,
            } => {
                assert!((x - 210.0).abs() < 0.1); // 10 + 100*2 (anchor zoomed, offset unscaled)
                assert!((y - 400.0).abs() < 0.1); // 0 + 200*2 (ground Y!)
                assert!((width - 20.0).abs() < 0.1); // unscaled!
                assert!((height - 20.0).abs() < 0.1);
            }
            other => panic!("expected Rect for q41, got {other:?}"),
        }
    }

    #[test]
    fn phase2_map_screenshot_and_xy_image_dynamic_rgba() {
        let mut mgr = PictureManager::new(640, 480).unwrap();

        // 1. `<MAP_SCREENSHOT>` and `<CUT/...><MAP_SCREENSHOT>` emit `TextureRef::MapCapture`
        let map_ss = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(
            150,
            &map_ss,
            &map_ss,
            "<MAP_SCREENSHOT>",
            |_| unreachable!(),
        )
        .unwrap();
        let map_ss_cut = [0, 2, 0, 1, 1, 1, 255, 10, 20, 100, 0];
        mgr.execute(
            150,
            &map_ss_cut,
            &map_ss_cut,
            "<CUT/X64-384/Y48-288><MAP_SCREENSHOT>",
            |_| unreachable!(),
        )
        .unwrap();

        // 2. `<XY_IMAGE/...>` and `<CUT/...><XYN_IMAGE/...>` consume `pending_dynamic_rgba`
        let img = DynamicRgbaImage {
            width: 4,
            height: 4,
            rgba: vec![255u8; 4 * 4 * 4],
        };
        mgr.set_pending_dynamic_rgba(Some(img.clone()));
        let xy1 = [0, 3, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(
            150,
            &xy1,
            &xy1,
            "<XY_IMAGE/R=1/G=2/B=3>",
            |_| unreachable!(),
        )
        .unwrap();
        mgr.set_pending_dynamic_rgba(Some(img.clone()));
        let xy2 = [0, 4, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        mgr.execute(
            150,
            &xy2,
            &xy2,
            "<CUT/X1-3/Y1-3><XYN_IMAGE/R=red>",
            |_| unreachable!(),
        )
        .unwrap();

        let scene = mgr.emit_render_scene(vec![]).unwrap();
        let q1 = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(1))
            .unwrap();
        assert!(matches!(q1.texture, TextureRef::MapCapture { .. }));
        let q2 = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(2))
            .unwrap();
        assert!(matches!(q2.texture, TextureRef::MapCapture { .. }));
        assert!((q2.uv.u_min - 0.1).abs() < 1e-4 && (q2.uv.u_max - 0.6).abs() < 1e-4);

        let q3 = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(3))
            .unwrap();
        let id3 = match q3.texture {
            TextureRef::DynamicRgba { image_id } => image_id,
            ref other => panic!("expected DynamicRgba for pic 3, got {other:?}"),
        };
        assert_eq!(scene.dynamic_images.get(&id3), Some(&img));
        let q4 = scene
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(4))
            .unwrap();
        let id4 = match q4.texture {
            TextureRef::DynamicRgba { image_id } => image_id,
            ref other => panic!("expected DynamicRgba for pic 4, got {other:?}"),
        };
        assert_ne!(id3, id4);
        assert_eq!(mgr.picture_dimensions(4), Some([2, 2]));
        assert!((q4.uv.u_min - 0.25).abs() < 1e-4 && (q4.uv.u_max - 0.75).abs() < 1e-4);

        // `ensure_monotonic_revisions` bumps DynamicRgba image_ids across save restores
        let mut restored = mgr.clone();
        restored.ensure_monotonic_revisions(&mgr);
        let sc_restored = restored.emit_render_scene(vec![]).unwrap();
        let q3_r = sc_restored
            .quads
            .iter()
            .find(|q| q.layer == RenderLayer::MapPicture(3))
            .unwrap();
        if let TextureRef::DynamicRgba { image_id } = q3_r.texture {
            assert!(image_id > id4);
        } else {
            panic!("expected DynamicRgba after restore");
        }
    }

    #[test]
    fn conversion_filter_ordered_stack_double_invert_reset_1b0_and_190_preservation() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        let create1 = [0, 1, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        let create2 = [0, 2, 0, 1, 1, 1, 255, 100, 0, 100, 0];
        mgr.execute(150, &create1, &create1, "a.png", |_| Ok([32, 32]))
            .unwrap();
        mgr.execute(150, &create2, &create2, "a.png", |_| Ok([32, 32]))
            .unwrap();

        // 1. Order matters: Pic 1 = Blur(4) -> Level, Pic 2 = Level -> Blur(4).
        let p1_blur = [0x170, 0, 1, 1, 4, 0, 0];
        let p1_level = [0x1a0, 255, 1, 1, 100, 160, 0];
        let p2_level = [0x1a0, 255, 2, 2, 100, 160, 0];
        let p2_blur = [0x170, 0, 2, 2, 4, 0, 0];
        for cmd in [p1_blur, p1_level, p2_level, p2_blur] {
            mgr.execute(290, &cmd, &cmd, "", |_| unreachable!())
                .unwrap();
        }
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        let ops1 = sc.picture_conversion_ops(1);
        let ops2 = sc.picture_conversion_ops(2);
        assert_eq!(
            ops1.as_ref(),
            &[
                ConversionFilterOp::GaussianBlur { radius: 4 },
                ConversionFilterOp::Level {
                    min: 100,
                    max: 160,
                    after_min: 0,
                    after_max: 255,
                },
            ]
        );
        assert_eq!(
            ops2.as_ref(),
            &[
                ConversionFilterOp::Level {
                    min: 100,
                    max: 160,
                    after_min: 0,
                    after_max: 255,
                },
                ConversionFilterOp::GaussianBlur { radius: 4 },
            ]
        );
        assert_ne!(ops1.as_ref(), ops2.as_ref());

        // 2. Non-conversion effect `0x0D0` + `0x190` Reset Non-Conversion Effects MUST preserve conversion filters!
        let rot = [0x0d0, 0, 1, 1, 450, 0, 0];
        mgr.execute(290, &rot, &rot, "", |_| unreachable!())
            .unwrap();
        assert_eq!(mgr.picture_rotation(1), Some(450));
        let reset_non_conv = [0x190, 0, 1, 1, 0, 0, 0];
        mgr.execute(
            290,
            &reset_non_conv,
            &reset_non_conv,
            "",
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(mgr.picture_rotation(1), Some(0));
        let sc_after_190 = mgr.emit_render_scene(vec![]).unwrap();
        assert_eq!(
            sc_after_190.picture_conversion_ops(1).as_ref(),
            ops1.as_ref(),
            "0x190 must NOT clear conversion filters"
        );

        // 3. Double adjacent `0x180` Invert cancels cleanly; non-adjacent `Invert -> Blur -> Invert` stays ordered.
        let inv1 = [0x180, 0, 1, 1, 0, 0, 0];
        mgr.execute(290, &inv1, &inv1, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(1)
                .len(),
            3
        );
        mgr.execute(290, &inv1, &inv1, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(1)
                .as_ref(),
            ops1.as_ref(),
            "consecutive 0x180 Invert must cancel out"
        );

        // 4. `0x1B0` resets conversion filters instantly while preserving non-conversion rotation effect.
        mgr.execute(290, &rot, &rot, "", |_| unreachable!())
            .unwrap();
        let reset_conv = [0x1b0, 30, 1, 1, 0, 0, 0]; // duration arg ignored -> instant
        mgr.execute(290, &reset_conv, &reset_conv, "", |_| unreachable!())
            .unwrap();
        assert!(
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(1)
                .is_empty()
        );
        assert_eq!(mgr.picture_rotation(1), Some(450));

        // 5. Non-adjacent `Invert -> Blur(2) -> Invert`, identity skipping, pure hue-lock dedup, and 32-op cap.
        let b2 = [0x170, 0, 1, 1, 2, 0, 0];
        let id_hsb = [0x150, 0, 1, 1, 0, 0, 0];
        let id_blur = [0x170, 0, 1, 1, 0, 0, 0];
        let id_lvl = [0x1a0, 255, 1, 1, 0, 255, 0];
        let hl_dup = [0x160, 0, 1, 1, 120, 0, 0];
        for cmd in [inv1, b2, inv1, id_hsb, id_blur, id_lvl, hl_dup, hl_dup] {
            mgr.execute(290, &cmd, &cmd, "", |_| unreachable!())
                .unwrap();
        }
        assert_eq!(
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(1)
                .as_ref(),
            &[
                ConversionFilterOp::Invert,
                ConversionFilterOp::GaussianBlur { radius: 2 },
                ConversionFilterOp::Invert,
                ConversionFilterOp::HsbAbsolute {
                    hue_deg: 120,
                    sat_delta: 0,
                    bright_delta: 0,
                },
            ]
        );

        // 0x0F0 Copy Picture ID preserves the full ordered stack.
        let copy_to_3 = [0x0f0, 0, 3, 3, 1, 0, 0];
        mgr.execute(290, &copy_to_3, &copy_to_3, "", |_| unreachable!())
            .unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(3)
                .as_ref(),
            mgr.emit_render_scene(vec![])
                .unwrap()
                .picture_conversion_ops(1)
                .as_ref()
        );

        // Bounded stack cap (`MAX_CONVERSION_FILTER_OPS == 32`).
        for i in 1..=50 {
            let hsb = [0x150, 0, 1, 1, i, 10, 0];
            mgr.execute(290, &hsb, &hsb, "", |_| unreachable!())
                .unwrap();
        }
        let capped = mgr.emit_render_scene(vec![]).unwrap();
        let capped_ops = capped.picture_conversion_ops(1);
        assert_eq!(
            capped_ops.len(),
            crate::render_scene::MAX_CONVERSION_FILTER_OPS
        );
        assert_eq!(
            capped_ops.last().copied(),
            Some(ConversionFilterOp::HsbRelative {
                hue_deg: 50,
                sat_delta: 10,
                bright_delta: 0,
            })
        );
    }

    #[test]
    fn legacy_picture_entry_json_deserializes_and_synthesizes_ordered_conversion_ops() {
        let mut mgr = PictureManager::new(640, 480).unwrap();
        for id in [1, 2, 3] {
            let create = [0, id, 0, 1, 1, 1, 255, 0, 0, 100, 0];
            mgr.execute(150, &create, &create, "legacy.png", |_| Ok([64, 64]))
                .unwrap();
        }

        // Inject legacy flat `hsb_filter` / `blur_radius` / `invert` / `level` & `level_filter`
        // fields without `conversion_filters` (exact `WLFWEB01` pre-stack save format).
        let mut val = serde_json::to_value(&mgr).unwrap();
        let pics = val["pictures"].as_object_mut().unwrap();

        let p1 = pics.get_mut("1").unwrap().as_object_mut().unwrap();
        p1.remove("conversion_filters");
        p1.insert(
            "hsb_filter".into(),
            serde_json::json!({
                "from": [-40, 50, -30],
                "to": [-40, 50, -30],
                "duration": 0,
                "remaining": 0,
                "hue_lock": false
            }),
        );
        p1.insert("blur_radius".into(), serde_json::json!(6));
        p1.insert("invert".into(), serde_json::json!(true));
        p1.insert("level".into(), serde_json::json!([16, 240, 32, 224]));

        let p2 = pics.get_mut("2").unwrap().as_object_mut().unwrap();
        p2.remove("conversion_filters");
        p2.insert(
            "hsb_filter".into(),
            serde_json::json!({
                "from": [0, 0, 0],
                "to": [0, 0, 0],
                "duration": 0,
                "remaining": 0,
                "hue_lock": true
            }),
        );
        p2.insert("level_filter".into(), serde_json::json!([40, 210, 10, 250]));

        let p3 = pics.get_mut("3").unwrap().as_object_mut().unwrap();
        p3.remove("conversion_filters");
        p3.insert("blur_radius".into(), serde_json::json!(0));
        p3.insert("invert".into(), serde_json::json!(false));

        let mut restored: PictureManager = serde_json::from_value(val).unwrap();
        let sc = restored.emit_render_scene(vec![]).unwrap();
        assert_eq!(
            sc.picture_conversion_ops(1).as_ref(),
            &[
                ConversionFilterOp::HsbRelative {
                    hue_deg: -40,
                    sat_delta: 50,
                    bright_delta: -30,
                },
                ConversionFilterOp::Level {
                    min: 16,
                    max: 240,
                    after_min: 32,
                    after_max: 224,
                },
                ConversionFilterOp::Invert,
                ConversionFilterOp::GaussianBlur { radius: 6 },
            ]
        );
        assert_eq!(
            sc.picture_conversion_ops(2).as_ref(),
            &[
                ConversionFilterOp::HsbAbsolute {
                    hue_deg: 0,
                    sat_delta: 0,
                    bright_delta: 0,
                },
                ConversionFilterOp::Level {
                    min: 40,
                    max: 210,
                    after_min: 10,
                    after_max: 250,
                },
            ]
        );
        assert!(sc.picture_conversion_ops(3).is_empty());

        // Pushing a new filter onto a legacy-deserialized entry appends after synthesized ops.
        let post_inv = [0x180, 0, 1, 1, 0, 0, 0];
        restored
            .execute(290, &post_inv, &post_inv, "", |_| unreachable!())
            .unwrap();
        let sc2 = restored.emit_render_scene(vec![]).unwrap();
        assert_eq!(sc2.picture_conversion_ops(1).len(), 5);
        assert_eq!(
            sc2.picture_conversion_ops(1).last().copied(),
            Some(ConversionFilterOp::Invert)
        );

        // Re-serializing writes compact `conversion_filters` without dead legacy fields.
        let re_val = serde_json::to_value(&restored).unwrap();
        let re_p1 = re_val["pictures"]["1"].as_object().unwrap();
        assert!(re_p1.contains_key("conversion_filters"));
        assert!(!re_p1.contains_key("hsb_filter"));
        assert!(!re_p1.contains_key("blur_radius"));
        assert!(!re_p1.contains_key("invert"));
        assert!(!re_p1.contains_key("level"));
    }

    #[test]
    fn cmp3x_p0_same_tick_delete_position_and_attached_actor_layer_orphan() {
        let mut mgr = PictureManager::new(1280, 720).unwrap();

        // 1. P0 (`やけくそ料理人と不良債権` CE#74): `op=150 delete (dur=0)` marks picture non-existent
        //    and hidden from render immediately, yet preserves `picture_position` on the same tick
        //    until `tick()` purges it.
        let show = [0, 100_000, 0, 1, 1, 1, 255, 320, 480, 100, 0];
        mgr.execute(150, &show, &show, "card.png", |_| Ok([120, 160]))
            .unwrap();
        assert_eq!(mgr.picture_position(100_000).unwrap(), Some([320, 480]));
        let del = [2, 100_000, 0];
        mgr.execute(150, &del, &del, "", |_| unreachable!())
            .unwrap();
        assert!(!mgr.picture_exists(100_000));
        assert_eq!(mgr.picture_count(), 0);
        assert_eq!(mgr.picture_position(100_000).unwrap(), Some([320, 480]));
        assert!(mgr.emit_render_scene(vec![]).unwrap().quads.is_empty());
        mgr.tick(1).unwrap();
        assert_eq!(mgr.picture_position(100_000).unwrap(), None);

        // 2. P0/P1 (`いつか見た夢` CE#381): UI-range `pic_id = 2_020_000` attached to a map event
        //    sorts on `MapAttachedPicture` strictly below UI menus (`UiPicture(900_000)`),
        //    hides when missing instead of leaking at `(0,0)`, and stays hidden once orphaned by
        //    a cross-map transfer while player (`-2`) attachments survive.
        let show_icon = [0, 2_020_000, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        let show_player_icon = [0, 2_020_001, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        let show_menu = [0, 900_000, 0, 1, 1, 1, 255, 0, 0, 100, 0];
        for (args, path) in [
            (show_icon, "icon.png"),
            (show_player_icon, "picon.png"),
            (show_menu, "menu.png"),
        ] {
            mgr.execute(150, &args, &args, path, |_| Ok([32, 32]))
                .unwrap();
        }
        mgr.execute_actor_picture_attach(4, 2_020_000, 1);
        mgr.execute_actor_picture_attach(-2, 2_020_001, 1);
        mgr.sync_attached_actor_positions_ext(|id, _| match id {
            4 => Some([400, 300]),
            -2 => Some([200, 200]),
            _ => None,
        });
        let sc = mgr.emit_render_scene(vec![]).unwrap();
        let icon_pos = sc
            .quads
            .iter()
            .position(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_000))
            .expect("attached event icon on MapAttachedPicture");
        let menu_pos = sc
            .quads
            .iter()
            .position(|q| q.layer == RenderLayer::UiPicture(900_000))
            .expect("modal menu on UiPicture");
        assert!(
            icon_pos < menu_pos,
            "attached map icon must render beneath UI menus"
        );

        // Missing actor hides instead of jumping to (0, 0).
        mgr.sync_attached_actor_positions_ext(|id, _| (id == -2).then_some([200, 200]));
        let sc_missing = mgr.emit_render_scene(vec![]).unwrap();
        assert!(
            !sc_missing
                .quads
                .iter()
                .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_000))
        );
        assert!(
            sc_missing
                .quads
                .iter()
                .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_001))
        );

        // Cross-map transfer orphans event attachments (`actor_id >= 0`) even if destination map
        // happens to have an event with the same numeric ID `4`.
        mgr.mark_map_event_attachments_orphaned();
        mgr.sync_attached_actor_positions_ext(|id, _| match id {
            4 => Some([100, 100]),
            -2 => Some([250, 250]),
            _ => None,
        });
        let sc_xfer = mgr.emit_render_scene(vec![]).unwrap();
        assert!(
            !sc_xfer
                .quads
                .iter()
                .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_000))
        );
        assert!(
            sc_xfer
                .quads
                .iter()
                .any(|q| q.layer == RenderLayer::MapAttachedPicture(2_020_001))
        );
    }

    #[test]
    fn cmp3x_commit5a_empty_show_removes_existing_and_move_applies_pattern() {
        let mut mgr = PictureManager::new(320, 240).unwrap();
        let lookup = |p: &str| match p {
            "Picture/btn.png" => Ok([200, 100]),
            _ => Err(format!("missing {p}")),
        };
        // Show 2-frame vertical sheet at pattern 1 (`btn.png`, div_x=1, div_y=2).
        let show_args = [0, 10, 0, 1, 2, 1, 255, 100, 100, 100, 0];
        mgr.execute(150, &show_args, &show_args, "Picture/btn.png", lookup)
            .unwrap();
        assert_eq!(mgr.pictures[&10].frames.as_ref().unwrap().current, 1);

        // `op=150` Move (`operation == 1`, `flags = 1`) updates `pattern` from `args[5] = 2`.
        let move_args = [1, 10, 0, 0, 0, 2, 255, 100, 100, 100, 0];
        mgr.execute(150, &move_args, &move_args, "", lookup)
            .unwrap();
        assert_eq!(mgr.pictures[&10].frames.as_ref().unwrap().current, 2);

        // `op=150` Show with empty path removes existing slot 10 before returning lookup error.
        let empty_args = [0, 10, 0, 1, 1, 1, 255, 100, 100, 100, 0];
        assert!(
            mgr.execute(150, &empty_args, &empty_args, "", lookup)
                .is_err()
        );
        assert!(!mgr.picture_exists(10));
    }
}
