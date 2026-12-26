//! IDA-verified WOLF rich-text control parser, variable expansion hooks, pure layout, and
//! [`TextReveal`] progressive timing state.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_text.rs`, `native_media/text.rs`, `native_values.rs`:
//! `94D980`, `94FC50`, `973B30`, `975D10`, `98E2F0`, `9737C0`, `993B90`).
//! Performs zero CPU glyph rasterization; layout consumes [`crate::host::TextMetricsProvider`] and
//! emits positioned runs + reveal schedule for downstream texture/GPU rendering.

mod inline_image;
mod layout;
mod overlay;
mod parser;
mod reveal;

pub use inline_image::{InlineImageSlice, InlineImageSpec, parse_inline_image_spec};
pub use layout::{
    layout_rich_text, layout_rich_text_lenient, layout_rich_text_lenient_with_carry,
    layout_rich_text_tokens,
};
pub use overlay::{
    OverlayRunsLayout, apply_text_drop_shadow, layout_to_overlay_runs,
    layout_to_overlay_runs_padded, merge_visible_overlay_runs,
    merge_visible_overlay_runs_with_shadows,
};
pub use parser::{
    decode_saved_text, expand_variables, expand_window_title, expand_window_title_with_hook,
    extract_visible_text, parse_rich_text, parse_rich_text_lenient,
};
pub use reveal::TextReveal;

use crate::host::{HostError, TextMeasureStyle};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Standard WOLF frame pauses for `\.` (quarter-second at 60fps) and `\|` (1 second at 60fps).
pub const SHORT_WAIT_FRAMES: u32 = 15;
pub const LONG_WAIT_FRAMES: u32 = 60;

/// Errors returned by rich-text expansion, parsing, saved-packet decoding, or layout.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RichTextError {
    #[error("rich text source exceeds byte budget or contains forbidden control bytes")]
    SourceLimitOrControl,
    #[error("rich text token count exceeded limit")]
    OperationLimit,
    #[error("rich text integer overflow")]
    IntegerOverflow,
    #[error("unterminated rich text control sequence")]
    UnterminatedControl,
    #[error("unsupported inline image path")]
    InvalidImagePath,
    #[error("unsupported rich text control near {0:?}")]
    UnsupportedControl(String),
    #[error("variable expansion failed: {0}")]
    ExpansionFailed(String),
    #[error("variable expansion did not settle within 100 passes")]
    ExpansionDidNotSettle,
    #[error("saved text packet error: {0}")]
    SavedPacket(String),
    #[error("rich text layout overflow or extent budget exceeded: {0}")]
    LayoutLimit(String),
    #[error("host text metrics error: {0}")]
    Host(#[from] HostError),
}

/// Text line alignment selected by `<L>`, `<C>`, and `<R>`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum TextAlign {
    #[default]
    Left = 0,
    Center = 1,
    Right = 2,
}

