//! Pure-data rendering scene contract emitted by `wolf-core` and consumed by `wolf-render`.
//!
//! `wolf-core` never performs full-frame CPU pixel compositing; each tick produces an ordered
//! [`RenderScene`] draw list describing tiles, actors, pictures, screen tone/flash, masks,
//! and transitions so GPU (`wgpu`) and headless software backends render identically.

use crate::rich_text::TextAlign;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// IDA-verified binary64 pi constant from GamePro (`CA7F28`/`CA85A0`/`CA83D8`).
#[allow(clippy::approx_constant)]
pub const WOLF_PI: f64 = 3.1415926535;

/// Tenth-degree to radian conversion factor (`WOLF_PI / 1800.0`).
pub const WOLF_TENTH_DEG_TO_RAD: f64 = 0.0017453292519444446;

/// DxLib / WOLF RPG Editor 2D blend modes (`FA3690` blend table & `99FA9D..99FAB9`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum BlendMode {
    /// Standard source-over alpha blending (WOLF mode 0).
    #[default]
    Normal = 0,
    /// Alpha-scaled additive blending (WOLF mode 1, DxLib ADD).
    Add = 1,
    /// Alpha-scaled subtractive blending (WOLF mode 2, DxLib SUB).
    Sub = 2,
    /// Alpha-aware multiplicative blending (WOLF mode 3, DxLib MULA).
    Multiply = 3,
}

impl BlendMode {
    /// Converts a WOLF native blend selector (`0..=3`) to [`BlendMode`].
    pub const fn from_wolf_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Normal),
            1 => Some(Self::Add),
            2 => Some(Self::Sub),
            3 => Some(Self::Multiply),
            _ => None,
        }
    }

    /// Converts back to the WOLF native blend selector (`0..=3`).
    pub const fn to_wolf_code(self) -> u32 {
        self as u32
    }
}

/// Semantic compositing layer/pass matching WOLF RPG Editor's exact draw order
/// (`GamePro.exe` `0x47a590`, `0x4c07d0..0x4c12c3`).
///
/// Order:
/// 0. Map parallax background (`遠景`, behind negative-ID pictures & map tiles)
/// 1. Far background pictures (`id <= -100_000`, Layer `-2`, before `MapTilePriority0`)
/// 2. Map tiles (priority 0)
/// 3. Floor-level map pictures (`-99_999 <= id <= -1`, Layer `-1`, above priority-0 floor & behind actors/priority-1+ tiles)
/// 4. Bucket 0 actors (`through && !above_player`) sorted by `(depth_y, sub_order)`
/// 5. Bucket 1 actors (`!through && !above_player`) interleaved with priority-1 tiles by `(depth_y, sub_order)`
/// 6. Bucket 2 actors (`above_player`) sorted by `(depth_y, sub_order)`
/// 7. Map tiles (priority 2)
/// 8. Map foreground fog (`フォグ`, above priority-2 tiles and behind `screen_tone`)
///    --- `screen_tone` (`151`) applies here (IDA `A41185` before bucket 0 at `A412C5`) ---
/// 9. Standard pictures (`0 <= id < 100_000`, Layer `0`, below built-in message/choice windows)
/// 10. UI / overlay pictures (`id >= 100_000`, Layer `+1`, above built-in message/choice windows)
/// 11. Post-UI screen overlays (e.g., screen flash)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RenderLayer {
    /// Map parallax background (`遠景`, `imouto_game.exe` `0x4c61c2`), drawn behind negative-ID
    /// background pictures and map tiles inside the map pass (affected by `151` tone & `scene_zoom`).
    MapParallax,
    /// Layer `-2` far-background pictures (`id <= -100_000`, `GamePro.exe` `0x4c10d0`), drawn behind
    /// `MapTilePriority0` (ordered by picture ID).
    BackgroundPicture(i32),
    /// Lower map tiles (priority 0, `GamePro.exe` `0x4c110e`).
    MapTilePriority0,
    /// Layer `-1` floor-level map pictures (`-99_999 <= id <= -1`, `GamePro.exe` `0x4c1121`), drawn
    /// above priority-0 map floor tiles and behind all actors & priority-1/2 tiles (ordered by ID).
    MapFloorPicture(i32),
    /// Bucket 0 actors (`through && !above_player`), drawn completely behind Bucket 1 actors and
    /// priority-1 tiles (`GamePro.exe` `0x4c0810..0x4c08b3`).
    MapActorBelow { depth_y: i32, sub_order: i32 },
    /// Interleaved Bucket 1 actors (`!through && !above_player`) and priority-1 map tiles.
    ///
    /// At equal `depth_y`, Bucket 1 actors (Map Events -> Followers -> Player last) use a smaller
    /// `sub_order` than tile row markers (matching GamePro `9D7437..9D7485`, `0x4c0cd6`).
    MapInterleaved { depth_y: i32, sub_order: i32 },
    /// Bucket 2 actors (`above_player`), drawn after all Bucket 1 actors & priority-1 tiles and
    /// before priority-2 tiles (`GamePro.exe` `0x4c0ac0..0x4c0b56`).
    MapActorAbove { depth_y: i32, sub_order: i32 },
    /// Upper map tiles drawn above actors (priority 2).
    MapTilePriority2,
    /// Map foreground fog (`フォグ`, `imouto_game.exe` `0x4c6339`), drawn directly above
    /// priority-2 map tiles inside the map pass (affected by `151` screen tone & `scene_zoom`).
    MapFog,
    /// Character-attached pictures (`op=290[chara] 0x341`, `layer_mode >= 0`), drawn above map
    /// actors and before `screen_tone` / `MapPicture` / `UiPicture` modal menus (already
    /// positioned with actor zoom/offset so `is_map_pass` stays `false`).
    MapAttachedPicture(i32),
    /// Standard pictures (`0 <= id < 100_000`), drawn above map `screen_tone` and below built-in UI.
    MapPicture(i32),
    /// UI-stage pictures (`id >= 100_000`), drawn above built-in UI and unaffected by `screen_tone`.
    UiPicture(i32),
    /// Post-UI screen overlays drawn before transitions.
    ScreenOverlay(i32),
}

