//! Per-picture DxLib conversion filters (`op=290[pic]` `0x150..0x180`, `0x1A0`, `0x1B0`).

use serde::{Deserialize, Serialize};

/// Returns `true` when an `[hue_deg, sat_delta, light_delta]` HSB filter has any non-zero channel.
#[inline]
pub fn hsb_filter_is_active(hsb: [f32; 3]) -> bool {
    hsb[0].abs() >= 1e-4 || hsb[1].abs() >= 1e-4 || hsb[2].abs() >= 1e-4
}

/// Wraps a signed hue angle in degrees into `[-180, 180]`, matching IDA `sub_98C0B0` (`0x150`).
#[inline]
pub const fn wrap_hue_signed_deg(raw: i32) -> i32 {
    let mut h = raw % 360;
    if h > 180 {
        h -= 360;
    } else if h < -180 {
        h += 360;
    }
    h
}

/// Maximum number of ordered `290[pic]` conversion filter operations retained per picture.
pub const MAX_CONVERSION_FILTER_OPS: usize = 32;

/// Single ordered `op=290[pic]` DxLib conversion filter (`GraphFilter`) applied destructively
/// to a picture's graphic handle in native WOLF RPG Editor 3.72 (`sub_98C0B0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ConversionFilterOp {
    /// `0x150`: Relative HSB (`HueType=0`), `hue_deg` wrapped to `-180..=180`,
    /// `sat_delta` and `bright_delta` clamped to `-255..=255`.
    HsbRelative {
        hue_deg: i32,
        sat_delta: i32,
        bright_delta: i32,
    },
    /// `0x160`: Absolute Hue Lock / Colorize (`HueType=1`), `hue_deg` passed unwrapped,
    /// `sat_delta` and `bright_delta` clamped to `-255..=255`. Active even at `(0, 0, 0)`.
    HsbAbsolute {
        hue_deg: i32,
        sat_delta: i32,
        bright_delta: i32,
    },
    /// `0x170`: Gaussian Blur (`radius` in `1..=16`, matching GamePro `8F6B20`).
    GaussianBlur { radius: u8 },
    /// `0x180`: Color Invert (`DX_GRAPH_FILTER_INVERT`, `RGB -> 1 - RGB`, preserving alpha).
    Invert,
    /// `0x1A0`: Level Correction (`DX_GRAPH_FILTER_LEVEL`, `[min, max, after_min, after_max]`).
    Level {
        min: u8,
        max: u8,
        after_min: u8,
        after_max: u8,
    },
}

impl ConversionFilterOp {
    /// Returns `true` when this filter operation leaves all pixels unchanged.
    #[inline]
    pub const fn is_identity(self) -> bool {
        match self {
            Self::HsbRelative {
                hue_deg,
                sat_delta,
                bright_delta,
            } => hue_deg == 0 && sat_delta == 0 && bright_delta == 0,
            Self::HsbAbsolute { .. } | Self::Invert => false,
            Self::GaussianBlur { radius } => radius == 0,
            Self::Level {
                min,
                max,
                after_min,
                after_max,
            } => min == 0 && max == 255 && after_min == 0 && after_max == 255,
        }
    }

    /// Returns `true` when this operation is an active Gaussian blur (`radius > 0`).
    #[inline]
    pub const fn is_blur(self) -> bool {
        matches!(self, Self::GaussianBlur { radius } if radius > 0)
    }

    /// Normalizes parameters into valid native ranges (wrapping `HsbRelative` hue, clamping
    /// `sat_delta`/`bright_delta` to `-255..=255`, and clamping blur radius to `0..=16`).
    #[inline]
    pub fn normalized(self) -> Self {
        match self {
            Self::HsbRelative {
                hue_deg,
                sat_delta,
                bright_delta,
            } => Self::HsbRelative {
                hue_deg: wrap_hue_signed_deg(hue_deg),
                sat_delta: sat_delta.clamp(-255, 255),
                bright_delta: bright_delta.clamp(-255, 255),
            },
            Self::HsbAbsolute {
                hue_deg,
                sat_delta,
                bright_delta,
            } => Self::HsbAbsolute {
                hue_deg,
                sat_delta: sat_delta.clamp(-255, 255),
                bright_delta: bright_delta.clamp(-255, 255),
            },
            Self::GaussianBlur { radius } => Self::GaussianBlur {
                radius: radius.min(16),
            },
            Self::Invert => Self::Invert,
            Self::Level {
                min,
                max,
                after_min,
                after_max,
            } => Self::Level {
                min,
                max,
                after_min,
                after_max,
            },
        }
    }
}

/// Ordered stack of `op=290[pic]` conversion filters (`0x150..0x180`, `0x1A0`, reset by `0x1B0`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PictureFilter {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ops: Vec<ConversionFilterOp>,
}

impl PictureFilter {
    /// Creates an empty (identity) conversion filter stack.
    pub const fn new() -> Self {
        Self { ops: Vec::new() }
    }

    /// Returns `true` when no conversion filter ops are active.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Clears all conversion filters (`290[pic] 0x1B0`).
    #[inline]
    pub fn clear(&mut self) {
        self.ops.clear();
    }

