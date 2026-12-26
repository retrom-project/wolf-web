//! Pure-data rendering scene contract emitted by `wolf-core` and consumed by `wolf-render`.
//!
//! `wolf-core` never performs full-frame CPU pixel compositing; each tick produces an ordered
//! [`RenderScene`] draw list describing tiles, actors, pictures, screen tone/flash, masks,
//! and transitions so GPU (`wgpu`) and headless software backends render identically.

mod filters;
mod geometry;
mod overlay;

pub use filters::{
    ConversionFilterOp, MAX_CONVERSION_FILTER_OPS, PictureFilter, QuadFilter, hsb_filter_is_active,
    wrap_hue_signed_deg,
};
pub use geometry::{
    DrawQuad, DynamicRgbaImage, GradientAxis, GradientSpec, NineSliceSpec, QuadGeometry,
    TextureRef, UvRect,
};
pub use overlay::{
    CaptureRequest, DynamicTextOverlay, DynamicTextRun, DynamicTextRunKind, SceneZoom, ScreenFlash,
    ScreenMaskOp, TransitionKind, TransitionState,
};

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// IDA-verified binary64 pi constant from GamePro (`CA7F28`/`CA85A0`/`CA83D8`).
#[allow(clippy::approx_constant)]
pub const WOLF_PI: f64 = 3.1415926535;

/// Tenth-degree to radian conversion factor (`WOLF_PI / 1800.0`).
pub const WOLF_TENTH_DEG_TO_RAD: f64 = 0.0017453292519444446;

/// DxLib / WOLF RPG Editor 2D blend modes (`FA3690` blend table & `99FA9D..99FAB9`).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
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
    /// Newly created `<SCREENSHOT>`, `<MAP_SCREENSHOT>`, or transition capture requests issued
    /// during this tick (even when the owning picture starts at `opacity == 0` or `delay > 0`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_requests: Vec<CaptureRequest>,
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
            capture_requests: Vec::new(),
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
        let w = if self.viewport[0] == 0 {
            1
        } else {
            self.viewport[0]
        };
        let h = if self.viewport[1] == 0 {
            1
        } else {
            self.viewport[1]
        };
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
                RenderLayer::MapPicture(id) => (10, priorities.get(&id).copied().unwrap_or(0), id),
                RenderLayer::UiPicture(id) => (11, priorities.get(&id).copied().unwrap_or(0), id),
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

    /// Collects all unique full-framebuffer `ScreenCapture` IDs required by this scene (from
    /// creation-tick `capture_requests`, visible quads, active transitions, and screen mask ops).
    pub fn collect_screen_capture_ids(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        let mut push_id = |capture_id: u64| {
            if !ids.contains(&capture_id) {
                ids.push(capture_id);
            }
        };
        for req in &self.capture_requests {
            if !req.map_only {
                push_id(req.capture_id);
            }
        }
        let mut push_tex = |tex: &TextureRef| {
            if let TextureRef::ScreenCapture { capture_id } = tex {
                push_id(*capture_id);
            }
        };
        for quad in &self.quads {
            push_tex(&quad.texture);
        }
        if let Some(transition) = &self.transition {
            push_tex(&transition.captured);
            if let TransitionKind::Mask { texture } = &transition.kind {
                push_tex(texture);
            }
        }
        for op in &self.screen_mask_ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
            {
                push_tex(texture);
            }
        }
        ids
    }

    /// Collects all unique pre-UI `MapCapture` IDs required by this scene (from creation-tick
    /// `capture_requests`, visible quads, active transitions, and screen mask ops).
    pub fn collect_map_capture_ids(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        let mut push_id = |capture_id: u64| {
            if !ids.contains(&capture_id) {
                ids.push(capture_id);
            }
        };
        for req in &self.capture_requests {
            if req.map_only {
                push_id(req.capture_id);
            }
        }
        let mut push_tex = |tex: &TextureRef| {
            if let TextureRef::MapCapture { capture_id } = tex {
                push_id(*capture_id);
            }
        };
        for quad in &self.quads {
            push_tex(&quad.texture);
        }
        if let Some(transition) = &self.transition {
            push_tex(&transition.captured);
            if let TransitionKind::Mask { texture } = &transition.kind {
                push_tex(texture);
            }
        }
        for op in &self.screen_mask_ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
            {
                push_tex(texture);
            }
        }
        ids
    }

    /// Builds a map-only scene snapshot matching WOLF 3.72 `<MAP_SCREENSHOT>` (`sub_A25A20` L731):
    /// retains only map/event/background/fog quads affected by `screen_tone` (excluding standard
    /// pictures `0..`, UI pictures `>= 100_000`, built-in message/choice boxes, screen flash,
    /// post-UI screen filters, and active transitions).
    pub fn map_only_clone(&self) -> Self {
        let mut copy = self.clone();
        copy.quads.retain(|q| q.layer.affected_by_screen_tone());
        copy.capture_requests.clear();
        copy.screen_flash = None;
        copy.transition = None;
        copy.screen_hsb_filter = [0.0, 0.0, 0.0];
        copy.screen_hsb_hue_lock = false;
        copy.screen_blur_radius = 0;
        copy
    }

    /// Like [`Self::map_only_clone`], also excluding any quad referencing
    /// `TextureRef::MapCapture { capture_id }` so a Tick-1 negative-ID `<MAP_SCREENSHOT>` picture
    /// never self-references when snapshotting the initial map scene.
    pub fn map_only_clone_without_capture(&self, capture_id: u64) -> Self {
        let mut copy = self.map_only_clone();
        copy.quads.retain(
            |q| !matches!(q.texture, TextureRef::MapCapture { capture_id: id } if id == capture_id),
        );
        copy
    }
}

#[cfg(test)]
mod tests;