impl RenderLayer {
    /// Returns `true` if this layer is rendered before `screen_tone` (`151`) is applied.
    ///
    /// Matches WOLF RPG Editor (`GamePro` `A41185` before picture bucket 0 at `A412C5` and
    /// SilverSecond's picture-layer specification): map tiles, actors, and negative-ID
    /// pictures (`BackgroundPicture` `<= -100_000` and `MapFloorPicture` `-99_999..=-1`) are
    /// affected by map screen tone, whereas non-negative pictures (`id >= 0`, both `0..100_000`
    /// and `>= 100_000`) and post-UI overlays are not.
    pub const fn affected_by_screen_tone(self) -> bool {
        matches!(
            self,
            Self::MapParallax
                | Self::BackgroundPicture(_)
                | Self::MapTilePriority0
                | Self::MapFloorPicture(_)
                | Self::MapActorBelow { .. }
                | Self::MapInterleaved { .. }
                | Self::MapActorAbove { .. }
                | Self::MapTilePriority2
                | Self::MapFog
                | Self::MapAttachedPicture(_)
        )
    }

    /// Returns `true` if this layer belongs to the map pass affected by `scene_zoom` and `screen_shake`.
    pub const fn is_map_pass(self) -> bool {
        matches!(
            self,
            Self::MapParallax
                | Self::MapTilePriority0
                | Self::MapActorBelow { .. }
                | Self::MapInterleaved { .. }
                | Self::MapActorAbove { .. }
                | Self::MapTilePriority2
                | Self::MapFog
                | Self::MapAttachedPicture(_)
        )
    }

    /// Maps a WOLF picture ID to its corresponding [`RenderLayer`] (`GamePro.exe` `0x47a590`):
    /// - `id <= -100_000` -> Layer `-2` ([`Self::BackgroundPicture`], behind priority-0 tiles)
    /// - `-99_999 <= id <= -1` -> Layer `-1` ([`Self::MapFloorPicture`], above priority-0 tiles, behind actors/priority-1+)
    /// - `0 <= id < 100_000` -> Layer `0` ([`Self::MapPicture`], above map & screen tone, below built-in UI)
    /// - `id >= 100_000` -> Layer `+1` ([`Self::UiPicture`], above built-in UI)
    pub const fn for_picture_id(id: i32) -> Self {
        if id <= -100_000 {
            Self::BackgroundPicture(id)
        } else if id < 0 {
            Self::MapFloorPicture(id)
        } else if id < 100_000 {
            Self::MapPicture(id)
        } else {
            Self::UiPicture(id)
        }
    }

    /// Returns the WOLF picture ID if this layer is a picture layer, or `None` for map/overlay layers.
    pub const fn picture_id(self) -> Option<i32> {
        match self {
            Self::BackgroundPicture(id)
            | Self::MapFloorPicture(id)
            | Self::MapAttachedPicture(id)
            | Self::MapPicture(id)
            | Self::UiPicture(id) => Some(id),
            _ => None,
        }
    }
}

/// Axis for `<GRADX-rrr-ggg>` / `<GRADY-rrr-ggg>` procedural WOLF gradients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GradientAxis {
    Horizontal,
    Vertical,
}

/// Pure-data specification for a WOLF `<GRADX/Y-RGB-RGB>` generated gradient.
///
/// Matches GamePro `98AFEB..98B062` and `9A0B49..9A0E47`: each decimal digit `d`
/// maps to `(d * 29).min(255)` rather than `d * 255 / 9`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GradientSpec {
    pub axis: GradientAxis,
    pub start_rgb: [u8; 3],
    pub end_rgb: [u8; 3],
    pub width: u32,
    pub height: u32,
}

impl GradientSpec {
    /// Parses `<GRADX-rrr-ggg>` or `<GRADY-rrr-ggg>` with explicit logical dimensions.
    pub fn parse(text: &str, width: i32, height: i32) -> Result<Self, String> {
        let b = text.as_bytes();
        if b.len() != 15
            || !matches!(&b[..7], b"<GRADY-" | b"<GRADX-")
            || b[10] != b'-'
            || b[14] != b'>'
        {
            return Err(format!("unsupported generated gradient spec: {text}"));
        }
        let mut colors = [0_u8; 6];
        for (i, index) in [7, 8, 9, 11, 12, 13].into_iter().enumerate() {
            if !b[index].is_ascii_digit() {
                return Err("generated gradient requires six ASCII decimal digits".into());
            }
            colors[i] = ((i32::from(b[index] - b'0') * 29).min(255)) as u8;
        }
        // Match `NineSliceSpec` / `<SQUARE>` clamping: WOLF games (e.g. One Way Heroics dynamic
        // gauges/bars) legitimately pass `width <= 0` or `height <= 0` when a variable starts at 0,
        // or large dimensions for fullscreen effects. `width == 0 || height == 0` produces a valid
        // empty (non-rendered) gradient; renderers materialize non-empty gradients as bounded 1D
        // strips (`<= 4096px`), so oversized dimensions never hit a 2D pixel-buffer cap.
        const MAX_GRADIENT_AXIS: i32 = 16_777_216;
        Ok(Self {
            axis: if b[5] == b'X' {
                GradientAxis::Horizontal
            } else {
                GradientAxis::Vertical
            },
            start_rgb: [colors[0], colors[1], colors[2]],
            end_rgb: [colors[3], colors[4], colors[5]],
            width: width.clamp(0, MAX_GRADIENT_AXIS) as u32,
            height: height.clamp(0, MAX_GRADIENT_AXIS) as u32,
        })
    }

    /// Returns `true` when either dimension is zero (invisible gradient; emits no quad).
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Evaluates the IDA-verified integer-interpolated RGB color at pixel `(x, y)`.
    pub fn sample_rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let (position, length) = match self.axis {
            GradientAxis::Horizontal => (x, self.width.max(1)),
            GradientAxis::Vertical => (y, self.height.max(1)),
        };
        std::array::from_fn(|i| {
            let start = i64::from(self.start_rgb[i]);
            let end = i64::from(self.end_rgb[i]);
            (start - (start - end) * i64::from(position) / i64::from(length)) as u8
        })
    }
}

/// Pure-data specification for a 3x3 9-slice WOLF window skin (`98B139` / `9A0E54..9A1803`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NineSliceSpec {
    pub skin_path: String,
    pub skin_size: [u32; 2],
    pub width: u32,
    pub height: u32,
}

impl NineSliceSpec {
    /// Validates and constructs a 9-slice window specification.
    pub fn new(
        skin_path: impl Into<String>,
        skin_size: [u32; 2],
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        let [sw, sh] = skin_size;
        if sw == 0 || sh == 0 {
            return Err("window skin requires a non-empty image".into());
        }
        // 9-slice windows emit up to 9 GPU DrawQuads referencing `skin_path` (zero bitmap
        // allocation). Real WOLF scripts pass arbitrary non-3-divisible skins (e.g. `640x360`
        // fullscreen effects or `40x40` cursors) and animate windows from tiny dimensions
        // (`< 2 * corner`, including `0`), so use integer `sw / 3, sh / 3` corners and collapse
        // zero-width/height cells cleanly rather than faulting.
        const MAX_WINDOW_AXIS: i32 = 16_777_216;
        Ok(Self {
            skin_path: skin_path.into(),
            skin_size,
            width: width.clamp(1, MAX_WINDOW_AXIS) as u32,
            height: height.clamp(1, MAX_WINDOW_AXIS) as u32,
        })
    }