/// Parsed WOLF rich-text inline token (`94D980` / `94FC50`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RichTextToken {
    /// Literal visible text segment.
    Text(String),
    /// `\f[n]` — font pixel size clamped to `2..=999`.
    FontSize(u32),
    /// `\f+[n]` — relative font pixel size delta (`style.font_size + n`, clamped to `2..=999`, IDA `sub_95B460 case 38`).
    FontSizeDelta(i32),
    /// `\font[n]` — font face slot clamped to `0..=4` (main + 4 sub-fonts, incl. `SysS[67]`).
    FontFace(u8),
    /// `\c[n]` — palette/color index.
    Color(i32),
    /// `\cE[n]` — outline color index clamped to `-1..=9999`.
    OutlineColor(i32),
    /// `\wE[n]` — outline pixel width clamped to `1..=5`.
    OutlineWidth(u8),
    /// `\-[n]` — character horizontal compression clamped to `-100..=100`.
    CharacterCompression(i32),
    /// `\space[n]` — line spacing delta clamped to `-1000..=1000`.
    LineSpacing(i32),
    /// `<L>`, `<C>`, `<R>` — horizontal line alignment.
    Align(TextAlign),
    /// `\ax[n]` — absolute horizontal cursor position clamped to `-5000..=5000`.
    AbsoluteX(i32),
    /// `\mx[n]` — relative horizontal cursor delta clamped to `-5000..=5000`.
    OffsetX(i32),
    /// `\my[n]` — relative vertical cursor delta clamped to `-5000..=5000`.
    OffsetY(i32),
    /// `\img[path]` — inline image resource path (native dimensions, scaled by `\isize[n]`).
    Image(String),
    /// `\imgS[path]` — sharp (`くっきり` / `DX_DRAWMODE_NEAREST`) inline image using native
    /// dimensions scaled ONLY by `\isize[n] / 100` (`GamePro.exe` `0x45df0c`, `0x45e7cb..0x45e7d5`).
    ImageScaled(String),
    /// `\i[n]` — built-in `BasicData/icon{:03}.png` inline icon (scaled by `\isize[n]`).
    Icon(i32),
    /// `\isize[n]` — inline image/icon scale percentage clamped to `1..=1000` (default `100`).
    ImageScalePercent(u32),
    /// `\n` or `\r\n` — line break.
    NewLine,
    /// `\>` — begin instant text reveal span.
    InstantStart,
    /// `\<` — end instant text reveal span.
    InstantEnd,
    /// `\w[n]` — pause progressive text reveal for `n` frames (`0..=1_000_000`).
    WaitFrames(u32),
    /// `\|` — long pause during progressive text reveal (`60` frames).
    WaitLong,
    /// `\.` — short pause during progressive text reveal (`15` frames).
    WaitShort,
    /// `\E` / `\e` — enable or disable text outline/edge rendering.
    Edge(bool),
    /// `\ay[n]` — absolute vertical cursor position clamped to `-5000..=5000`.
    AbsoluteY(i32),
    /// `\!` — wait for player confirmation mid-message.
    WaitConfirm,
    /// `\^` — auto-close message without waiting for confirmation.
    AutoClose,
    /// `\iS[n]` — sharp (`くっきり` / `DX_DRAWMODE_NEAREST`) built-in `BasicData/icon{:03}.png`
    /// inline icon using native dimensions scaled ONLY by `\isize[n] / 100` (`GamePro.exe`
    /// `0x45ddd8`, `0x45e7cb..0x45e7d5`).
    IconScaled(i32),
    /// `\cS[n]` — drop-shadow palette/color index clamped to `-1..=9999` (`-1` = default black,
    /// `GamePro.exe` `0x45f5e8` / `0x45a020`).
    ShadowColor(i32),
    /// `\cR[n]` — ruby text palette/color index clamped to `-1..=9999` (`GamePro.exe` `0x94949e`).
    RubyColor(i32),
    /// `\sh+` / `\sh-` — enable or disable text drop-shadow rendering (`GamePro.exe` `0x45f753` / `0x45f76e`).
    Shadow(bool),
    /// `\r[base,ruby]` — WOLF 3.x ruby annotation rendered centered above `base` text.
    Ruby { base: String, ruby: String },
    /// `\sp[n]` — inline progressive reveal speed change (`0` = instant, `1..=10_000` units/sec).
    TextSpeed(i32),
    /// `\m[n]` — explicit line maximum height / baseline floor (`0` resets to natural glyph height,
    /// `1..=999` snaps to native WOLF font steps and governs baseline alignment & newline pitch).
    LineHeight(u32),
    /// `\A+` / `\A-` — enable or disable antialiased text rasterization.
    Antialias(bool),
}

/// Value returned by a variable-expansion callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandedValue {
    Number(i32),
    Text(String),
}

impl ExpandedValue {
    pub fn into_text(self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::Text(s) => s,
        }
    }
}

/// Standard WOLF fallback text color palette used when `SysDatabase` type 12 is absent or empty.
pub const DEFAULT_TEXT_PALETTE: [[u8; 3]; 10] = [
    [255, 255, 255], // 0: White
    [255, 100, 100], // 1: Red
    [120, 180, 255], // 2: Blue
    [120, 255, 120], // 3: Green
    [255, 255, 100], // 4: Yellow
    [100, 255, 255], // 5: Cyan
    [255, 120, 255], // 6: Magenta
    [160, 160, 160], // 7: Gray
    [96, 96, 96],    // 8: Dark Gray
    [0, 0, 0],       // 9: Black
];

