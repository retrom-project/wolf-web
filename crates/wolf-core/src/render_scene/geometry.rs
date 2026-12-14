//! Procedural gradient, 9-slice window, texture reference, UV, and quad geometry types.

use super::{BlendMode, RenderLayer, WOLF_TENTH_DEG_TO_RAD};
use serde::{Deserialize, Serialize};

const MAX_GRADIENT_AXIS: i32 = 16_777_216;
const MAX_WINDOW_AXIS: i32 = 16_777_216;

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

/// Single ordered 2D draw item emitted into [`super::RenderScene`].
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