    /// Returns the corner cell dimensions `(cw, ch)` using WOLF integer `sw / 3, sh / 3`.
    pub const fn corner_size(&self) -> [u32; 2] {
        [self.skin_size[0] / 3, self.skin_size[1] / 3]
    }

    /// Returns horizontal UV split boundaries `[0, cw/sw, (sw-cw)/sw, 1]` for integer `cw = sw / 3`.
    pub fn u_steps(&self) -> [f32; 4] {
        let sw = self.skin_size[0] as f32;
        let cw = (self.skin_size[0] / 3) as f32;
        [0.0, cw / sw, (sw - cw) / sw, 1.0]
    }

    /// Returns vertical UV split boundaries `[0, ch/sh, (sh-ch)/sh, 1]` for integer `ch = sh / 3`.
    pub fn v_steps(&self) -> [f32; 4] {
        let sh = self.skin_size[1] as f32;
        let ch = (self.skin_size[1] / 3) as f32;
        [0.0, ch / sh, (sh - ch) / sh, 1.0]
    }
}

/// Logical texture source referenced by a [`DrawQuad`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TextureRef {
    /// Static image asset path resolved via the host / VFS.
    ImagePath(String),
    /// Procedurally generated `<GRADX/Y>` gradient texture.
    Gradient(GradientSpec),
    /// Dynamically rasterized rich-text picture owned by `picture_id`.
    DynamicText { picture_id: i32, revision: u64 },
    /// Decoded video frame picture owned by `picture_id`.
    Video { picture_id: i32, frame_index: u64 },
    /// Captured full framebuffer (`<SCREENSHOT>` or transition capture).
    ScreenCapture { capture_id: u64 },
    /// Captured map-only framebuffer (`<MAP_SCREENSHOT>`: after map/events/map-tone, before UI pictures & messages).
    MapCapture { capture_id: u64 },
    /// Dynamically synthesized RGBA8 image (`<XY_IMAGE/...>` / `<XYN_IMAGE/...>`) stored in `RenderScene::dynamic_images`.
    DynamicRgba { image_id: u64 },
    /// Built-in 1x1 opaque white pixel texture.
    SolidWhite,
}

/// Pure-data RGBA8 bitmap synthesized dynamically by WOLF 3.5+ `<XY_IMAGE>` / `<XYN_IMAGE>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicRgbaImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Normalized `[0.0, 1.0]` texture UV rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UvRect {
    pub u_min: f32,
    pub v_min: f32,
    pub u_max: f32,
    pub v_max: f32,
}

impl UvRect {
    /// Full texture `[0, 0] .. [1, 1]`.
    pub const FULL: Self = Self {
        u_min: 0.0,
        v_min: 0.0,
        u_max: 1.0,
        v_max: 1.0,
    };

    /// Constructs normalized UVs from an integer pixel rectangle `[x, y, w, h]` and texture size.
    pub fn from_pixels(src: [u32; 4], tex_size: [u32; 2]) -> Self {
        let tw = tex_size[0].max(1) as f32;
        let th = tex_size[1].max(1) as f32;
        Self {
            u_min: src[0] as f32 / tw,
            v_min: src[1] as f32 / th,
            u_max: (src[0] + src[2]) as f32 / tw,
            v_max: (src[1] + src[3]) as f32 / th,
        }
    }

    /// Returns `[u_min, v_min, u_max, v_max]`.
    pub const fn as_array(self) -> [f32; 4] {
        [self.u_min, self.v_min, self.u_max, self.v_max]
    }
}

impl Default for UvRect {
    fn default() -> Self {
        Self::FULL
    }
}

/// Destination geometry of a [`DrawQuad`] in logical viewport coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum QuadGeometry {
    /// Axis-aligned rectangle before optional rotation around its center.
    ///
    /// Negative `width` or `height` mirrors the quad horizontally or vertically,
    /// matching WOLF negative picture scales.
    Rect {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    /// Arbitrary 4-corner free-transform vertices `[top_left, top_right, bottom_right, bottom_left]`.
    FreeCorners([[f32; 2]; 4]),
}

impl QuadGeometry {
    /// Converts this geometry (with optional rotation in radians around its center) into
    /// `[top_left, top_right, bottom_right, bottom_left]` screen-space vertices.
    ///
    /// Rotation sign matches WOLF `7652E0` / `native_media::transformed_picture`:
    /// positive radians rotate clockwise in Y-down screen coordinates.
    pub fn to_corners(self, rotation_rad: f32) -> [[f32; 2]; 4] {
        match self {
            Self::FreeCorners(corners) => {
                if rotation_rad == 0.0 {
                    return corners;
                }
                let cx = 0.25 * (corners[0][0] + corners[1][0] + corners[2][0] + corners[3][0]);
                let cy = 0.25 * (corners[0][1] + corners[1][1] + corners[2][1] + corners[3][1]);
                let (sin, cos) = f64::from(rotation_rad).sin_cos();
                corners.map(|[px, py]| {
                    let lx = f64::from(px - cx);
                    let ly = f64::from(py - cy);
                    [
                        cx + (lx * cos - ly * sin) as f32,
                        cy + (lx * sin + ly * cos) as f32,
                    ]
                })
            }
            Self::Rect {
                x,
                y,
                width,
                height,
            } => {
                if rotation_rad == 0.0 {
                    return [
                        [x, y],
                        [x + width, y],
                        [x + width, y + height],
                        [x, y + height],
                    ];
                }
                let cx = f64::from(x) + f64::from(width) * 0.5;
                let cy = f64::from(y) + f64::from(height) * 0.5;
                let hw = f64::from(width) * 0.5;
                let hh = f64::from(height) * 0.5;
                let (sin, cos) = f64::from(rotation_rad).sin_cos();
                let local = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
                local.map(|(lx, ly)| {
                    [
                        (cx + lx * cos - ly * sin) as f32,
                        (cy + lx * sin + ly * cos) as f32,
                    ]
                })
            }
        }
    }
}