/// Resolves a WOLF `\c[n]` / `\cE[n]` palette index against `palette` (`SysDatabase` type 12).
///
/// Negative indices return `default_rgb` (used for `\cE[-1]` default black outline); non-negative
/// indices clamp to the last entry of `palette` matching GamePro `native_services.rs:103-109`.
pub fn resolve_palette_color(palette: &[[u8; 3]], index: i32, default_rgb: [u8; 3]) -> [u8; 3] {
    if index < 0 {
        return default_rgb;
    }
    let table: &[[u8; 3]] = if palette.is_empty() {
        &DEFAULT_TEXT_PALETTE
    } else {
        palette
    };
    let idx = (index as usize).min(table.len() - 1);
    table[idx]
}

/// Kind of laid-out visual element inside a [`RichTextLayout`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutRunKind {
    Text {
        text: String,
        style: TextMeasureStyle,
    },
    Image {
        /// Raw inline image specification string (may carry a leading `<CUT/...>`, `<DIV/...>`,
        /// or `<ANIME/...>` prefix — decode with [`parse_inline_image_spec`]).
        path: String,
    },
}

fn default_shadow_color() -> i32 {
    -1
}

/// Single positioned glyph/text/image element inside a laid-out text box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionedRun {
    pub kind: LayoutRunKind,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Progressive reveal threshold unit (ASCII = 1, non-ASCII = 2, newline = 1).
    pub reveal_at: u32,
    /// Active line alignment when this run was emitted.
    #[serde(default)]
    pub align: TextAlign,
    /// Active character compression (`\-[n]` / `cfg[10]`) when this run was emitted.
    #[serde(default)]
    pub letter_spacing: i32,
    /// Active `\cS[n]` drop-shadow color palette index (`-1` = default black, `0..=9999` = palette).
    #[serde(default = "default_shadow_color")]
    pub shadow_color: i32,
    /// Per-run `\sh+` (`Some(true)`) / `\sh-` (`Some(false)`) drop-shadow toggle override
    /// (`None` = inherit global `Sys[21]`).
    #[serde(default)]
    pub shadow_override: Option<bool>,
}

/// Resolved per-run drop-shadow specification aligned 1-to-1 with [`OverlayRunsLayout::runs`]
/// and [`TextReveal::runs`], carrying `\sh+`/`\sh-` offset overrides and `\cS[n]` RGB colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunShadowStyle {
    /// Effective drop-shadow pixel offset (`-8..=8`, `0` = disabled).
    pub offset: i32,
    /// Palette-resolved drop-shadow RGB color (`[0, 0, 0]` by default).
    pub color_rgb: [u8; 3],
}

/// Snaps a text overlay's `[x, y, width, height]` origin to integer pixel coordinates when
/// `snap` is `true` (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
pub fn snap_text_overlay_rect(rect: [f32; 4], snap: bool) -> [f32; 4] {
    if snap {
        [rect[0].round(), rect[1].round(), rect[2], rect[3]]
    } else {
        rect
    }
}

/// Pause point injected into progressive reveal by `\w[n]`, `\|`, or `\.`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevealWait {
    /// Reveal unit boundary at which this pause triggers.
    pub at_unit: u32,
    /// Number of host ticks to pause before resuming reveal.
    pub frames: u32,
}

/// Inline progressive reveal speed change injected by `\sp[n]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevealSpeedChange {
    /// Reveal unit boundary at which the new speed takes effect.
    pub at_unit: u32,
    /// New reveal rate (`0` = instant, `1..=10_000` units per 30 ticks).
    pub rate: i32,
}

/// Pure-data laid-out rich text ready for on-demand rasterization or progressive reveal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichTextLayout {
    pub width: u32,
    pub height: u32,
    pub runs: Vec<PositionedRun>,
    pub reveal_units: u32,
    pub instant_ranges: Vec<[u32; 2]>,
    pub wait_points: Vec<RevealWait>,
    #[serde(default)]
    pub speed_changes: Vec<RevealSpeedChange>,
    /// Whether downstream text-overlay placement should snap origins to integer pixel coordinates
    /// (`Game.dat` `configuration[14] >= 1`, `GamePro.exe` `0x4b03dd`).
    #[serde(default)]
    pub snap_integer_coords: bool,
}

