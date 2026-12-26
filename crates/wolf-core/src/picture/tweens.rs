//! Interpolation tweens, sprite-sheet frame animation, triangle swing wave, color effects,
//! HSB/blur filters, and screen tone/flash state (`151` / `290`).

use super::{PictureError, validate_duration};
use crate::render_scene::{ScreenFlash, UvRect};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Geometry {
    pub x: i32,
    pub y: i32,
    pub scale: i32,
    pub scale_y: i32,
    pub rotation: i32,
    pub opacity: i32,
    pub color: [i32; 3],
}

fn default_one() -> i32 {
    1
}

/// 2D row-major sprite sheet frame animation state (`986F0B..986FE9` / `997162..997391`),
/// emitting UV slices with zero pixel copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FrameAnimation {
    pub columns: i32,
    #[serde(default = "default_one")]
    pub rows: i32,
    pub base: i32,
    pub first: i32,
    pub last: i32,
    pub current: i32,
    pub remaining: i32,
    pub duration: i32,
    pub mode: i32,
}

impl FrameAnimation {
    pub fn total_cells(&self) -> i32 {
        self.columns.max(1).saturating_mul(self.rows.max(1))
    }

    pub fn validate(&self, sheet_size: [u32; 2]) -> Result<(), PictureError> {
        validate_duration(self.duration)?;
        let total = self.total_cells();
        if self.columns <= 0
            || self.columns > 4096
            || self.rows <= 0
            || self.rows > 4096
            || sheet_size[0] < self.columns as u32
            || sheet_size[1] < self.rows as u32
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

    pub fn active_cell_one_based(&self) -> i32 {
        if self.duration > 0 {
            self.current
        } else {
            self.base
        }
    }

    /// Returns `true` when the active 1-based pattern cell renders visibly in native WOLF
    /// (`GamePro.exe 3.73`): `0` renders transparent/hidden, `1..=total` renders that cell,
    /// negative values (`< 0`) render the last cell (`total`), and values `> total` render
    /// transparent without popping an error dialog.
    pub fn is_cell_visible(&self) -> bool {
        let cell = self.active_cell_one_based();
        cell < 0 || (1..=self.total_cells()).contains(&cell)
    }

    pub fn active_cell_zero_based(&self) -> u32 {
        let active = self.active_cell_one_based();
        let max_idx = (self.total_cells().max(1) as u32).saturating_sub(1);
        if active < 0 {
            max_idx
        } else {
            ((active - 1).max(0) as u32).min(max_idx)
        }
    }

    pub fn uv_rect(&self) -> UvRect {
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

    pub fn cell_dimensions(&self, sheet_size: [u32; 2]) -> [u32; 2] {
        [
            (sheet_size[0] / self.columns.max(1) as u32).max(1),
            (sheet_size[1] / self.rows.max(1) as u32).max(1),
        ]
    }

    pub fn tick(&mut self) -> Result<bool, PictureError> {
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
            2 if self.current == self.last => {
                self.mode = -2;
                self.current -= step;
            }
            1 | 2 => self.current += step,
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
pub(super) struct ScalePulse {
    pub amount: [i32; 2],
    pub duration: i32,
    pub remaining: i32,
    pub pause: i32,
}

impl ScalePulse {
    pub fn current(self) -> [f32; 2] {
        if self.duration <= 0 || self.remaining < 0 {
            return [0.0; 2];
        }
        self.amount.map(|v| {
            v as f32 * (self.duration - (self.remaining - self.duration).abs()) as f32
                / self.duration as f32
        })
    }

    pub fn tick(&mut self) {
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
pub(super) struct AxisTween {
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub duration: i32,
    pub remaining: i32,
}

impl AxisTween {
    pub const fn constant(value: [i32; 2]) -> Self {
        Self {
            from: value,
            to: value,
            duration: 0,
            remaining: 0,
        }
    }

    pub const fn zero() -> Self {
        Self::constant([0, 0])
    }

    pub fn set(&mut self, to: [i32; 2], duration: i32) {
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

    pub fn current(self) -> [f32; 2] {
        std::array::from_fn(|i| {
            self.to[i] as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32
        })
    }

    pub fn tick(&mut self) {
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
pub(super) struct ZoomTween {
    pub from: [i32; 3],
    pub to: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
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
    pub fn current(self) -> [f32; 3] {
        std::array::from_fn(|i| {
            self.to[i] as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32
        })
    }

    pub fn set(&mut self, target: [i32; 3], duration: i32) {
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

    pub fn is_neutral(self) -> bool {
        self.remaining == 0 && self.to[2] == 100
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ColorEffect {
    pub channels: [i32; 3],
    pub duration: i32,
    pub phase: i32,
    /// `false` = `0x50` auto-blink (triangle wave, period `2*dur`);
    /// `true` = `0x60` auto-flash (sawtooth wave, period `dur`).
    #[serde(default)]
    pub sawtooth: bool,
}

impl ColorEffect {
    pub fn current(self) -> [i32; 3] {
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

    pub fn tick(&mut self) {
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
pub(super) struct ColorFlash {
    pub channels: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
}

impl ColorFlash {
    pub fn apply(self, color: [i32; 3]) -> [i32; 3] {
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
pub(super) struct ColorOverlay {
    pub channels: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
}

impl ColorOverlay {
    pub fn current(self) -> [i32; 3] {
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
pub(super) struct ColorTransition {
    pub from: [i32; 3],
    pub to: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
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
    pub fn set(&mut self, channels: [i32; 3], duration: i32) {
        self.from = std::array::from_fn(|i| {
            self.to[i] - (self.to[i] - self.from[i]) * self.remaining / self.duration.max(1)
        });
        self.to = channels.map(|v| (v / 2 + 100).clamp(0, 200));
        self.duration = duration;
        self.remaining = duration;
    }

    pub fn current(self) -> [i32; 3] {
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
pub(super) struct HsbTween {
    pub from: [i32; 3],
    pub to: [i32; 3],
    pub duration: i32,
    pub remaining: i32,
    /// `true` for DxLib `HueType=1` (Absolute Hue Lock / Colorize: `0xC2`, `0x112`, `0x160`),
    /// active even when `(H, S, B) == (0, 0, 0)`. `false` for `HueType=0` (Relative HSB).
    #[serde(default)]
    pub hue_lock: bool,
}

impl HsbTween {
    pub fn set_with_mode(&mut self, target: [i32; 3], duration: i32, hue_lock: bool) {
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

    pub fn reset(&mut self, duration: i32) {
        self.set_with_mode([0, 0, 0], duration, false);
    }

    pub fn current(self) -> [f32; 3] {
        if self.duration <= 0 || self.remaining <= 0 {
            return [self.to[0] as f32, self.to[1] as f32, self.to[2] as f32];
        }
        std::array::from_fn(|i| {
            self.to[i] as f32
                - (self.to[i] - self.from[i]) as f32 * self.remaining as f32
                    / self.duration.max(1) as f32
        })
    }

    pub fn tick(&mut self) {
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
pub(super) struct BlurTween {
    pub from: i32,
    pub to: i32,
    pub duration: i32,
    pub remaining: i32,
}

impl BlurTween {
    pub fn set(&mut self, target: i32, duration: i32) {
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

    pub fn reset_instant(&mut self) {
        self.from = 0;
        self.to = 0;
        self.duration = 0;
        self.remaining = 0;
    }

    pub fn current_u8(self) -> u8 {
        if self.duration <= 0 || self.remaining <= 0 {
            return self.to.clamp(0, 16) as u8;
        }
        let val = self.to as f32
            - (self.to - self.from) as f32 * self.remaining as f32 / self.duration.max(1) as f32;
        val.round().clamp(0.0, 16.0) as u8
    }

    pub fn tick(&mut self) {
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

    /// Returns the active [`ScreenFlash`] overlay for [`crate::render_scene::RenderScene`], if flashing.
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