/// Single ordered 2D draw item emitted into [`RenderScene`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawQuad {
    /// Semantic layer/pass used to order compositing and tone boundaries.
    pub layer: RenderLayer,
    /// Texture source to sample.
    pub texture: TextureRef,
    /// Normalized source texture UV rect.
    pub uv: UvRect,
    /// Destination rectangle or 4-corner free-transform vertices.
    pub geometry: QuadGeometry,
    /// Clockwise rotation in radians (Y-down screen space).
    ///
    /// Use [`DrawQuad::wolf_tenths_to_radians`] to convert WOLF tenth-degree angles.
    pub rotation: f32,
    /// Opacity in `0..=255`.
    pub opacity: u8,
    /// DxLib two-pass RGB tint offsets (standard `-255..=255`, may exceed `+255` when
    /// multiple WOLF color effects stack).
    pub rgb_tint: [i16; 3],
    /// Blending equation (`Normal`, `Add`, `Sub`, `Multiply`).
    pub blend: BlendMode,
    /// Whether the active screen mask clips pixels of this quad.
    pub masked: bool,
}

impl DrawQuad {
    /// Converts WOLF tenth-degree rotation (e.g. `900` = 90°) to radians using GamePro's constant.
    pub fn wolf_tenths_to_radians(tenths: i32) -> f32 {
        (f64::from(tenths) * WOLF_TENTH_DEG_TO_RAD) as f32
    }

    /// Returns `true` if any tint channel is positive (requiring DxLib's additive second pass).
    pub const fn has_positive_tint(&self) -> bool {
        self.rgb_tint[0] > 0 || self.rgb_tint[1] > 0 || self.rgb_tint[2] > 0
    }

    /// Returns the negative-pass RGB multipliers `(255 + tint.min(0)).clamp(0, 255) / 255.0`.
    pub fn negative_tint_factors(&self) -> [f32; 3] {
        self.rgb_tint
            .map(|t| (255 + i32::from(t).min(0)).clamp(0, 255) as f32 / 255.0)
    }

    /// Returns the positive-pass additive RGB factors `tint.max(0) / 255.0`.
    pub fn positive_tint_factors(&self) -> [f32; 3] {
        self.rgb_tint.map(|t| i32::from(t).max(0) as f32 / 255.0)
    }
}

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
            Self::HsbAbsolute { .. } => false,
            Self::GaussianBlur { radius } => radius == 0,
            Self::Invert => false,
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
/// Retained on [`RenderScene::picture_filters`] for backward compatibility with existing callers;
/// new code emits ordered [`PictureFilter`] stacks in [`RenderScene::picture_conversion_filters`].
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
    InlineImage {
        path: String,
    },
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

fn default_antialias_true() -> bool {
    true
}

fn default_render_scale() -> u32 {
    1
}

const fn default_true() -> bool {
    true
}

const fn default_font_weight() -> u8 {
    5
}

/// Complete frame description emitted by `wolf-core` for `wolf-render`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderScene {
    /// Logical viewport dimensions `[width, height]` in pixels.
    pub viewport: [u32; 2],
    /// Backing framebuffer resolution multiplier (`1` = native 1:1; `2` = internal 2× HiDPI for
    /// low-res `<= 480×360` titles so `320×240` renders at `640×480` while all logical scene
    /// coordinates, physics, `150` placement, `Sys[84]`/`Sys[119]`, and input stay at `viewport`).
    #[serde(default = "default_render_scale")]
    pub render_scale: u32,
    /// Camera top-left origin `[x, y]` in logical pixels.
    pub camera: [f32; 2],
    /// Framebuffer clear color `[r, g, b, a]` in `0.0..=1.0`.
    pub clear_color: [f32; 4],
    /// Screen tone `[r, g, b, gray]` (`r,g,b` in `-255..=255`, applied before UI pictures `>= 100_000`).
    pub screen_tone: [i16; 4],
    /// Screen flash overlay applied after pictures and before transitions.
    pub screen_flash: Option<ScreenFlash>,
    /// Screen shake pixel offset `[dx, dy]`.
    pub screen_shake: [f32; 2],
    /// Optional map-layer zoom (`290` selector 2).
    pub scene_zoom: Option<SceneZoom>,
    /// Screen mask operations to bring the renderer's mask buffer up to date.
    pub screen_mask_ops: Vec<ScreenMaskOp>,
    /// Ordered draw items (back-to-front).
    pub quads: Vec<DrawQuad>,
    /// Optional active screen transition overlay.
    pub transition: Option<TransitionState>,
    /// Dynamic text overlay descriptors referenced by [`TextureRef::DynamicText`] quads.
    #[serde(default)]
    pub text_overlays: Vec<DynamicTextOverlay>,
    /// Ordered per-picture conversion filter stacks (`290[pic]` `0x150..0x180`, `0x1A0`, reset by `0x1B0`),
    /// keyed by picture ID. Renderers bake each unique `(TextureRef, revision, ops)` stack in exact order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub picture_conversion_filters: BTreeMap<i32, PictureFilter>,
    /// Legacy flat per-picture GPU pixel filters (`290` `0x150`/`0x160` HSB and `0x170` blur), keyed by picture ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub picture_filters: BTreeMap<i32, QuadFilter>,
    /// Picture IDs whose HSB filter uses DxLib `HueType=1` (`290` `0x160` Absolute Hue Lock / Colorize),
    /// active even when `(H, S, B) == (0, 0, 0)`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub picture_hsb_hue_lock: BTreeSet<i32>,
    /// Optional per-picture draw priority overrides (`290` `0x1c0`, default `0`), keyed by picture ID.
    /// Within each native picture layer bucket (`BackgroundPicture`, `MapFloorPicture`, `MapPicture`,
    /// `UiPicture`), pictures sort ascending by `(draw_priority, picture_id)` (`GamePro.exe` `0x9a5f40`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub picture_priorities: BTreeMap<i32, i32>,
    /// Map-layer HSB filter (`290` `0xB2`/`0xC2`, `[hue_deg, sat_delta, bright_delta]`), neutral `[0.0; 3]`.
    #[serde(default)]
    pub map_hsb_filter: [f32; 3],
    /// Whether `map_hsb_filter` uses DxLib `HueType=1` (`290` `0xC2` Absolute Hue Lock / Colorize).
    #[serde(default)]
    pub map_hsb_hue_lock: bool,
    /// Map-layer Gaussian blur amount (`290` `0xD2`, `0..=16`; `0` = disabled).
    #[serde(default)]
    pub map_blur_radius: u8,
    /// Full-screen output HSB filter (`290` `0x102`/`0x112`, `[hue_deg, sat_delta, bright_delta]`), neutral `[0.0; 3]`.
    #[serde(default)]
    pub screen_hsb_filter: [f32; 3],
    /// Whether `screen_hsb_filter` uses DxLib `HueType=1` (`290` `0x112` Absolute Hue Lock / Colorize).
    #[serde(default)]
    pub screen_hsb_hue_lock: bool,
    /// Full-screen output Gaussian blur amount (`290` `0x122`, `0..=16`; `0` = disabled).
    #[serde(default)]
    pub screen_blur_radius: u8,
    /// Whether the host OS mouse pointer should be visible over the viewport (`Sys[74] != 0`).
    ///
    /// WOLF scripts that draw a custom picture-based cursor (e.g. `Sys[74] = 0`) hide the native
    /// pointer while active and restore `Sys[74] = 1` on menus/dialogs.
    #[serde(default = "default_true")]
    pub cursor_visible: bool,
    /// Picture IDs with `290[pic] 0x180` (`DX_GRAPH_FILTER_INVERT`) active (RGB -> 1 - RGB).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub picture_invert: BTreeSet<i32>,
    /// Per-picture `290[pic] 0x1A0` (`DX_GRAPH_FILTER_LEVEL`) parameters `[min, max, after_min, after_max]`,
    /// keyed by picture ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub picture_level: BTreeMap<i32, [u8; 4]>,
    /// Dynamically synthesized RGBA8 textures referenced by [`TextureRef::DynamicRgba`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dynamic_images: BTreeMap<u64, DynamicRgbaImage>,
    /// Global WOLF text font weight (`Sys[125]`, `1..=10`, default `5`).
    #[serde(default = "default_font_weight")]
    pub font_weight: u8,
    /// Default smooth/bilinear texture scaling for pictures & UI (`Game.dat cfg[18]` / `Sys[140]`).
    #[serde(default)]
    pub smooth_scaling: bool,
    /// Smooth/bilinear filtering when map & events are zoomed (`Sys[122] == 1`).
    #[serde(default)]
    pub map_smooth_zoom: bool,
    /// Premultiplied-alpha compositing hint from `Game.dat cfg[38]`.
    #[serde(default)]
    pub premultiplied_alpha: bool,
}

