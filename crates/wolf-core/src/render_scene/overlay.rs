//! Screen-level overlays: zoom, flash, mask commands, transitions, and dynamic text overlays.

use super::TextureRef;
use crate::rich_text::TextAlign;
use serde::{Deserialize, Serialize};

/// Pending framebuffer capture requested by `<SCREENSHOT>`, `<MAP_SCREENSHOT>`, `161`, `162`, or
/// `map_transition`, emitted on [`super::RenderScene::capture_requests`] on the tick the capture
/// is created (including `opacity == 0` or delayed pictures whose quad is not yet visible).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRequest {
    pub capture_id: u64,
    pub viewport: [u32; 2],
    /// `true` for `<MAP_SCREENSHOT>` (pre-UI map-only capture), `false` for full framebuffer.
    #[serde(default)]
    pub map_only: bool,
}

/// Map-layer zoom configuration (`290` selector 2).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SceneZoom {
    pub center: [f32; 2],
    /// Scale percentage (`100.0` = 1:1 neutral).
    pub scale_percent: f32,
}

impl Default for SceneZoom {
    fn default() -> Self {
        Self {
            center: [0.0, 0.0],
            scale_percent: 100.0,
        }
    }
}

/// Full-screen alpha flash overlay (`151` flash flag, `A41408..A414D6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenFlash {
    pub rgb: [u8; 3],
    pub alpha: u8,
}

/// Pure-data command mutating the screen mask buffer (`290` low nibble 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScreenMaskOp {
    /// Fill entire mask with `0` (unmasked / drawable).
    Clear,
    /// Fill entire mask with `255` (fully masked / clipped).
    Fill,
    /// Bitwise AND mask with blue channel of image at `(x, y)` (centered if `centered`).
    AndImage {
        texture: TextureRef,
        x: i32,
        y: i32,
        centered: bool,
    },
    /// Bitwise OR mask with blue channel of image at `(x, y)` (centered if `centered`).
    OrImage {
        texture: TextureRef,
        x: i32,
        y: i32,
        centered: bool,
    },
}

/// Transition style for `160`/`161`/`162` and map transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionKind {
    /// Simple linear cross-fade from captured scene to new scene.
    Fade,
    /// Mask-image transition using the red channel and `tr_ink` shader curve.
    Mask { texture: TextureRef },
}

/// Active screen transition state (`160..162` / `964370` / `8C4680`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransitionState {
    pub kind: TransitionKind,
    /// Captured old scene texture reference.
    pub captured: TextureRef,
    /// Normalized transition progress in `[0.0, 1.0]` (`0.0` = old scene, `1.0` = new scene).
    pub progress: f32,
    /// Old-scene opacity in `0..=255` (`255` = fully old scene, `0` = fully new scene).
    pub opacity: u8,
    /// IDA-verified `tr_ink` shader offset parameter used in `saturate((mask.r + offset) * 4.0)`.
    pub ink_offset: f32,
    /// Map transition mode 2: destination renders solid black until transition completes.
    pub black_backdrop: bool,
}

impl TransitionState {
    /// Computes the IDA-verified D3D11 mask shader offset from native opacity (`0..=255`).
    ///
    /// Source: GamePro `964370` / `8C4680`.
    pub fn compute_ink_offset(opacity: u8) -> f32 {
        let progress = 255 - i32::from(opacity);
        let q = 1280 - progress * 1280 / 255;
        if q >= 1024 {
            ((q - 1024) / 4) as f32 / 255.0
        } else {
            -((255 - q * 255 / 1024) as f32) / 255.0
        }
    }

    /// Evaluates the `tr_ink` transition mask alpha (`0.0..=1.0`) for a mask red channel byte.
    pub fn evaluate_mask_alpha(mask_red: u8, ink_offset: f32) -> f32 {
        ((f32::from(mask_red) / 255.0 + ink_offset) * 4.0).clamp(0.0, 1.0)
    }

    /// Builds a [`TransitionState`] from native `draw_timer` and `active_duration`.
    pub fn from_timers(
        kind: TransitionKind,
        captured: TextureRef,
        draw_timer: i32,
        active_duration: i32,
        black_backdrop: bool,
    ) -> Self {
        let opacity = if active_duration <= 0 {
            0
        } else {
            (255_i64 * i64::from(draw_timer) / i64::from(active_duration)).clamp(0, 255) as u8
        };
        let progress = 1.0 - f32::from(opacity) / 255.0;
        let ink_offset = Self::compute_ink_offset(opacity);
        Self {
            kind,
            captured,
            progress,
            opacity,
            ink_offset,
            black_backdrop,
        }
    }
}

fn default_antialias_true() -> bool {
    true
}

