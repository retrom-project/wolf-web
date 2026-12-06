//! Pure state machine for WOLF pictures (`150`/`290`), screen tone/flash (`151`), and
//! transitions (`160..162`), emitting GPU-ready [`RenderScene`] draw lists with ZERO CPU
//! pixel blending.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_media.rs`, `native_media/screen.rs`:
//! `A18DF0`, `98A2F0`, `996470`, `996B80`, `964370`, `9652B0`, `A1AF40`).

use crate::render_scene::{
    BlendMode, DrawQuad, GradientSpec, NineSliceSpec, QuadGeometry, RenderLayer, RenderScene,
    SceneZoom, ScreenFlash, ScreenMaskOp, TextureRef, TransitionKind, TransitionState, UvRect,
};
use crate::rich_text::TextReveal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

const MAX_DURATION: i32 = 1_000_000;
const MAX_PICTURES: usize = 4096;
const MAX_QUEUED: usize = 4096;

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

/// Logical texture source owned by a picture entry (never holds RGBA pixel buffers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PictureSource {
    Image {
        path: String,
        sheet_size: [u32; 2],
    },
    Gradient(GradientSpec),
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
    },
    Screenshot {
        capture_id: u64,
        size: [u32; 2],
    },
}

impl PictureSource {
    /// Returns the logical pixel dimensions `[width, height]` of the picture (before frame division).
    pub const fn full_dimensions(&self) -> [u32; 2] {
        match self {
            Self::Image { sheet_size, .. } => *sheet_size,
            Self::Gradient(g) => [g.width, g.height],
            Self::NineSlice(n) => [n.width, n.height],
            Self::DynamicText { size, .. }
            | Self::Video { size, .. }
            | Self::Screenshot { size, .. } => *size,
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

/// Horizontal strip frame animation state (`997162..997391`), emitting UV slices with zero copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FrameAnimation {
    columns: i32,
    base: i32,
    first: i32,
    last: i32,
    current: i32,
    remaining: i32,
    duration: i32,
    mode: i32,
}

impl FrameAnimation {
    fn validate(&self, sheet_width: u32) -> Result<(), PictureError> {
        validate_duration(self.duration)?;
        if self.columns <= 0
            || self.columns > 4096
            || !sheet_width.is_multiple_of(self.columns as u32)
            || !(1..=self.columns).contains(&self.base)
            || (self.duration > 0
                && (!(1..=self.columns).contains(&self.first)
                    || !(1..=self.columns).contains(&self.last)
                    || !(self.first.min(self.last)..=self.first.max(self.last))
                        .contains(&self.current)
                    || self.remaining <= 0
                    || self.remaining > self.duration
                    || !matches!(self.mode, -2 | 0 | 1 | 2)))
        {
            return Err(PictureError::InvalidState(
                "invalid horizontal frame animation".into(),
            ));
        }
        Ok(())
    }

    fn active_cell_zero_based(&self) -> u32 {
        let one_based = if self.duration > 0 {
            self.current
        } else {
            self.base
        };
        (one_based - 1).max(0) as u32
    }

    fn uv_rect(&self) -> UvRect {
        let cols = self.columns.max(1) as f32;
        let idx = self.active_cell_zero_based() as f32;
        UvRect {
            u_min: idx / cols,
            v_min: 0.0,
            u_max: (idx + 1.0) / cols,
            v_max: 1.0,
        }
    }

    fn cell_dimensions(&self, sheet_size: [u32; 2]) -> [u32; 2] {
        [sheet_size[0] / self.columns.max(1) as u32, sheet_size[1]]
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
                ))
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
}

impl ColorEffect {
    fn current(self) -> [i32; 3] {
        if self.duration <= 0 {
            return [0; 3];
        }
        self.channels.map(|c| {
            (f64::from(2 * (c - 100)) * 2.55 * f64::from((self.phase - self.duration).abs())
                / f64::from(self.duration)) as i32
        })
    }

    fn tick(&mut self) {
        if self.duration > 0 {
            self.phase = (self.phase + 1) % (self.duration * 2);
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
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TransitionSlot {
    kind: i32,
    duration: i32,
    gate: bool,
    black_backdrop: bool,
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
    pending_captures: Vec<CaptureRequest>,
    #[serde(skip)]
    pending_text_reveal: Option<TextReveal>,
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
            pending_captures: Vec::new(),
            pending_text_reveal: None,
        })
    }