impl RenderScene {
    /// Creates an empty black scene with the given logical viewport dimensions (`render_scale = 1`).
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            viewport: [width, height],
            render_scale: 1,
            camera: [0.0, 0.0],
            clear_color: [0.0, 0.0, 0.0, 1.0],
            screen_tone: [0, 0, 0, 0],
            screen_flash: None,
            screen_shake: [0.0, 0.0],
            scene_zoom: None,
            screen_mask_ops: Vec::new(),
            quads: Vec::new(),
            transition: None,
            text_overlays: Vec::new(),
            picture_conversion_filters: BTreeMap::new(),
            picture_filters: BTreeMap::new(),
            picture_hsb_hue_lock: BTreeSet::new(),
            picture_priorities: BTreeMap::new(),
            map_hsb_filter: [0.0, 0.0, 0.0],
            map_hsb_hue_lock: false,
            map_blur_radius: 0,
            screen_hsb_filter: [0.0, 0.0, 0.0],
            screen_hsb_hue_lock: false,
            screen_blur_radius: 0,
            cursor_visible: true,
            picture_invert: BTreeSet::new(),
            picture_level: BTreeMap::new(),
            dynamic_images: BTreeMap::new(),
            font_weight: 5,
            smooth_scaling: false,
            map_smooth_zoom: false,
            premultiplied_alpha: false,
        }
    }

    /// Recommended internal HiDPI render scale for a logical viewport:
    /// `2` for low-resolution titles (`width <= 480 && height <= 360`, e.g. `320×240 -> 640×480`),
    /// `1` for higher-resolution titles (`640×360`, `640×480`, `800×600`, `1280×720`).
    pub const fn recommended_render_scale(viewport: [u32; 2]) -> u32 {
        if viewport[0] <= 480 && viewport[1] <= 360 {
            2
        } else {
            1
        }
    }

    /// Returns the clamped active render scale (`1..=4`, never zero).
    pub const fn effective_render_scale(&self) -> u32 {
        if self.render_scale == 0 {
            1
        } else if self.render_scale > 4 {
            4
        } else {
            self.render_scale
        }
    }

    /// Returns the physical backing framebuffer dimensions `[viewport[0] * scale, viewport[1] * scale]`.
    pub const fn backing_dimensions(&self) -> [u32; 2] {
        let s = self.effective_render_scale();
        let w = if self.viewport[0] == 0 { 1 } else { self.viewport[0] };
        let h = if self.viewport[1] == 0 { 1 } else { self.viewport[1] };
        [w.saturating_mul(s), h.saturating_mul(s)]
    }

    /// Stably sorts `quads` by [`RenderLayer`] back-to-front, honoring any non-zero per-picture
    /// `draw_priority` (`290` `0x1c0`) within each native picture layer bucket (`GamePro.exe` `0x9a5f40`).
    pub fn sort_quads(&mut self) {
        if self.picture_priorities.is_empty() {
            self.quads.sort_by_key(|q| q.layer);
        } else {
            let priorities = &self.picture_priorities;
            self.quads.sort_by_key(|q| match q.layer {
                RenderLayer::MapParallax => (0u8, 0i32, 0i32),
                RenderLayer::BackgroundPicture(id) => {
                    (1, priorities.get(&id).copied().unwrap_or(0), id)
                }
                RenderLayer::MapTilePriority0 => (2, 0, 0),
                RenderLayer::MapFloorPicture(id) => {
                    (3, priorities.get(&id).copied().unwrap_or(0), id)
                }
                RenderLayer::MapActorBelow { depth_y, sub_order } => (4, depth_y, sub_order),
                RenderLayer::MapInterleaved { depth_y, sub_order } => (5, depth_y, sub_order),
                RenderLayer::MapActorAbove { depth_y, sub_order } => (6, depth_y, sub_order),
                RenderLayer::MapTilePriority2 => (7, 0, 0),
                RenderLayer::MapFog => (8, 0, 0),
                RenderLayer::MapAttachedPicture(id) => {
                    (9, priorities.get(&id).copied().unwrap_or(0), id)
                }
                RenderLayer::MapPicture(id) => {
                    (10, priorities.get(&id).copied().unwrap_or(0), id)
                }
                RenderLayer::UiPicture(id) => {
                    (11, priorities.get(&id).copied().unwrap_or(0), id)
                }
                RenderLayer::ScreenOverlay(id) => (12, 0, id),
            });
        }
    }

    /// Returns the ordered `290[pic]` conversion filter operations active for `picture_id`.
    ///
    /// Prefers [`Self::picture_conversion_filters`] when present; otherwise transparently
    /// synthesizes equivalent ops from legacy [`Self::picture_filters`] /
    /// [`Self::picture_hsb_hue_lock`] / [`Self::picture_level`] / [`Self::picture_invert`]
    /// fields (zero allocation when no filters are active).
    pub fn picture_conversion_ops(&self, picture_id: i32) -> Cow<'_, [ConversionFilterOp]> {
        if let Some(pf) = self.picture_conversion_filters.get(&picture_id) {
            return Cow::Borrowed(pf.ops.as_slice());
        }
        let hue_lock = !self.picture_hsb_hue_lock.is_empty()
            && self.picture_hsb_hue_lock.contains(&picture_id);
        let filter = if self.picture_filters.is_empty() {
            None
        } else {
            self.picture_filters.get(&picture_id).copied()
        };
        let level = if self.picture_level.is_empty() {
            None
        } else {
            self.picture_level.get(&picture_id).copied()
        };
        let invert = !self.picture_invert.is_empty() && self.picture_invert.contains(&picture_id);
        if !hue_lock && filter.is_none() && level.is_none() && !invert {
            return Cow::Borrowed(&[]);
        }
        let synthesized = PictureFilter::from_legacy(filter, hue_lock, level, invert);
        if synthesized.is_empty() {
            Cow::Borrowed(&[])
        } else {
            Cow::Owned(synthesized.ops)
        }
    }

    /// Returns the ordered `290[pic]` conversion filter operations active for `quad`.
    pub fn quad_conversion_ops(&self, quad: &DrawQuad) -> Cow<'_, [ConversionFilterOp]> {
        let Some(id) = quad.layer.picture_id() else {
            return Cow::Borrowed(&[]);
        };
        self.picture_conversion_ops(id)
    }

    /// Returns `true` when `quad` has a DxLib `HueType=1` (`0x160`) Absolute Hue Lock filter active.
    pub fn quad_hsb_hue_lock(&self, quad: &DrawQuad) -> bool {
        let Some(id) = quad.layer.picture_id() else {
            return false;
        };
        if let Some(pf) = self.picture_conversion_filters.get(&id) {
            return pf.legacy_quad_filter_summary().1;
        }
        !self.picture_hsb_hue_lock.is_empty() && self.picture_hsb_hue_lock.contains(&id)
    }

    /// Returns the active [`QuadFilter`] summary for `quad`, if any (including `HueType=1` filters at `[0, 0, 0]`).
    pub fn quad_filter(&self, quad: &DrawQuad) -> Option<QuadFilter> {
        let id = quad.layer.picture_id()?;
        if let Some(pf) = self.picture_conversion_filters.get(&id) {
            return pf.legacy_quad_filter_summary().0;
        }
        let hue_lock = self.picture_hsb_hue_lock.contains(&id);
        match self.picture_filters.get(&id).copied() {
            Some(f) if hue_lock || !f.is_neutral() => Some(f),
            None if hue_lock => Some(QuadFilter::NEUTRAL),
            _ => None,
        }
    }

    /// Returns `true` when `map_hsb_filter` (`290` `0xB2`/`0xC2`) is active.
    pub fn has_map_hsb_filter(&self) -> bool {
        self.map_hsb_hue_lock || hsb_filter_is_active(self.map_hsb_filter)
    }

    /// Returns `true` when `map_blur_radius` (`290` `0xD2`) is active (`> 0`).
    pub fn has_map_blur_filter(&self) -> bool {
        self.map_blur_radius > 0
    }

    /// Returns `true` when `screen_hsb_filter` (`290` `0x102`/`0x112`) is active.
    pub fn has_screen_hsb_filter(&self) -> bool {
        self.screen_hsb_hue_lock || hsb_filter_is_active(self.screen_hsb_filter)
    }

    /// Returns `true` when `screen_blur_radius` (`290` `0x122`) is active (`> 0`).
    pub fn has_screen_blur_filter(&self) -> bool {
        self.screen_blur_radius > 0
    }

    /// Returns `true` when `quad` has a `290[pic] 0x180` color invert filter active.
    pub fn quad_invert(&self, quad: &DrawQuad) -> bool {
        let Some(id) = quad.layer.picture_id() else {
            return false;
        };
        if let Some(pf) = self.picture_conversion_filters.get(&id) {
            let count = pf
                .ops
                .iter()
                .filter(|op| matches!(op, ConversionFilterOp::Invert))
                .count();
            return count % 2 == 1;
        }
        !self.picture_invert.is_empty() && self.picture_invert.contains(&id)
    }

    /// Returns the active `290[pic] 0x1A0` level correction `[min, max, after_min, after_max]` for `quad`, if any.
    pub fn quad_level(&self, quad: &DrawQuad) -> Option<[u8; 4]> {
        let id = quad.layer.picture_id()?;
        if let Some(pf) = self.picture_conversion_filters.get(&id) {
            return pf.ops.iter().rev().find_map(|op| match *op {
                ConversionFilterOp::Level {
                    min,
                    max,
                    after_min,
                    after_max,
                } => Some([min, max, after_min, after_max]),
                _ => None,
            });
        }
        if self.picture_level.is_empty() {
            return None;
        }
        self.picture_level.get(&id).copied()
    }

    /// Returns `true` when `quad` has any per-picture conversion filter (HSB, blur, invert, or level).
    pub fn quad_has_any_filter(&self, quad: &DrawQuad) -> bool {
        !self.quad_conversion_ops(quad).is_empty()
    }

    /// Builds a map-only scene snapshot matching WOLF 3.72 `<MAP_SCREENSHOT>` (`sub_A25A20` L731):
    /// retains only map/event/background/fog quads affected by `screen_tone` (excluding standard
    /// pictures `0..`, UI pictures `>= 100_000`, built-in message/choice boxes, screen flash,
    /// post-UI screen filters, and active transitions).
    pub fn map_only_clone(&self) -> Self {
        let mut copy = self.clone();
        copy.quads.retain(|q| q.layer.affected_by_screen_tone());
        copy.screen_flash = None;
        copy.transition = None;
        copy.screen_hsb_filter = [0.0, 0.0, 0.0];
        copy.screen_hsb_hue_lock = false;
        copy.screen_blur_radius = 0;
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradient_spec_uses_native_digit_times_29_mapping() {
        let grad = GradientSpec::parse("<GRADY-000-725>", 1280, 720).unwrap();
        assert_eq!(grad.axis, GradientAxis::Vertical);
        assert_eq!(grad.start_rgb, [0, 0, 0]);
        assert_eq!(grad.end_rgb, [203, 58, 145]);
        assert_eq!(grad.sample_rgb(0, 0), [0, 0, 0]);
        assert_eq!(grad.sample_rgb(0, 360), [101, 29, 72]);
        assert_eq!(grad.sample_rgb(0, 719), [202, 57, 144]);

        let nine = GradientSpec::parse("<GRADX-999-555>", 10, 2).unwrap();
        assert_eq!(nine.start_rgb, [255, 255, 255]);
        assert_eq!(nine.end_rgb, [145, 145, 145]);

        assert!(GradientSpec::parse("<GRADZ-000-000>", 10, 10).is_err());
        assert!(GradientSpec::parse("<GRADY-00a-000>", 10, 10).is_err());
        let empty = GradientSpec::parse("<GRADY-000-000>", 0, 10).unwrap();
        assert!(empty.is_empty());
        assert_eq!((empty.width, empty.height), (0, 10));
        let neg = GradientSpec::parse("<GRADX-999-333>", -5, 218).unwrap();
        assert!(neg.is_empty());
        let huge = GradientSpec::parse("<GRADX-123-789>", 10_000, 5_000).unwrap();
        assert!(!huge.is_empty());
        assert_eq!((huge.width, huge.height), (10_000, 5_000));
    }

    #[test]
    fn tr_ink_offset_matches_ida_verified_boundary_and_midpoint_values() {
        let full_old = TransitionState::compute_ink_offset(255);
        assert_eq!(TransitionState::evaluate_mask_alpha(0, full_old), 1.0);
        assert_eq!(TransitionState::evaluate_mask_alpha(255, full_old), 1.0);

        let full_new = TransitionState::compute_ink_offset(0);
        assert_eq!(TransitionState::evaluate_mask_alpha(0, full_new), 0.0);
        assert_eq!(TransitionState::evaluate_mask_alpha(255, full_new), 0.0);

        // draw_timer = 2, duration = 4 -> opacity = 127
        let mid = TransitionState::from_timers(
            TransitionKind::Mask {
                texture: TextureRef::ImagePath("SystemGraphic/tr_ink.png".into()),
            },
            TextureRef::ScreenCapture { capture_id: 1 },
            2,
            4,
            false,
        );
        assert_eq!(mid.opacity, 127);
        assert_eq!(TransitionState::evaluate_mask_alpha(0, mid.ink_offset), 0.0);
        let a_mid = TransitionState::evaluate_mask_alpha(128, mid.ink_offset);
        assert_eq!((255.0 * a_mid).round() as u8, 124);
        assert_eq!((255.0 * (1.0 - a_mid)).round() as u8, 131);
        assert_eq!(
            TransitionState::evaluate_mask_alpha(255, mid.ink_offset),
            1.0
        );
    }

    #[test]
    fn render_scene_json_round_trip() {
        let mut scene = RenderScene::new(1280, 720);
        scene.screen_tone = [-64, 0, 32, 0];
        scene.screen_shake = [4.0, -2.0];
        scene.scene_zoom = Some(SceneZoom {
            center: [640.0, 360.0],
            scale_percent: 150.0,
        });
        scene.quads.push(DrawQuad {
            layer: RenderLayer::MapPicture(10),
            texture: TextureRef::ImagePath("Picture/bg.png".into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 10.0,
                y: 20.0,
                width: 320.0,
                height: 240.0,
            },
            rotation: DrawQuad::wolf_tenths_to_radians(900),
            opacity: 200,
            rgb_tint: [50, -30, 0],
            blend: BlendMode::Add,
            masked: true,
        });
        let json = serde_json::to_string(&scene).unwrap();
        let restored: RenderScene = serde_json::from_str(&json).unwrap();
        assert_eq!(scene, restored);
    }

    #[test]
    fn nine_slice_spec_accepts_animated_tiny_and_oversized_dimensions() {
        let tiny = NineSliceSpec::new("SystemFile/Window.png", [48, 48], 8, 0).unwrap();
        assert_eq!(tiny.corner_size(), [16, 16]);
        assert_eq!([tiny.width, tiny.height], [8, 1]);

        let huge = NineSliceSpec::new("SystemFile/Window.png", [48, 48], 8000, 8000).unwrap();
        assert_eq!([huge.width, huge.height], [8000, 8000]);

        // Non-3-divisible skins (e.g. `640x360`, `40x40`, `2x2`) are valid per native WOLF integer `dim / 3`
        let hd = NineSliceSpec::new("Effect/Eff_hiiro.png", [640, 360], 640, 360).unwrap();
        assert_eq!(hd.corner_size(), [213, 120]);
        assert!((hd.u_steps()[1] - 213.0 / 640.0).abs() < 1e-6);
        assert!((hd.u_steps()[2] - 427.0 / 640.0).abs() < 1e-6);
        assert!((hd.v_steps()[1] - 1.0 / 3.0).abs() < 1e-6);

        let small = NineSliceSpec::new("tiny.png", [2, 2], 64, 64).unwrap();
        assert_eq!(small.corner_size(), [0, 0]);
        assert_eq!(small.u_steps(), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(small.v_steps(), [0.0, 0.0, 1.0, 1.0]);

        // Zero-sized skins are still rejected
        assert!(NineSliceSpec::new("empty.png", [0, 48], 64, 64).is_err());
        assert!(NineSliceSpec::new("empty.png", [48, 0], 64, 64).is_err());
    }

    #[test]
    fn screen_tone_only_affects_map_and_negative_background_pictures() {
        assert!(RenderLayer::MapParallax.affected_by_screen_tone());
        assert!(RenderLayer::MapParallax.is_map_pass());
        assert!(RenderLayer::MapParallax < RenderLayer::BackgroundPicture(i32::MIN));
        assert!(RenderLayer::BackgroundPicture(-100_000).affected_by_screen_tone());
        assert!(!RenderLayer::BackgroundPicture(-100_000).is_map_pass());
        assert!(RenderLayer::BackgroundPicture(-300_000).affected_by_screen_tone());
        assert!(RenderLayer::MapTilePriority0.affected_by_screen_tone());
        assert!(RenderLayer::MapFloorPicture(-2).affected_by_screen_tone());
        assert!(!RenderLayer::MapFloorPicture(-2).is_map_pass());
        assert!(
            RenderLayer::MapActorBelow {
                depth_y: 32,
                sub_order: 0
            }
            .affected_by_screen_tone()
        );
        assert!(
            RenderLayer::MapInterleaved {
                depth_y: 32,
                sub_order: 0
            }
            .affected_by_screen_tone()
        );
        assert!(
            RenderLayer::MapActorAbove {
                depth_y: 32,
                sub_order: 0
            }
            .affected_by_screen_tone()
        );
        assert!(RenderLayer::MapTilePriority2.affected_by_screen_tone());
        assert!(RenderLayer::MapFog.affected_by_screen_tone());
        assert!(RenderLayer::MapFog.is_map_pass());
        // Positive-ID pictures (`0..99_999` and `>= 100_000`) are drawn above map screen tone.
        assert!(!RenderLayer::MapPicture(0).affected_by_screen_tone());
        assert!(!RenderLayer::MapPicture(1).affected_by_screen_tone());
        assert!(!RenderLayer::MapPicture(99_999).affected_by_screen_tone());
        assert!(!RenderLayer::UiPicture(100_000).affected_by_screen_tone());
        assert!(!RenderLayer::ScreenOverlay(0).affected_by_screen_tone());

        // Exact 4-layer picture mapping & full painter's order (`GamePro.exe` `0x47a590`, `0x4c10d0..0x4c12c3`)
        assert_eq!(
            RenderLayer::for_picture_id(-100_000),
            RenderLayer::BackgroundPicture(-100_000)
        );
        assert_eq!(
            RenderLayer::for_picture_id(-99_999),
            RenderLayer::MapFloorPicture(-99_999)
        );
        assert_eq!(
            RenderLayer::for_picture_id(-2),
            RenderLayer::MapFloorPicture(-2)
        );
        assert_eq!(
            RenderLayer::for_picture_id(-1),
            RenderLayer::MapFloorPicture(-1)
        );
        assert_eq!(RenderLayer::for_picture_id(0), RenderLayer::MapPicture(0));
        assert_eq!(
            RenderLayer::for_picture_id(99_999),
            RenderLayer::MapPicture(99_999)
        );
        assert_eq!(
            RenderLayer::for_picture_id(100_000),
            RenderLayer::UiPicture(100_000)
        );
        assert_eq!(RenderLayer::MapFloorPicture(-2).picture_id(), Some(-2));

        let ordered = [
            RenderLayer::MapParallax,
            RenderLayer::BackgroundPicture(-100_000),
            RenderLayer::MapTilePriority0,
            RenderLayer::MapFloorPicture(-2),
            RenderLayer::MapActorBelow {
                depth_y: 32,
                sub_order: 0,
            },
            RenderLayer::MapInterleaved {
                depth_y: 32,
                sub_order: 0,
            },
            RenderLayer::MapActorAbove {
                depth_y: 32,
                sub_order: 0,
            },
            RenderLayer::MapTilePriority2,
            RenderLayer::MapFog,
            RenderLayer::MapPicture(0),
            RenderLayer::UiPicture(100_000),
            RenderLayer::ScreenOverlay(0),
        ];
        for pair in ordered.windows(2) {
            assert!(
                pair[0] < pair[1],
                "expected {:?} < {:?}",
                pair[0],
                pair[1]
            );
        }

        // Verify `sort_quads` preserves exact `MapTilePriority2 < MapFog < MapPicture` order even
        // when non-empty `picture_priorities` takes the custom tuple-key branch.
        let mut scene = RenderScene::new(320, 240);
        scene.picture_priorities.insert(0, -10);
        for layer in [
            RenderLayer::MapPicture(0),
            RenderLayer::MapFog,
            RenderLayer::MapTilePriority2,
            RenderLayer::MapParallax,
        ] {
            scene.quads.push(DrawQuad {
                layer,
                texture: TextureRef::SolidWhite,
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 8.0,
                    height: 8.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            });
        }
        scene.sort_quads();
        let sorted_layers: Vec<_> = scene.quads.iter().map(|q| q.layer).collect();
        assert_eq!(
            sorted_layers,
            vec![
                RenderLayer::MapParallax,
                RenderLayer::MapTilePriority2,
                RenderLayer::MapFog,
                RenderLayer::MapPicture(0),
            ]
        );
    }

    #[test]
    fn render_scale_recommendations_backing_dimensions_and_legacy_serde() {
        assert_eq!(RenderScene::recommended_render_scale([320, 240]), 2);
        assert_eq!(RenderScene::recommended_render_scale([480, 360]), 2);
        assert_eq!(RenderScene::recommended_render_scale([640, 360]), 1);
        assert_eq!(RenderScene::recommended_render_scale([640, 480]), 1);
        assert_eq!(RenderScene::recommended_render_scale([1280, 720]), 1);

        let mut scene = RenderScene::new(320, 240);
        assert_eq!(scene.render_scale, 1);
        assert_eq!(scene.backing_dimensions(), [320, 240]);

        scene.render_scale = 2;
        assert_eq!(scene.effective_render_scale(), 2);
        assert_eq!(scene.backing_dimensions(), [640, 480]);

        scene.render_scale = 0;
        assert_eq!(scene.effective_render_scale(), 1);
        scene.render_scale = 9;
        assert_eq!(scene.effective_render_scale(), 4);

        // `#316` legacy RenderScene JSON without `render_scale` or `cursor_visible` defaults cleanly
        let mut val = serde_json::to_value(RenderScene::new(320, 240)).unwrap();
        val.as_object_mut().unwrap().remove("render_scale");
        val.as_object_mut().unwrap().remove("cursor_visible");
        let legacy: RenderScene = serde_json::from_value(val).unwrap();
        assert_eq!(legacy.render_scale, 1);
        assert!(legacy.cursor_visible);
        assert_eq!(legacy.backing_dimensions(), [320, 240]);
    }

    #[test]
    fn issue24_gradient_spec_clamps_dimensions_and_detects_empty() {
        let zero_w = GradientSpec::parse("<GRADX-999-000>", 0, 24).expect("zero width parses");
        assert_eq!((zero_w.width, zero_w.height), (0, 24));
        assert!(zero_w.is_empty());

        let neg_h = GradientSpec::parse("<GRADY-900-009>", 64, -10)
            .expect("negative height clamps to 0");
        assert_eq!((neg_h.width, neg_h.height), (64, 0));
        assert!(neg_h.is_empty());

        let huge = GradientSpec::parse("<GRADX-123-456>", 99_999_999, 48).expect("huge width clamps");
        assert_eq!(huge.width, 16_777_216);
        assert_eq!(huge.height, 48);
        assert!(!huge.is_empty());
    }
}