/// Visual content of a single positioned rich-text run inside [`DynamicTextOverlay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DynamicTextRunKind {
    /// Styled text span ready for direct font rasterization.
    Text {
        text: String,
        /// Pixel font size (`2..=999`).
        font_size: u32,
        /// Font face slot index (`0..=3`, from `\font[n]`).
        font_slot: u8,
        /// Resolved fill RGB color (from `SysDatabase` type 12 `\c[n]` palette).
        color_rgb: [u8; 3],
        /// Circular outline radius in pixels (`0` = no outline; `1..=5` from `\E`/`\wE[n]`).
        outline_width: u8,
        /// Resolved outline RGB color (from `SysDatabase` type 12 `\cE[n]`, default `[0, 0, 0]`).
        outline_color_rgb: [u8; 3],
        /// Character compression (`\-[n]`, subtracted from horizontal advance in pixels).
        letter_spacing: i32,
        /// Text antialiasing enabled (`\A+` = `true`, `\A-` = `false`; default `true`).
        #[serde(default = "default_antialias_true")]
        antialias: bool,
    },
    /// Inline `\img[path]` icon/image composited directly into the overlay canvas.
    InlineImage { path: String },
}

/// One laid-out, styled rich-text run inside a [`DynamicTextOverlay`] canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicTextRun {
    pub kind: DynamicTextRunKind,
    /// Horizontal offset in pixels from the overlay canvas top-left (already aligned & outline-padded).
    pub x: i32,
    /// Vertical offset in pixels from the overlay canvas top-left (already baseline-aligned & outline-padded).
    pub y: i32,
    /// Unscaled backbuffer-pixel offset `[dx, dy]` added AFTER multiplying `(x, y)` by `render_scale`.
    ///
    /// Matches native WOLF RPG Editor `sub_9593B0` (`0x95a9e7..0x95aa7f`), where `Sys[21]` drop
    /// shadow (`+offset`) is added in physical backbuffer pixels rather than multiplied by
    /// `render_scale` (just like `EdgeSize`).
    #[serde(default)]
    pub backbuffer_offset: [i32; 2],
    /// Measured run width in pixels (including outline expansion when applicable).
    pub width: u32,
    /// Measured run height in pixels (including ascent/descent & outline expansion).
    pub height: u32,
    /// Active line alignment (`Left`, `Center`, `Right`).
    pub align: TextAlign,
}

/// Pure-data text overlay descriptor pairing a [`TextureRef::DynamicText`] quad with its
/// plain visible text fallback AND structured laid-out rich-text runs to rasterize on the host
/// (for both `150` variant-2 text pictures and built-in `101`/`102` UI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicTextOverlay {
    pub picture_id: i32,
    pub revision: u64,
    /// Plain visible text fallback (control codes stripped, progressive reveal honored).
    pub text: String,
    /// Destination logical viewport rectangle `[x, y, width, height]` (matches its `DrawQuad`).
    pub rect: [f32; 4],
    /// Recommended raster texture dimensions `[width, height]` in pixels (includes outline & descent padding).
    #[serde(default)]
    pub canvas_size: [u32; 2],
    /// Primary/initial font size in pixels (for simple plain-text fallbacks).
    pub font_size: u32,
    /// Base/tint RGBA color in `0..=255` (for plain-text fallbacks & picture tint).
    pub color: [u8; 4],
    /// Structured laid-out rich-text runs (with palette-resolved RGB colors, sizes, outlines,
    /// font slots, alignments, and inline images), filtered to the currently revealed prefix.
    #[serde(default)]
    pub runs: Vec<DynamicTextRun>,
}

impl Default for DynamicTextOverlay {
    fn default() -> Self {
        Self {
            picture_id: 0,
            revision: 0,
            text: String::new(),
            rect: [0.0, 0.0, 1.0, 1.0],
            canvas_size: [1, 1],
            font_size: 18,
            color: [255, 255, 255, 255],
            runs: Vec::new(),
        }
    }
}

impl DynamicTextOverlay {
    /// Constructs a plain single-style [`DynamicTextOverlay`] (convenience helper for tests and fallbacks).
    pub fn plain(
        picture_id: i32,
        revision: u64,
        text: impl Into<String>,
        rect: [f32; 4],
        font_size: u32,
        color: [u8; 4],
    ) -> Self {
        let text = text.into();
        let w = rect[2].round().max(1.0) as u32;
        let h = rect[3].round().max(1.0) as u32;
        let runs = if text.is_empty() {
            Vec::new()
        } else {
            vec![DynamicTextRun {
                kind: DynamicTextRunKind::Text {
                    text: text.clone(),
                    font_size,
                    font_slot: 0,
                    color_rgb: [color[0], color[1], color[2]],
                    outline_width: 1,
                    outline_color_rgb: [0, 0, 0],
                    letter_spacing: 0,
                    antialias: true,
                },
                x: 1,
                y: 1,
                backbuffer_offset: [0, 0],
                width: w.saturating_sub(2).max(1),
                height: h.saturating_sub(2).max(1),
                align: TextAlign::Left,
            }]
        };
        Self {
            picture_id,
            revision,
            text,
            rect,
            canvas_size: [w, h],
            font_size,
            color,
            runs,
        }
    }
}