/// Options controlling [`layout_rich_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOptions {
    pub default_font_size: u32,
    pub default_line_spacing: i32,
    pub spacing_scale: i32,
    /// Split text runs per character so progressive reveal advances glyph-by-glyph.
    pub progressive: bool,
    /// Reset `line_height = 0` on `\ay[n]` (WOLF `v >= 220`, `cappy_game.exe 0x4a216a..0x4a217a`).
    pub reset_line_height_on_ay: bool,
    /// Native WOLF text backbuffer divisor (`base_draw_scale`, `GamePro.exe` `0x4c382d..0x4c3874`)
    /// for `\ax[n]`, `\ay[n]`, `\mx[n]`, `\my[n]`.
    pub cursor_scale: i32,
    /// Global horizontal character tracking squeeze in pixels from `Game.dat` `configuration[10]`.
    pub char_spacing_squeeze: i32,
    /// Snap text overlay coordinates to integer pixel boundaries (`Game.dat` `configuration[14] >= 1`).
    pub snap_integer_coords: bool,
    /// Explicit ruby annotation font size from `Sys[23]` (`0` = automatic `(font_size / 2).max(4)`).
    pub ruby_font_size: u32,
    /// Legacy WOLF `<= 2.02`: a leading `\n` emitted before any visible glyph/icon/cursor tag advances Y by 0.
    pub skip_leading_newline: bool,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            default_font_size: 20,
            default_line_spacing: 0,
            spacing_scale: 32,
            progressive: false,
            reset_line_height_on_ay: true,
            cursor_scale: 1,
            char_spacing_squeeze: 0,
            snap_integer_coords: false,
            ruby_font_size: 0,
            skip_leading_newline: false,
        }
    }
}

/// Resolves WOLF's native text backbuffer cursor divisor (`base_draw_scale` in
/// `GamePro.exe` `0x4c382d..0x4c3874`) from logical `viewport` and `base_screen_scale`.
pub const fn resolve_rich_text_cursor_scale(viewport: [u32; 2], base_screen_scale: u32) -> i32 {
    if viewport[0] == 320 && viewport[1] == 240 {
        2
    } else if base_screen_scale >= 3 {
        3
    } else if base_screen_scale >= 2 {
        2
    } else {
        1
    }
}

/// Snaps small font sizes to native WOLF quantization steps when `cursor_scale >= 2`
/// (`GamePro.exe` `0x45a250..0x45a2bf` jump table `0x45a378`: `4 -> 3`, `5 -> 6`, `9 -> 8`,
/// `11 -> 10`, `13 -> 12`), leaving `cursor_scale <= 1` (`640×480`+) and all other sizes unchanged.
pub const fn snap_native_font_size(size_px: u32, cursor_scale: i32) -> u32 {
    let clamped = if size_px < 2 {
        2
    } else if size_px > 999 {
        999
    } else {
        size_px
    };
    if cursor_scale >= 2 {
        match clamped {
            4 => 3,
            5 => 6,
            9 => 8,
            11 => 10,
            13 => 12,
            other => other,
        }
    } else {
        clamped
    }
}

/// Persistent formatting state carried across newline-joined `102` choice rows (`Game.exe`
/// `sub_458E60` + `sub_4DB5B0` + `sub_48F900`: all options are concatenated with `"\n"` and laid
/// out by one rich-text pass, so `\f[N]`, `\E`, `\c[N]`, `\font[N]`, etc. carry to later options).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RichTextLayoutCarry {
    pub style: TextMeasureStyle,
    pub line_spacing: i32,
    pub alignment: TextAlign,
    pub compression: i32,
    pub icon_scale_pct: u32,
    pub shadow_color: i32,
    pub ruby_color: Option<i32>,
    pub shadow_override: Option<bool>,
}

impl RichTextLayoutCarry {
    /// Initializes persistent rich-text formatting state from [`LayoutOptions`].
    pub const fn from_options(options: LayoutOptions) -> Self {
        let cursor_scale = if options.cursor_scale < 1 {
            1
        } else {
            options.cursor_scale
        };
        Self {
            style: TextMeasureStyle {
                font_size: snap_native_font_size(options.default_font_size, cursor_scale),
                font_face: 0,
                color: 0,
                outline_width: 0,
                outline_color: -1,
                antialias: true,
            },
            line_spacing: options.default_line_spacing,
            alignment: TextAlign::Left,
            compression: 0,
            icon_scale_pct: 100,
            shadow_color: -1,
            ruby_color: None,
            shadow_override: None,
        }
    }
}

#[cfg(test)]
mod tests;