    pub const fn viewport(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub fn set_camera_offset(&mut self, offset: [i32; 2]) {
        self.camera_offset = offset;
    }

    pub const fn camera_offset(&self) -> [i32; 2] {
        self.camera_offset
    }

    pub fn set_screen_shake(&mut self, shake: [f32; 2]) {
        self.screen_shake = shake;
    }

    pub const fn screen_shake(&self) -> [f32; 2] {
        self.screen_shake
    }

    pub fn picture_count(&self) -> usize {
        self.pictures.len()
    }

    pub fn picture_exists(&self, id: i32) -> bool {
        self.pictures.contains_key(&id)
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
    pub fn picture_position(&self, id: i32) -> Result<Option<[i32; 2]>, PictureError> {
        let Some(entry) = self.pictures.get(&id).filter(|p| !p.pending && !p.deleted()) else {
            return Ok(None);
        };
        let cur = entry.current();
        if entry.map_relative {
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

    /// Returns the effective screen position including swing and offset effects.
    pub fn picture_effect_position(&self, id: i32) -> Result<Option<[i32; 2]>, PictureError> {
        let Some(mut pos) = self.picture_position(id)? else {
            return Ok(None);
        };
        let entry = &self.pictures[&id];
        let swing = entry.swing.map(SwingState::offset).unwrap_or((0, 0));
        let offset = entry.offset_effect.current();
        pos[0] = (pos[0] as f32 + swing.0 as f32 + offset[0]) as i32;
        pos[1] = (pos[1] as f32 + swing.1 as f32 + offset[1]) as i32;
        Ok(Some(pos))
    }

    /// Returns `1` if picture `id`'s text reveal is finished (or not a text picture), `0` otherwise.
    pub fn picture_text_finished(&self, id: i32) -> i32 {
        match self.pictures.get(&id).and_then(|p| p.text_reveal.as_ref()) {
            Some(text) if !text.finished() => 0,
            _ => 1,
        }
    }

    pub const fn transition_active(&self) -> bool {
        self.transition.active
    }

    /// Returns `true` when an active transition blocks VM execution.
    pub const fn vm_blocked(&self) -> bool {
        self.transition.active && (self.transition.gate || self.transition.black_backdrop)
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

    fn allocate_capture(&mut self) -> u64 {
        let id = self.next_capture_id;
        self.next_capture_id = self.next_capture_id.saturating_add(1);
        self.pending_captures.push(CaptureRequest {
            capture_id: id,
            viewport: [self.width, self.height],
        });
        id
    }

    /// Starts a map transfer transition (`A18560` high nibble `1` = normal, `2` = black backdrop).
    pub fn map_transition(&mut self, flags: i32) -> Result<bool, PictureError> {
        let mode = (flags >> 4) & 0xf;
        if !matches!(mode, 1 | 2) || self.transition.active {
            return Ok(false);
        }
        let capture_id = self.allocate_capture();
        self.transition.prepared_capture = Some(capture_id);
        self.transition.active = true;
        self.transition.timer = self.transition.duration;
        self.transition.draw_timer = self.transition.duration;
        self.transition.active_duration = self.transition.duration;
        self.transition.active_kind = self.transition.kind;
        self.transition.active_mask_path = self.transition.mask_path.clone();
        self.transition.black_backdrop = mode == 2;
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
            150 => self.execute_picture(raw_args, resolved_args, text, &mut image_dimensions),
            290 if raw_args.first().is_some_and(|flags| flags & 15 == 3) => {
                self.execute_screen_mask(raw_args, resolved_args, text)
            }
            290 if raw_args.first() == Some(&2) && (7..=8).contains(&resolved_args.len()) => {
                validate_duration(resolved_args[1])?;
                self.scene_zoom.set(
                    [resolved_args[4], resolved_args[5], resolved_args[6].max(1)],
                    resolved_args[1],
                );
                Ok(MediaOutcome::Applied)
            }
            290 => self.execute_picture_effect(raw_args, resolved_args, text),
            160 => self.execute_transition_config(raw_args, resolved_args, text, &mut image_dimensions),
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
            resolved_args[2]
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
        if args.len() != 7 || raw[0] & !0xff3 != 0 {
            return Err(PictureError::Unsupported(
                "290 unsupported screen-mask form".into(),
            ));
        }
        let mode = (raw[0] >> 4) & 255;
        match mode {
            0 => {
                for picture in self.pictures.values_mut() {
                    picture.masked = false;
                }
                self.screen_mask_ops.clear();
                self.screen_mask_ops.push(ScreenMaskOp::Clear);
            }
            1 | 2 => {
                let first = args[2].min(args[3]);
                let last = args[2].max(args[3]);
                if first <= last {
                    for (_, picture) in self.pictures.range_mut(first..=last) {
                        picture.masked = mode == 1;
                    }
                }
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
                if !matches!(args[6], 0 | 1) || text.is_empty() {
                    return Err(PictureError::InvalidArgs(
                        "290 screen mask requires resource path and origin 0/1".into(),
                    ));
                }
                let centered = args[6] == 1;
                let texture = TextureRef::ImagePath(text.to_owned());
                let op = if mode == 5 {
                    ScreenMaskOp::AndImage {
                        texture,
                        x: args[4],
                        y: args[5],
                        centered,
                    }
                } else {
                    ScreenMaskOp::OrImage {
                        texture,
                        x: args[4],
                        y: args[5],
                        centered,
                    }
                };
                self.screen_mask_ops.push(op);
            }
            _ => {
                return Err(PictureError::Unsupported(format!(
                    "290 unsupported screen-mask mode {mode}"
                )))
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
        if !(7..=8).contains(&args.len())
            || !matches!(
                raw[0],
                0 | 0x10
                    | 0x20
                    | 0x30
                    | 0x40
                    | 0x50
                    | 0x70
                    | 0x80
                    | 0x90
                    | 0xa0
                    | 0xc0
                    | 0xe0
                    | 0x110
            )
            || !text.is_empty()
        {
            return Err(PictureError::Unsupported(format!(
                "290 unsupported picture effect form {:#x}",
                raw.first().copied().unwrap_or(0)
            )));
        }
        let delay = args.get(7).copied().unwrap_or(0).max(0);
        validate_duration(delay)?;
        validate_duration(args[1])?;
        if delay > 0 {
            let ids: Vec<_> = self
                .pictures
                .range(args[2].min(args[3])..=args[2].max(args[3]))
                .map(|(&id, _)| id)
                .collect();
            if self.queued.len() + ids.len() > MAX_QUEUED {
                return Err(PictureError::LimitExceeded(
                    "queued picture command limit".into(),
                ));
            }
            for id in ids {
                let mut resolved = args.to_vec();
                resolved[2] = id;
                resolved[3] = id;
                resolved[7] = 0;
                self.queued.push(QueuedCommand {
                    opcode: 290,
                    raw: resolved.clone(),
                    args: resolved,
                    text: String::new(),
                    prepared_source: None,
                    text_reveal: None,
                    delay,
                });
            }
            return Ok(MediaOutcome::Applied);
        }

        let first = args[2].min(args[3]);
        let last = args[2].max(args[3]);

        match raw[0] {
            0x00 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_overlay = Some(ColorOverlay {
                        channels: [args[4], args[5], args[6]].map(|v| (v / 2 + 100).clamp(0, 200)),
                        duration: args[1],
                        remaining: args[1],
                    });
                }
            }
            0x40 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.zoom.set([args[4], args[5], args[6]], args[1]);
                }
            }
            0xe0 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.opacity_effect.set([args[4]; 2], args[1]);
                }
            }
            0x110 => {
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.color_flash = Some(ColorFlash {
                        channels: [args[4], args[5], args[6]].map(|v| (v / 2 + 100).clamp(0, 200)),
                        duration: args[1],
                        remaining: args[1],
                    });
                }
            }
            0x70 => {
                validate_duration(args[6])?;
                if args[4..6].iter().any(|v| v.unsigned_abs() > 1600) {
                    return Err(PictureError::LimitExceeded(
                        "290 scale pulse exceeds limit".into(),
                    ));
                }
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.scale_pulse = Some(ScalePulse {
                        amount: [args[4], args[5]],
                        duration: args[1],
                        remaining: 2 * args[1],
                        pause: args[6],
                    });
                }
            }
            0x10 | 0x20 | 0x50 | 0xc0 => {
                if raw[0] == 0xc0
                    && (args[6] != 0 || args[4..6].iter().any(|v| !(1..=1600).contains(v)))
                {
                    return Err(PictureError::InvalidArgs(
                        "290 scale effect requires bounded positive percentages".into(),
                    ));
                }
                if raw[0] == 0x20 && args[4..6].iter().any(|v| v.unsigned_abs() > 32768) {
                    return Err(PictureError::LimitExceeded(
                        "290 offset effect exceeds displacement limit".into(),
                    ));
                }
                if matches!(raw[0], 0x10 | 0x50)
                    && args[4..7].iter().any(|v| !(-100..=100).contains(v))
                {
                    return Err(PictureError::InvalidArgs(
                        "290 color effect exceeds channel range -100..=100".into(),
                    ));
                }
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    match raw[0] {
                        0x10 => entry
                            .color_transition
                            .set([args[4], args[5], args[6]], args[1]),
                        0xc0 => entry.scale_effect.set([args[4], args[5]], args[1]),
                        0x20 => entry.offset_effect.set([args[4], args[5]], args[1]),
                        _ => {
                            entry.color_effect = Some(ColorEffect {
                                channels: [args[4], args[5], args[6]]
                                    .map(|v| (v / 2 + 100).clamp(0, 200)),
                                duration: args[1],
                                phase: 0,
                            });
                        }
                    }
                }
            }
            0x80 | 0x90 | 0xa0 => {
                if args[6] != 0 {
                    return Err(PictureError::InvalidArgs(
                        "290 frame animation requires neutral third parameter".into(),
                    ));
                }
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    if let Some(frames) = &mut entry.frames {
                        if args[1] > 0
                            && (!(1..=frames.columns).contains(&args[4])
                                || !(1..=frames.columns).contains(&args[5]))
                        {
                            return Err(PictureError::InvalidArgs(
                                "290 frame animation range exceeds strip columns".into(),
                            ));
                        }
                        frames.duration = args[1];
                        frames.remaining = args[1];
                        frames.first = args[4];
                        frames.last = args[5];
                        frames.current = args[4];
                        frames.mode = (raw[0] >> 4) - 8;
                    } else if args[1] > 0 {
                        return Err(PictureError::InvalidArgs(
                            "290 nonzero frame animation requires divided picture".into(),
                        ));
                    }
                }
            }
            0x30 => {
                let leg = args[1].max(1);
                if leg > MAX_DURATION
                    || !(-32768..=32768).contains(&args[4])
                    || !(-32768..=32768).contains(&args[5])
                {
                    return Err(PictureError::LimitExceeded(
                        "290 swing exceeds duration/displacement limits".into(),
                    ));
                }
                for (_, entry) in self.pictures.range_mut(first..=last) {
                    entry.swing = Some(SwingState {
                        x: args[4],
                        y: args[5],
                        count: args[6],
                        leg,
                        remaining: leg * 2,
                    });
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
        image_dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    ) -> Result<PictureSource, PictureError> {
        if screenshot {
            let capture_id = self.allocate_capture();
            Ok(PictureSource::Screenshot {
                capture_id,
                size: [self.width, self.height],
            })
        } else if text_picture {
            let size = if let Some(reveal) = &self.pending_text_reveal {
                [reveal.width, reveal.height]
            } else {
                image_dimensions(text).map_err(PictureError::AssetLookup)?
            };
            let revision = self
                .pictures
                .get(&id)
                .and_then(|p| match &p.source {
                    PictureSource::DynamicText { revision, .. } => Some(revision.saturating_add(1)),
                    _ => None,
                })
                .unwrap_or(1);
            Ok(PictureSource::DynamicText {
                picture_id: id,
                source_text: text.to_owned(),
                revision,
                size,
            })
        } else if generated {
            if text.starts_with('<') {
                let spec = GradientSpec::parse(text, args[3], args[4])
                    .map_err(PictureError::InvalidArgs)?;
                Ok(PictureSource::Gradient(spec))
            } else {
                let skin_size = image_dimensions(text).map_err(PictureError::AssetLookup)?;
                let spec = NineSliceSpec::new(text, skin_size, args[3], args[4])
                    .map_err(PictureError::InvalidArgs)?;
                Ok(PictureSource::NineSlice(spec))
            }
        } else {
            let sheet_size = image_dimensions(text).map_err(PictureError::AssetLookup)?;
            if sheet_size[0] == 0 || sheet_size[1] == 0 {
                return Err(PictureError::InvalidArgs(
                    "picture image dimensions must be non-zero".into(),
                ));
            }
            Ok(PictureSource::Image {
                path: text.to_owned(),
                sheet_size,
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
            if args.len() != if range { 3 } else { 2 } || !text.is_empty() {
                return Err(PictureError::Unsupported(format!(
                    "150 unsupported queue-clear form {flags:#x}"
                )));
            }
            let first = args[1];
            let last = if range { args[2] } else { first };
            self.queued.retain(|cmd| {
                !(first.min(last)..=first.max(last)).contains(&cmd.picture_id())
            });
            return Ok(MediaOutcome::Applied);
        }
        if args.len() < 3 {
            return Err(PictureError::InvalidArgs(
                "150 requires flags, picture ID and duration".into(),
            ));
        }
        let duration = args[2];
        validate_duration(duration)?;
        if operation == 2 {
            return self.delete_picture(flags, args, text);
        }
        let id = args[1];
        validate_picture_layer(id)?;
        let allowed = if operation == 1 {
            0x0171_ff31
        } else {
            0x0271_ff30
        };
        if operation > 1 || flags & !allowed != 0 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported flags {flags:#x}"
            )));
        }
        let variable_path = flags & 0x10 != 0;
        if operation == 0 && !matches!((flags >> 4) & 15, 0..=3) {
            return Err(PictureError::Unsupported(
                "150 unsupported content variant".into(),
            ));
        }
        let generated = operation == 0 && (flags >> 4) & 15 == 3;
        let text_picture = operation == 0 && (flags >> 4) & 15 == 2;
        let screenshot = operation == 0 && !generated && !text_picture && text == "<SCREENSHOT>";
        let blend_raw = (flags >> 8) & 15;
        if !matches!(blend_raw, 0..=3 | 15) {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported blend {blend_raw}"
            )));
        }
        if args.len() != 11
            && args.len() != 15
            && args.len() != 18
            && args.len() != 19
            && !(variable_path && args.len() == 12)
        {
            return Err(PictureError::InvalidArgs(format!(
                "150 unexpected argument count {}",
                args.len()
            )));
        }
        let range = flags & 0x0100_0000 != 0;
        let delay = if args.len() >= 15 {
            let neutral = (matches!(args.len(), 18 | 19) && raw[12] == 0x0200_0000)
                || (args.len() == 15 && raw[12] == 0x0100_0000);
            if !neutral || (!variable_path && args[11] != 0) || (!range && args[14] != 0) {
                return Err(PictureError::Unsupported(
                    "150 unsupported extended picture layout".into(),
                ));
            }
            validate_duration(args[13])?;
            args[13]
        } else {
            0
        };
        let anchor = (flags >> 12) & 15;
        if anchor > 6 {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported anchor {anchor}"
            )));
        }
        if operation == 0
            && !generated
            && !text_picture
            && (!(1..=4096).contains(&args[3])
                || args[4] != 1
                || !(1..=args[3]).contains(&args[5]))
        {
            return Err(PictureError::InvalidArgs(
                "150 divided picture requires valid horizontal strip and cell".into(),
            ));
        }

        let scale_mode = (flags >> 20) & 15;
        let (scale_x, scale_y) = match scale_mode {
            0 => (args[9], args[9]),
            1 => (100, args[9]),
            2 => (args[9], 100),
            3 if args.len() == 19 => (args[9], args[18]),
            4 => (-1_000_000, -1_000_000),
            _ => {
                return Err(PictureError::Unsupported(
                    "150 unsupported scale mode".into(),
                ))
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
        let valid_scale = |s: i32| (-1600..=1600).contains(&s) || (operation == 1 && s == -1_000_000);
        if !((0..=255).contains(&args[6]) || args[6] == -1_000_000)
            || !valid_scale(scale_x)
            || !valid_scale(scale_y)
            || !(args[10].unsigned_abs() <= 36_000 || args[10] == -1_000_000)
        {
            return Err(PictureError::InvalidArgs(
                "150 opacity, scale, or rotation out of bounds".into(),
            ));
        }
        if args[7].unsigned_abs() > 1_000_000 || args[8].unsigned_abs() > 1_000_000 {
            return Err(PictureError::InvalidArgs(
                "150 coordinates out of bounds".into(),
            ));
        }

        if range {
            if operation != 1 || args.len() < 15 {
                return Err(PictureError::InvalidArgs(
                    "150 range requires extended move".into(),
                ));
            }
            let end = args[14];
            let ids: Vec<_> = self
                .pictures
                .range(id.min(end)..=id.max(end))
                .map(|(&pic_id, _)| pic_id)
                .collect();
            let mut one_raw = raw.to_vec();
            let mut one_args = args.to_vec();
            one_raw[0] &= !0x0100_0000;
            one_args[0] &= !0x0100_0000;
            one_raw[14] = 0;
            one_args[14] = 0;
            for pic_id in ids {
                one_args[1] = pic_id;
                self.execute_picture_inner(&one_raw, &one_args, text, None, image_dimensions)?;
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
                    && (text.is_empty() || (!generated && !screenshot && text.starts_with('<')))
                {
                    return Err(PictureError::InvalidArgs(
                        "150 requires a resolved resource path".into(),
                    ));
                }
                let src = self.build_source(
                    id,
                    text,
                    args,
                    generated,
                    text_picture,
                    screenshot,
                    image_dimensions,
                )?;
                let [w, h] = src.full_dimensions();
                if u64::from(w) * u64::from(scale_x.unsigned_abs()) / 100 > 32768
                    || u64::from(h) * u64::from(scale_y.unsigned_abs()) / 100 > 32768
                {
                    return Err(PictureError::LimitExceeded(
                        "150 scaled picture exceeds renderer limit".into(),
                    ));
                }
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
                let frames = if !generated && !text_picture && args[3] > 1 {
                    let frames = FrameAnimation {
                        columns: args[3],
                        base: args[5],
                        first: 1,
                        last: 1,
                        current: args[5],
                        remaining: 0,
                        duration: 0,
                        mode: 0,
                    };
                    frames.validate(src.full_dimensions()[0])?;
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
                        opacity_effect: AxisTween::constant([0, 0]),
                        color_effect: None,
                        color_flash: None,
                        color_overlay: None,
                        color_transition: ColorTransition::default(),
                        pending: true,
                        masked: false,
                        map_relative: false,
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
            x: args[7],
            y: args[8],
            scale: scale_x,
            scale_y,
            rotation: args[10],
            opacity: args[6],
            color: if args.len() >= 18 {
                std::array::from_fn(|i| (f64::from(args[15 + i].clamp(0, 200) - 100) * 2.55) as i32)
            } else {
                [0; 3]
            },
        };

        if operation == 0 {
            let previous = self.pictures.get(&id);
            if to.opacity == -1_000_000 {
                to.opacity = previous.map_or(255, |p| p.to.opacity);
            }
            if to.rotation == -1_000_000 {
                to.rotation = previous.map_or(0, |p| p.to.rotation);
            }
        }

        if operation == 1 {
            let entry = self
                .pictures
                .get_mut(&id)
                .ok_or_else(|| PictureError::InvalidArgs(format!("move of absent picture {id}")))?;
            if entry.deleted() {
                return Err(PictureError::InvalidState(format!(
                    "150 move of deleted picture {id}"
                )));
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
            }
            entry.to = to;
            if let Some(b) = BlendMode::from_wolf_code(blend_raw) {
                entry.blend = b;
            }
            entry.duration = duration;
            entry.remaining = duration;
            entry.deleting = false;
            return Ok(MediaOutcome::Applied);
        }

        if !text_picture
            && (text.is_empty() || (!generated && !screenshot && text.starts_with('<')))
        {
            return Err(PictureError::InvalidArgs(
                "150 requires a resolved resource path".into(),
            ));
        }
        if self.pictures.len() >= MAX_PICTURES && !self.pictures.contains_key(&id) {
            return Err(PictureError::LimitExceeded("picture count limit".into()));
        }

        let source = match preloaded_source {
            Some(src) => src,
            None => self.build_source(
                id,
                text,
                args,
                generated,
                text_picture,
                screenshot,
                image_dimensions,
            )?,
        };
        let frames = if !generated && !text_picture && args[3] > 1 {
            let mut frames = FrameAnimation {
                columns: args[3],
                base: args[5],
                first: 1,
                last: 1,
                current: args[5],
                remaining: 0,
                duration: 0,
                mode: 0,
            };
            frames.validate(source.full_dimensions()[0])?;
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
            frames.validate(source.full_dimensions()[0])?;
            Some(frames)
        } else {
            None
        };

        let [w, h] = if let Some(f) = &frames {
            f.cell_dimensions(source.full_dimensions())
        } else {
            source.full_dimensions()
        };
        if u64::from(w) * u64::from(scale_x.unsigned_abs()) / 100 > 32768
            || u64::from(h) * u64::from(scale_y.unsigned_abs()) / 100 > 32768
        {
            return Err(PictureError::LimitExceeded(
                "150 scaled picture exceeds renderer limit".into(),
            ));
        }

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
        if relative
            && let Some(prev) = previous
        {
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

        let swing = previous.and_then(|p| p.swing);
        let scale_effect = previous.map_or(AxisTween::constant([100, 100]), |p| p.scale_effect);
        let scale_pulse = previous.and_then(|p| p.scale_pulse);
        let offset_effect = previous.map_or(AxisTween::constant([0, 0]), |p| p.offset_effect);
        let color_effect = previous.and_then(|p| p.color_effect);
        let color_flash = previous.and_then(|p| p.color_flash);
        let color_overlay = previous.and_then(|p| p.color_overlay);
        let opacity_effect = previous.map_or(AxisTween::constant([0, 0]), |p| p.opacity_effect);
        let color_transition = previous.map(|p| p.color_transition).unwrap_or_default();
        let zoom = previous.map(|p| p.zoom).unwrap_or_default();
        let masked = previous.is_some_and(|p| p.masked);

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
                opacity_effect,
                color_effect,
                color_flash,
                color_overlay,
                color_transition,
                pending: false,
                masked,
                map_relative,
            },
        );
        Ok(MediaOutcome::Applied)
    }

    fn delete_picture(
        &mut self,
        flags: u32,
        args: &[i32],
        text: &str,
    ) -> Result<MediaOutcome, PictureError> {
        let range = flags & 0x0100_0000 != 0;
        if flags & !0x0301_ff32 != 0
            || (!range && !matches!(args.len(), 3 | 4))
            || (range && (args.len() != 6 || args[4] != 0))
            || !text.is_empty()
        {
            return Err(PictureError::Unsupported(format!(
                "150 unsupported delete form {flags:#x}"
            )));
        }
        let delay = args.get(3).copied().unwrap_or(0).max(0);
        validate_duration(delay)?;
        let end = if range { args[5] } else { args[1] };
        let first = args[1].min(end);
        let last = args[1].max(end);
        if last < first {
            return Ok(MediaOutcome::Applied);
        }
        let ids: Vec<_> = self
            .pictures
            .range(first..=last)
            .map(|(&id, _)| id)
            .collect();
        if delay > 0 && self.queued.len() + ids.len() > MAX_QUEUED {
            return Err(PictureError::LimitExceeded(
                "queued picture command limit".into(),
            ));
        }
        for id in ids {
            if delay > 0 {
                let command = vec![2, id, args[2]];
                self.queued.push(QueuedCommand {
                    opcode: 150,
                    raw: command.clone(),
                    args: command,
                    text: String::new(),
                    prepared_source: None,
                    text_reveal: None,
                    delay,
                });
            } else {
                let entry = self
                    .pictures
                    .get_mut(&id)
                    .expect("selected existing picture");
                // 996790: an already deleting object does not restart its timer.
                if !entry.deleting {
                    entry.from = entry.current();
                    entry.to = Geometry {
                        opacity: 0,
                        color: [0; 3],
                        ..entry.from
                    };
                    entry.duration = args[2];
                    entry.remaining = args[2];
                    entry.deleting = true;
                    if entry.deleted() {
                        entry.swing = None;
                    }
                }
            }
        }
        self.collect_deleted();
        Ok(MediaOutcome::Applied)
    }

    fn collect_deleted(&mut self) {
        self.pictures
            .retain(|id, p| !p.deleted() || self.queued.iter().any(|q| q.picture_id() == *id));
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

        for entry in self.pictures.values_mut() {
            let was_dynamic = entry.is_dynamic();
            if !entry.pending
                && let Some(text) = &mut entry.text_reveal
                && text.tick(step)
            {
                if let PictureSource::DynamicText { revision, .. } = &mut entry.source {
                    *revision = revision.saturating_add(1);
                }
                changed = true;
            }
            if let Some(frames) = &mut entry.frames
                && frames.tick()?
            {
                changed = true;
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
            entry.opacity_effect.tick();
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
            changed |= was_dynamic || entry.is_dynamic();
        }

        let scene_zoom_was = self.scene_zoom.remaining > 0;
        self.scene_zoom.remaining = (self.scene_zoom.remaining - 1).max(0);
        changed |= scene_zoom_was || self.scene_zoom.remaining > 0;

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
    /// reached `draw_timer < 0` clear `active` and release `vm_blocked()`.
    pub fn complete_transition_frame(&mut self) {
        if self.transition.active
            && (self.transition.draw_timer < 0 || self.transition.active_duration <= 0)
        {
            self.transition.active = false;
            self.transition.black_backdrop = false;
            self.transition.prepared_capture = None;
            self.transition.active_mask_path = None;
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
        if !self.scene_zoom.is_neutral() {
            let z = self.scene_zoom.current();
            scene.scene_zoom = Some(SceneZoom {
                center: [z[0], z[1]],
                scale_percent: z[2],
            });
        }
        scene.screen_mask_ops = self.screen_mask_ops.clone();

        scene.quads = map_quads;

        for (&id, entry) in &self.pictures {
            if entry.pending || entry.deleted() {
                continue;
            }
            self.emit_picture_quads(id, entry, &mut scene.quads)?;
        }

        scene.sort_quads();

        if self.transition.active
            && self.transition.draw_timer >= 0
            && self.transition.active_duration > 0
        {
            let capture_id = self.transition.prepared_capture.ok_or_else(|| {
                PictureError::InvalidState("active transition without prepared capture".into())
            })?;
            let kind = match &self.transition.active_mask_path {
                Some(path) => TransitionKind::Mask {
                    texture: TextureRef::ImagePath(path.clone()),
                },
                None => TransitionKind::Fade,
            };
            scene.transition = Some(TransitionState::from_timers(
                kind,
                TextureRef::ScreenCapture { capture_id },
                self.transition.draw_timer,
                self.transition.active_duration,
                self.transition.black_backdrop,
            ));
        }

        Ok(scene)
    }

    fn emit_picture_quads(
        &self,
        id: i32,
        entry: &PictureEntry,
        out: &mut Vec<DrawQuad>,
    ) -> Result<(), PictureError> {
        let mut current = entry.current();
        current.opacity = (current.opacity as f32 + entry.opacity_effect.current()[0]) as i32;
        if current.opacity <= 0 {
            return Ok(());
        }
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

        let [w, h] = entry.logical_dimensions();
        let effect = entry.scale_effect.current();
        let interp_scale = |from: i32, to: i32| {
            if entry.duration > 0 && entry.remaining > 0 {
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
        let mut signed_size = [
            f64::from(w) * (scale_x * f64::from(effect[0]) / 100.0 + f64::from(pulse[0])) / 100.0,
            f64::from(h) * (scale_y * f64::from(effect[1]) / 100.0 + f64::from(pulse[1])) / 100.0,
        ];
        let zoom = entry.zoom.current();
        let factor = f64::from(zoom[2]) / 100.0;
        current.x = (f64::from(zoom[0]) + (f64::from(current.x) - f64::from(zoom[0])) * factor) as i32;
        current.y = (f64::from(zoom[1]) + (f64::from(current.y) - f64::from(zoom[1])) * factor) as i32;
        signed_size = signed_size.map(|s| s * factor);
        if signed_size.iter().any(|v| v.abs() > 32768.0) {
            return Err(PictureError::LimitExceeded(
                "effect-scaled picture exceeds renderer limits".into(),
            ));
        }

        let (sx, sy) = entry.swing.map(SwingState::offset).unwrap_or((0, 0));
        let offset = entry.offset_effect.current();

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
        let layer = RenderLayer::for_picture_id(id);
        let transformed = signed_size[0] <= 0.0 || signed_size[1] <= 0.0 || current.rotation != 0;

        if transformed && (signed_size[0].abs() < 0.0001 || signed_size[1].abs() < 0.0001) {
            return Ok(());
        }

        let (rect_x, rect_y, rect_w, rect_h, rotation) = if transformed {
            let (ax, ay) = anchor_offset(entry.anchor, w, h);
            let pos_x = f64::from(current.x) + f64::from(sx) + f64::from(offset[0]);
            let pos_y = f64::from(current.y) + f64::from(sy) + f64::from(offset[1]);
            let cx = pos_x + (0.5 - f64::from(ax) / f64::from(w)) * signed_size[0];
            let cy = pos_y + (0.5 - f64::from(ay) / f64::from(h)) * signed_size[1];
            (
                (cx - signed_size[0] * 0.5) as f32,
                (cy - signed_size[1] * 0.5) as f32,
                signed_size[0] as f32,
                signed_size[1] as f32,
                DrawQuad::wolf_tenths_to_radians(current.rotation),
            )
        } else {
            let width = signed_size[0].max(1.0) as u32;
            let height = signed_size[1].max(1.0) as u32;
            if width > 32768 || height > 32768 {
                return Err(PictureError::LimitExceeded(
                    "effect-scaled picture exceeds renderer limits".into(),
                ));
            }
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
            let x = (f64::from(x) + f64::from(offset[0])) as i32;
            let y = (f64::from(y) + f64::from(offset[1])) as i32;
            (x as f32, y as f32, width as f32, height as f32, 0.0)
        };

        // 9-slice window expands directly into up to 9 disjoint GPU DrawQuads (zero CPU copy!).
        if let PictureSource::NineSlice(spec) = &entry.source {
            let [cw, ch] = spec.corner_size();
            let full_w = spec.width as f64;
            let full_h = spec.height as f64;
            let x_norm = [
                0.0,
                f64::from(cw) / full_w,
                (full_w - f64::from(cw)) / full_w,
                1.0,
            ];
            let y_norm = [
                0.0,
                f64::from(ch) / full_h,
                (full_h - f64::from(ch)) / full_h,
                1.0,
            ];
            let uv_edges = [0.0_f32, 1.0 / 3.0, 2.0 / 3.0, 1.0];
            let cx = f64::from(rect_x) + f64::from(rect_w) * 0.5;
            let cy = f64::from(rect_y) + f64::from(rect_h) * 0.5;
            let (sin, cos) = f64::from(rotation).sin_cos();

            for row in 0..3 {
                if (y_norm[row + 1] - y_norm[row]).abs() <= f64::EPSILON {
                    continue;
                }
                for col in 0..3 {
                    if (x_norm[col + 1] - x_norm[col]).abs() <= f64::EPSILON {
                        continue;
                    }
                    let geometry = if rotation == 0.0 {
                        let sx0 = f64::from(rect_x) + x_norm[col] * f64::from(rect_w);
                        let sx1 = f64::from(rect_x) + x_norm[col + 1] * f64::from(rect_w);
                        let sy0 = f64::from(rect_y) + y_norm[row] * f64::from(rect_h);
                        let sy1 = f64::from(rect_y) + y_norm[row + 1] * f64::from(rect_h);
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
                            map_pt(x_norm[col], y_norm[row]),
                            map_pt(x_norm[col + 1], y_norm[row]),
                            map_pt(x_norm[col + 1], y_norm[row + 1]),
                            map_pt(x_norm[col], y_norm[row + 1]),
                        ])
                    };
                    out.push(DrawQuad {
                        layer,
                        texture: TextureRef::ImagePath(spec.skin_path.clone()),
                        uv: UvRect {
                            u_min: uv_edges[col],
                            v_min: uv_edges[row],
                            u_max: uv_edges[col + 1],
                            v_max: uv_edges[row + 1],
                        },
                        geometry,
                        rotation: 0.0,
                        opacity,
                        rgb_tint,
                        blend: entry.blend,
                        masked: entry.masked,
                    });
                }
            }
            return Ok(());
        }

        let texture = match &entry.source {
            PictureSource::Image { path, .. } => TextureRef::ImagePath(path.clone()),
            PictureSource::Gradient(spec) => TextureRef::Gradient(*spec),
            PictureSource::DynamicText {
                picture_id,
                revision,
                ..
            } => TextureRef::DynamicText {
                picture_id: *picture_id,
                revision: *revision,
            },
            PictureSource::Video {
                picture_id,
                frame_index,
                ..
            } => TextureRef::Video {
                picture_id: *picture_id,
                frame_index: *frame_index,
            },
            PictureSource::Screenshot { capture_id, .. } => TextureRef::ScreenCapture {
                capture_id: *capture_id,
            },
            PictureSource::NineSlice(_) => unreachable!(),
        };
        let uv = entry
            .frames
            .as_ref()
            .map(FrameAnimation::uv_rect)
            .unwrap_or(UvRect::FULL);

        out.push(DrawQuad {
            layer,
            texture,
            uv,
            geometry: QuadGeometry::Rect {
                x: rect_x,
                y: rect_y,
                width: rect_w,
                height: rect_h,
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

fn validate_picture_layer(id: i32) -> Result<(), PictureError> {
    if (-299_999..=-1).contains(&id) {
        return Err(PictureError::Unsupported(format!(
            "picture {id} requires interleaved native map layers"
        )));
    }
    Ok(())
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

/// IDA-verified picture anchor offset (`98C5DC` jump table).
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
            4096, 100, 0, 1, 1, 1, 255, 5, 5, 100, 0, 0, 0x0200_0000, 2, 0, 100, 100, 100,
        ];
        let movement = [
            0x10001, 100, 0, 0, 0, 1, 255, 2, -2, 100, 0, 0, 0x0200_0000, 2, 0, 100, 100, 100,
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
        assert_eq!(mgr.emit_render_scene(vec![]).unwrap().screen_tone, [0, 0, 0, 0]);
        mgr.tick(1).unwrap();
        assert_eq!(
            mgr.emit_render_scene(vec![]).unwrap().screen_tone,
            [-128, -128, -128, 0]
        );

        // Configure mask transition (160/161/162)
        mgr.execute(160, &[2, 0x10000, 4], &[2, 0x10000, 4], "tr_ink.png", |_| {
            Ok([64, 64])
        })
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
}