    /// Appends one conversion filter operation in exact execution order, skipping identity no-ops,
    /// cancelling immediately adjacent `Invert` pairs, collapsing identical pure-hue-lock repeats,
    /// and capping the stack at [`MAX_CONVERSION_FILTER_OPS`].
    pub fn push(&mut self, op: ConversionFilterOp) {
        let op = op.normalized();
        if op.is_identity() {
            return;
        }
        // Adjacent `Invert` + `Invert` is an exact pixel involution.
        if matches!(
            (self.ops.last(), op),
            (Some(ConversionFilterOp::Invert), ConversionFilterOp::Invert)
        ) {
            self.ops.pop();
            return;
        }
        // Identical pure hue-lock (`sat_delta == 0 && bright_delta == 0`) is exact idempotent.
        if let (
            Some(ConversionFilterOp::HsbAbsolute {
                hue_deg: prev_h,
                sat_delta: 0,
                bright_delta: 0,
            }),
            ConversionFilterOp::HsbAbsolute {
                hue_deg: next_h,
                sat_delta: 0,
                bright_delta: 0,
            },
        ) = (self.ops.last().copied(), op)
            && prev_h == next_h
        {
            return;
        }
        if self.ops.len() >= MAX_CONVERSION_FILTER_OPS {
            self.ops.remove(0);
        }
        self.ops.push(op);
    }

    /// Synthesizes an equivalent ordered [`PictureFilter`] from legacy flat filter fields
    /// in the historical `HSB -> Level -> Invert -> Blur` order.
    pub fn from_legacy(
        filter: Option<QuadFilter>,
        hue_lock: bool,
        level: Option<[u8; 4]>,
        invert: bool,
    ) -> Self {
        let mut out = Self::new();
        if hue_lock {
            let hsb = filter.map_or([0.0; 3], |f| f.hsb);
            out.push(ConversionFilterOp::HsbAbsolute {
                hue_deg: hsb[0].round() as i32,
                sat_delta: hsb[1].round().clamp(-255.0, 255.0) as i32,
                bright_delta: hsb[2].round().clamp(-255.0, 255.0) as i32,
            });
        } else if let Some(f) = filter
            && f.has_hsb()
        {
            out.push(ConversionFilterOp::HsbRelative {
                hue_deg: wrap_hue_signed_deg(f.hsb[0].round() as i32),
                sat_delta: f.hsb[1].round().clamp(-255.0, 255.0) as i32,
                bright_delta: f.hsb[2].round().clamp(-255.0, 255.0) as i32,
            });
        }
        if let Some([min, max, after_min, after_max]) = level {
            out.push(ConversionFilterOp::Level {
                min,
                max,
                after_min,
                after_max,
            });
        }
        if invert {
            out.push(ConversionFilterOp::Invert);
        }
        if let Some(f) = filter
            && f.blur_radius > 0
        {
            out.push(ConversionFilterOp::GaussianBlur {
                radius: f.blur_radius.min(16),
            });
        }
        out
    }

    /// Summarizes the stack into legacy `(Option<QuadFilter>, hue_lock)` form for inspection helpers.
    pub fn legacy_quad_filter_summary(&self) -> (Option<QuadFilter>, bool) {
        let mut hsb = [0.0_f32; 3];
        let mut has_hsb = false;
        let mut hue_lock = false;
        let mut blur_radius = 0u8;
        for &op in &self.ops {
            match op {
                ConversionFilterOp::HsbRelative {
                    hue_deg,
                    sat_delta,
                    bright_delta,
                } => {
                    hsb = [hue_deg as f32, sat_delta as f32, bright_delta as f32];
                    has_hsb = true;
                    hue_lock = false;
                }
                ConversionFilterOp::HsbAbsolute {
                    hue_deg,
                    sat_delta,
                    bright_delta,
                } => {
                    hsb = [hue_deg as f32, sat_delta as f32, bright_delta as f32];
                    has_hsb = true;
                    hue_lock = true;
                }
                ConversionFilterOp::GaussianBlur { radius } => {
                    blur_radius = radius;
                }
                ConversionFilterOp::Invert | ConversionFilterOp::Level { .. } => {}
            }
        }
        if has_hsb || blur_radius > 0 {
            (Some(QuadFilter { hsb, blur_radius }), hue_lock)
        } else {
            (None, false)
        }
    }
}

/// Legacy flat per-picture GPU pixel filter (`290` `0x150`/`0x160` HSB and `0x170` Gaussian Blur).
///
/// Retained on [`super::RenderScene::picture_filters`] for backward compatibility with existing callers;
/// new code emits ordered [`PictureFilter`] stacks in [`super::RenderScene::picture_conversion_filters`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QuadFilter {
    /// `[hue_deg (-180..=180), sat_delta (-255..=255), light_delta (-255..=255)]`.
    /// Neutral is `[0.0, 0.0, 0.0]`; `sat_delta == -255.0` yields true grayscale.
    #[serde(default)]
    pub hsb: [f32; 3],
    /// Gaussian blur amount (`0..=16`, matching GamePro `9A4D7F`/`8F6B20`; `0` = disabled).
    #[serde(default)]
    pub blur_radius: u8,
}

impl Default for QuadFilter {
    fn default() -> Self {
        Self::NEUTRAL
    }
}

impl QuadFilter {
    /// Identity filter (zero HSB delta, zero Gaussian blur).
    pub const NEUTRAL: Self = Self {
        hsb: [0.0, 0.0, 0.0],
        blur_radius: 0,
    };

    /// Returns `true` when neither HSB nor Gaussian blur is active.
    pub fn is_neutral(&self) -> bool {
        self.blur_radius == 0 && !self.has_hsb()
    }

    /// Returns `true` when any HSB channel is non-zero.
    pub fn has_hsb(&self) -> bool {
        hsb_filter_is_active(self.hsb)
    }
}
