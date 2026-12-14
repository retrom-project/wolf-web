//! IDA-verified WOLF map tile & actor geometry resolvers emitting pure [`DrawQuad`]s.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_tile_render.rs` `9D0B20`/`9D1132`/`9D14C4`/`9D244F`,
//! `native_actor_render.rs` `9CE970`/`9CA770`/`9F3AC0`, `native_scene_render.rs` `9D7360`).
//! Never copies or blits pixels on the CPU; every resolved tile/actor emits GPU-ready draw quads.

use crate::render_scene::{
    BlendMode, DrawQuad, QuadGeometry, RenderLayer, SceneZoom, TextureRef, UvRect,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Number of image/flag slots in WOLF 1.x (`0xCF..=0xD0`) tilesets: 1 base + 7 autotiles (#26).
pub const WOLF1_TILESET_SLOTS: usize = 8;
/// Number of image/flag slots in WOLF 2.x (`0xD1`) tilesets: 1 base + 15 autotiles.
pub const WOLF2_TILESET_SLOTS: usize = 16;
/// Number of image/flag slots in WOLF 3.x (`0xD3`) tilesets: 1 base + 31 autotiles.
pub const WOLF3_TILESET_SLOTS: usize = 32;

/// Errors returned while resolving tile or actor geometry.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TileActorError {
    #[error("unsupported tile pixel size: {0}")]
    UnsupportedTileSize(u32),
    #[error(
        "unsupported tileset slot count: {0} (expected 8 for WOLF 1.x, 16 for WOLF 2.x, or 32 for WOLF 3.x)"
    )]
    UnsupportedSlotCount(usize),
    #[error("unsupported autotile group {group} for word {word}")]
    UnsupportedAutoGroup { group: usize, word: i32 },
    #[error("tile image index {0} exceeds tileset")]
    MissingTileImage(usize),
    #[error("base tile atlas {0} must have eight whole-tile columns")]
    InvalidBaseAtlas(String),
    #[error("auto tile atlas {0} needs whole frames and at least five rows")]
    InvalidAutoAtlas(String),
    #[error("tile word {word} exceeds atlas {path}")]
    TileOutOfBounds { word: i32, path: String },
    #[error("tile source coordinate overflow")]
    SourceOverflow,
    #[error("actor image dimensions exceed drawable bounds")]
    InvalidActorImageSize,
    #[error("actor tile size exceeds drawable bounds")]
    InvalidActorTileSize,
    #[error("actor tile {0} lies outside tileset image")]
    ActorTileOutOfBounds(i32),
    #[error("unsupported actor graphic selector {0}")]
    UnsupportedActorSelector(i32),
    #[error("actor graphic prefix transformations are not implemented: {0}")]
    UnsupportedActorPrefix(String),
    #[error(
        "unsupported actor direction/pattern configuration (directions={directions}, patterns={patterns})"
    )]
    InvalidActorConfig { directions: u8, patterns: u8 },
    #[error("actor frame {frame} outside {patterns} patterns")]
    ActorFrameOutOfRange { frame: i16, patterns: u8 },
    #[error("unsupported actor direction {0}")]
    UnsupportedActorDirection(i16),
    #[error("actor image is smaller than its configured atlas")]
    ActorImageTooSmall,
    #[error("map tile index {0} exceeds tile buffer")]
    MapTileIndexOutOfBounds(usize),
    #[error("dimension lookup failed: {0}")]
    DimensionLookup(String),
}

/// Resolved tile or autotile quadrant source/destination geometry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileDraw {
    pub path: String,
    /// Atlas `[x, y, width, height]` in pixels.
    pub source: [u32; 4],
    /// Atlas dimensions `[width, height]` in pixels.
    pub atlas_size: [u32; 2],
    /// Tile-local `[x, y, width, height]` in pixels (before map cell offset).
    pub destination: [i32; 4],
    /// Render priority (`9D0B20`: bit `0x10` wins -> `2`, else bit `0x100` -> `1`, else `0`).
    pub priority: u8,
}

impl TileDraw {
    /// Converts this resolved tile/quadrant into a GPU-ready [`DrawQuad`].
    pub fn to_draw_quad(
        &self,
        cell_screen_origin: [f32; 2],
        depth_y: i32,
        sub_order: i32,
    ) -> DrawQuad {
        let layer = match self.priority {
            0 => RenderLayer::MapTilePriority0,
            1 => RenderLayer::MapInterleaved { depth_y, sub_order },
            _ => RenderLayer::MapTilePriority2,
        };
        DrawQuad {
            layer,
            texture: TextureRef::ImagePath(self.path.clone()),
            uv: UvRect::from_pixels(self.source, self.atlas_size),
            geometry: QuadGeometry::Rect {
                x: cell_screen_origin[0] + self.destination[0] as f32,
                y: cell_screen_origin[1] + self.destination[1] as f32,
                width: self.destination[2] as f32,
                height: self.destination[3] as f32,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        }
    }
}

/// Extracts the IDA-verified autotile animation frame period from a filename (`9D17A9`/`9D17B2`).
///
/// Matches case-sensitive `_FRAME=N`, defaults to `20`, clamps negative values to `1`,
/// and clamps non-negative parsed integers to `1..=i32::MAX`.
pub fn animation_period(path: &str) -> u64 {
    let Some((_, suffix)) = path.split_once("_FRAME=") else {
        return 20;
    };
    let suffix = suffix.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (negative, digits) = if let Some(s) = suffix.strip_prefix('-') {
        (true, s)
    } else {
        (false, suffix.strip_prefix('+').unwrap_or(suffix))
    };
    let value = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0_u64, |acc, digit| {
            acc.saturating_mul(10)
                .saturating_add(u64::from(digit - b'0'))
        });
    if negative {
        1
    } else {
        value.clamp(1, i32::MAX as u64)
    }
}

/// Resolves one WOLF map tile word into 0 (empty/skipped), 1 (base tile), or 4 (autotile
/// quadrant) [`TileDraw`] records, inferring 16-slot (WOLF 2.x) when `images.len() == 16`
/// and 32-slot (WOLF 3.x) otherwise.
///
/// For explicit slot count control (e.g. from `wolf-data::TileSet::slot_count`), use
/// [`resolve_tile_word_with_slots`].
pub fn resolve_tile_word(
    word: i32,
    images: &[String],
    flags: &[i32],
    tile_px: u32,
    tick: u64,
    dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Result<Vec<TileDraw>, TileActorError> {
    let slot_count = match images.len() {
        WOLF1_TILESET_SLOTS => WOLF1_TILESET_SLOTS,
        WOLF2_TILESET_SLOTS => WOLF2_TILESET_SLOTS,
        _ => WOLF3_TILESET_SLOTS,
    };
    resolve_tile_word_with_slots(word, images, flags, slot_count, tile_px, tick, dimensions)
}

/// Resolves one WOLF map tile word with an explicit tileset `slot_count` (`16` for WOLF 2.x
/// `0xCF..=0xD2`, `32` for WOLF 3.x `0xD3`).
///
/// - `images`: tileset image paths (`[0]` = base atlas, `[1..slot_count]` = autotile atlases).
/// - `flags`: tileset tile flags (`[0..slot_count]` = autotile flags, `[slot_count..]` = base tile flags).
/// - `tick`: map animation clock (`14E0F6C`).
pub fn resolve_tile_word_with_slots(
    word: i32,
    images: &[String],
    flags: &[i32],
    slot_count: usize,
    tile_px: u32,
    tick: u64,
    mut dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Result<Vec<TileDraw>, TileActorError> {
    if !matches!(
        slot_count,
        WOLF1_TILESET_SLOTS | WOLF2_TILESET_SLOTS | WOLF3_TILESET_SLOTS
    ) {
        return Err(TileActorError::UnsupportedSlotCount(slot_count));
    }
    // 9D2BB8 skips negative words; 9D238B skips auto group 1.
    if word < 0 || (100_000..200_000).contains(&word) {
        return Ok(Vec::new());
    }
    if tile_px == 0 || tile_px > 8192 || !tile_px.is_multiple_of(2) {
        return Err(TileActorError::UnsupportedTileSize(tile_px));
    }
    let auto = word >= 100_000;
    let group = word as usize / 100_000;
    if auto && !(2..=slot_count).contains(&group) {
        return Err(TileActorError::UnsupportedAutoGroup { group, word });
    }
    let image_index = if auto { group - 1 } else { 0 };
    let path = images
        .get(image_index)
        .ok_or(TileActorError::MissingTileImage(image_index))?;
    // Empty tileset entries are disabled (9D1337/9D17FE).
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let flag_index = if auto {
        group - 1
    } else {
        word as usize + slot_count
    };
    let flag = flags.get(flag_index).copied().unwrap_or(0);
    // 9D0B20: bit 0x10 wins (priority 2), otherwise bit 0x100 selects 1 or 0.
    let priority = if flag & 0x10 != 0 {
        2
    } else {
        ((flag >> 8) & 1) as u8
    };
    let [width, height] = dimensions(path).map_err(TileActorError::DimensionLookup)?;
    if !auto {
        // 9D1132 validates eight columns.
        if width != tile_px * 8 || !height.is_multiple_of(tile_px) {
            return Err(TileActorError::InvalidBaseAtlas(path.clone()));
        }
        let index = word as u32;
        let y = (index / 8)
            .checked_mul(tile_px)
            .ok_or(TileActorError::SourceOverflow)?;
        if y.checked_add(tile_px).is_none_or(|bottom| bottom > height) {
            return Err(TileActorError::TileOutOfBounds {
                word,
                path: path.clone(),
            });
        }
        return Ok(vec![TileDraw {
            path: path.clone(),
            source: [(index % 8) * tile_px, y, tile_px, tile_px],
            atlas_size: [width, height],
            destination: [0, 0, tile_px as i32, tile_px as i32],
            priority,
        }]);
    }

    // 9D14C4/9D14E8: autotile requires >= 1 whole frame and at least 5 whole rows.
    if width < tile_px
        || !width.is_multiple_of(tile_px)
        || height < tile_px * 5
        || !height.is_multiple_of(tile_px)
    {
        return Err(TileActorError::InvalidAutoAtlas(path.clone()));
    }
    let frames = width / tile_px;
    let frame = ((tick / animation_period(path)) % u64::from(frames)) as u32;
    let code = word as u32 % 100_000;
    let rows = [code / 1000, (code / 100) % 10, (code / 10) % 10, code % 10];
    let half = tile_px / 2;
    let mut draws = Vec::with_capacity(4);
    for (quadrant, row) in rows.into_iter().enumerate() {
        let x = (quadrant as u32 % 2) * half;
        let y = (quadrant as u32 / 2) * half;
        let source_y = row
            .checked_mul(tile_px)
            .and_then(|n| n.checked_add(y))
            .ok_or(TileActorError::SourceOverflow)?;
        if source_y
            .checked_add(half)
            .is_none_or(|bottom| bottom > height)
        {
            return Err(TileActorError::TileOutOfBounds {
                word,
                path: path.clone(),
            });
        }
        // 9D244F..9D2500 selects TL/TR/BL/BR halves from each encoded row.
        draws.push(TileDraw {
            path: path.clone(),
            source: [frame * tile_px + x, source_y, half, half],
            atlas_size: [width, height],
            destination: [x as i32, y as i32, half as i32, half as i32],
            priority,
        });
    }
    Ok(draws)
}

/// Actor character-sheet layout mode (`9F3AC0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActorSheetMode {
    /// Standard character sheet (`patterns` columns per directional half, 4 rows).
    Ordinary,
    /// Standing-pose sheet (`T.png` / `T.PNG`): column 0 is idle, `1..=patterns` when animated.
    Standing,
    /// Twin-pose sheet (`TX.png` / `TX.PNG`): `0..patterns` idle, `patterns..2*patterns` animated.
    Twin,
    /// Full single-image actor (`$.png` / `$.PNG`): ignores direction and frame.
    Single,
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|part| part == needle)
}

/// Detects the character-sheet mode from a graphic path following GamePro `9F3AC0` precedence.
pub fn detect_actor_sheet_mode(path: &[u8]) -> ActorSheetMode {
    let mut result = ActorSheetMode::Ordinary;
    if contains_bytes(path, b"T.png") || contains_bytes(path, b"T.PNG") {
        result = ActorSheetMode::Standing;
    }
    if contains_bytes(path, b"TX.png") || contains_bytes(path, b"TX.PNG") {
        result = ActorSheetMode::Twin;
    }
    if contains_bytes(path, b"$.png") || contains_bytes(path, b"$.PNG") {
        result = ActorSheetMode::Single;
    }
    result
}

/// Actor sprite selector matching GamePro `9CE970` / `9CA770`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActorSpec<'a> {
    pub graphic: &'a str,
    /// Non-negative values select a tile from the base tileset atlas; `-1` uses `graphic`.
    pub tile_id: i32,
    /// Numpad direction: cardinal `{2, 4, 6, 8}`, diagonal `{1, 3, 7, 9}` when `directions == 8`.
    pub direction: i16,
    /// Animation pattern index in `0..patterns`.
    pub frame: i16,
    /// Moving/animation state consumed by `T.png` / `TX.png` sheet layouts.
    pub animated: bool,
}

/// Resolved actor source rectangle and foot anchor origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorLayout {
    /// Atlas `[x, y, width, height]` in pixels.
    pub source: [u32; 4],
    /// Sprite cell `[width, height]` in pixels.
    pub size: [u32; 2],
    /// Offset from sprite top-left to the actor's foot anchor point.
    pub origin: [i32; 2],
}

/// Resolves `(sheet_columns, sheet_rows, current_1based_cell)` for an actor graphic, matching
/// WOLF 3.72 `sub_9FAD60` (`op=124 0x1000` selectors `18`, `19`, `20`), `sub_9B6490`, and `sub_9B1FE0`.
///
/// Uses the exact same sheet-mode (`Ordinary` / `T.png` / `TX.png` / `$.png`), `directions` (`4|8`),
/// `forced_cell`, and `(row, column)` layout rules as [`resolve_actor_layout_with_forced_cell`].
pub fn resolve_actor_sheet_grid_cell(
    actor: ActorSpec<'_>,
    forced_cell: Option<u32>,
    directions: u8,
    patterns: u8,
) -> (i32, i32, i32) {
    if actor.tile_id >= 0 {
        return (1, 1, actor.tile_id.saturating_add(1));
    }
    let sheet_mode = detect_actor_sheet_mode(actor.graphic.as_bytes());
    if sheet_mode == ActorSheetMode::Single {
        return (1, 1, 1);
    }
    let dirs = if directions == 8 { 8 } else { 4 };
    let pats = u32::from(patterns.max(1));
    let half_columns = match sheet_mode {
        ActorSheetMode::Ordinary => pats,
        ActorSheetMode::Standing => pats + 1,
        ActorSheetMode::Twin => pats * 2,
        ActorSheetMode::Single => unreachable!(),
    };
    let columns = half_columns * if dirs == 8 { 2 } else { 1 };
    let rows = 4_u32;
    let total = columns.saturating_mul(rows);
    if let Some(cell) = forced_cell
        && cell >= 1
        && cell <= total
    {
        return (columns as i32, rows as i32, cell as i32);
    }
    let clamped_frame = actor.frame.clamp(0, (pats as i16).saturating_sub(1)) as u32;
    let diagonal = dirs == 8 && (actor.direction & 1 != 0);
    let row: u32 = match actor.direction {
        2 => 0,
        4 => 1,
        6 => 2,
        8 => 3,
        1 if dirs == 8 => 0,
        3 if dirs == 8 => 1,
        7 if dirs == 8 => 2,
        9 if dirs == 8 => 3,
        1 | 3 => 0,
        7 => 2,
        9 => 3,
        _ => 0,
    };
    let column = match sheet_mode {
        ActorSheetMode::Ordinary => clamped_frame,
        ActorSheetMode::Standing if actor.animated => clamped_frame + 1,
        ActorSheetMode::Standing => 0,
        ActorSheetMode::Twin => clamped_frame + if actor.animated { pats } else { 0 },
        ActorSheetMode::Single => unreachable!(),
    } + if diagonal { half_columns } else { 0 };
    let cell_1based = row
        .saturating_mul(columns)
        .saturating_add(column)
        .saturating_add(1);
    (columns as i32, rows as i32, cell_1based as i32)
}

/// Resolves an actor's atlas source rectangle and foot origin (`9CE970`/`9CA770`/`9F3AC0`).
pub fn resolve_actor_layout(
    actor: ActorSpec<'_>,
    image_size: [u32; 2],
    tile_px: u32,
    directions: u8,
    patterns: u8,
) -> Result<ActorLayout, TileActorError> {
    resolve_actor_layout_with_forced_cell(actor, None, image_size, tile_px, directions, patterns)
}

/// Resolves an actor's atlas source rectangle and foot origin with an optional `290` `0x51`
/// 1-based forced sprite-cell override (`Some(cell)` with `cell >= 1`).
pub fn resolve_actor_layout_with_forced_cell(
    actor: ActorSpec<'_>,
    forced_cell: Option<u32>,
    image_size: [u32; 2],
    tile_px: u32,
    directions: u8,
    patterns: u8,
) -> Result<ActorLayout, TileActorError> {
    let [width, height] = image_size;
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(TileActorError::InvalidActorImageSize);
    }
    if actor.tile_id >= 0 {
        if tile_px == 0 || tile_px > i32::MAX as u32 {
            return Err(TileActorError::InvalidActorTileSize);
        }
        let index = actor.tile_id as u32;
        let x = (index % 8)
            .checked_mul(tile_px)
            .ok_or(TileActorError::SourceOverflow)?;
        let y = (index / 8)
            .checked_mul(tile_px)
            .ok_or(TileActorError::SourceOverflow)?;
        if x.checked_add(tile_px).is_none_or(|right| right > width)
            || y.checked_add(tile_px).is_none_or(|bottom| bottom > height)
        {
            return Err(TileActorError::ActorTileOutOfBounds(actor.tile_id));
        }
        return Ok(ActorLayout {
            source: [x, y, tile_px, tile_px],
            size: [tile_px, tile_px],
            origin: [(tile_px / 2) as i32, tile_px as i32],
        });
    }
    if actor.tile_id != -1 {
        return Err(TileActorError::UnsupportedActorSelector(actor.tile_id));
    }
    if actor.graphic.starts_with('<') {
        return Err(TileActorError::UnsupportedActorPrefix(
            actor.graphic.to_owned(),
        ));
    }
    let sheet_mode = detect_actor_sheet_mode(actor.graphic.as_bytes());
    if sheet_mode == ActorSheetMode::Single {
        return Ok(ActorLayout {
            source: [0, 0, width, height],
            size: [width, height],
            origin: [(width / 2) as i32, height as i32],
        });
    }
    if !matches!(directions, 4 | 8) || patterns == 0 || patterns > i8::MAX as u8 {
        return Err(TileActorError::InvalidActorConfig {
            directions,
            patterns,
        });
    }
    let patterns_u32 = u32::from(patterns);
    let half_columns = match sheet_mode {
        ActorSheetMode::Ordinary => patterns_u32,
        ActorSheetMode::Standing => patterns_u32 + 1,
        ActorSheetMode::Twin => patterns_u32 * 2,
        ActorSheetMode::Single => unreachable!(),
    };
    let columns = half_columns * if directions == 8 { 2 } else { 1 };
    // Native integer division deliberately ignores remainder pixels at sheet edge.
    let cell_w = width / columns;
    let cell_h = height / 4;
    if cell_w == 0 || cell_h == 0 {
        return Err(TileActorError::ActorImageTooSmall);
    }
    if let Some(cell) = forced_cell.filter(|&c| c > 0) {
        let total = columns.saturating_mul(4).max(1);
        let idx = (cell - 1).min(total - 1);
        let column = idx % columns;
        let row = idx / columns;
        return Ok(ActorLayout {
            source: [column * cell_w, row * cell_h, cell_w, cell_h],
            size: [cell_w, cell_h],
            origin: [(cell_w / 2) as i32, cell_h as i32],
        });
    }
    // Native WOLF (`Game.exe` `sub_4B3C90`, #38): never faults when an event/route sets
    // `actor.frame >= patterns` (or `< 0`) on a 3/5-pattern CharaChip; clamp into `0..patterns`.
    let clamped_frame = actor.frame.clamp(0, i16::from(patterns).saturating_sub(1)) as u32;
    let diagonal = directions == 8 && (actor.direction & 1 != 0);
    let row: u32 = match actor.direction {
        2 => 0,
        4 => 1,
        6 => 2,
        8 => 3,
        1 if directions == 8 => 0,
        3 if directions == 8 => 1,
        7 if directions == 8 => 2,
        9 if directions == 8 => 3,
        // Native WOLF (`Game.exe` `sub_4B3C90`): on a 4-direction sprite sheet (`directions == 4`),
        // diagonal actor directions (`1, 3, 7, 9`, e.g. from `cfg[2] == 8` movement or direct
        // `124` direction writes) never fault — native computes C integer `(dir - 2) / 2`
        // (`1|3 -> 0`, `7 -> 2`, `9 -> 3`) against the 4-row sheet without diagonal column shift.
        1 | 3 if directions == 4 => 0,
        7 if directions == 4 => 2,
        9 if directions == 4 => 3,
        other => return Err(TileActorError::UnsupportedActorDirection(other)),
    };
    let column = match sheet_mode {
        ActorSheetMode::Ordinary => clamped_frame,
        ActorSheetMode::Standing if actor.animated => clamped_frame + 1,
        ActorSheetMode::Standing => 0,
        ActorSheetMode::Twin => clamped_frame + if actor.animated { patterns_u32 } else { 0 },
        ActorSheetMode::Single => unreachable!(),
    } + if diagonal { half_columns } else { 0 };
    Ok(ActorLayout {
        source: [column * cell_w, row * cell_h, cell_w, cell_h],
        size: [cell_w, cell_h],
        origin: [(cell_w / 2) as i32, cell_h as i32],
    })
}

/// Complete map-space actor instance for [`emit_actor_quad`] / [`emit_map_scene_quads`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapActorRenderInput {
    pub id: i32,
    pub graphic: String,
    pub tile_id: i32,
    /// Logical half-tile coordinates `[x, y]`.
    pub position_half_tiles: [i32; 2],
    /// Smooth quarter-pixel render position `[qx, qy]`.
    pub render_quarters: [i32; 2],
    pub jump_offset_pixels: i32,
    /// Additional `[dx, dy]` screen-pixel offsets (`290` `0x71` X offset + `0x11` shake).
    pub offset_pixels: [i32; 2],
    pub direction: i16,
    pub frame: i16,
    pub animated: bool,
    /// Optional 1-based fixed sprite cell override (`290` `0x51`).
    pub forced_cell: Option<u32>,
    pub opacity: u8,
    /// Combined character RGB tint (`290` `0x01` flash + `0x21` tone + `0x31` auto-flash).
    pub rgb_tint: [i16; 3],
    pub blend: BlendMode,
    /// Whether the active ScreenMask clips this actor (`290` `0x73`/`0x83`).
    pub masked: bool,
    /// `page.flags & 0x08` / route `38`/`39` pass-through flag (`GamePro.exe` `+0x4f`):
    /// when `through && !above_player`, renders in Bucket 0 behind Bucket 1 actors & priority-1 tiles.
    pub through: bool,
    /// `page.flags & 0x10` / route `40`/`41` above-hero flag (`GamePro.exe` `+0xa3`):
    /// when `true`, renders in Bucket 2 after all Bucket 1 actors & priority-1 tiles, before priority-2 tiles.
    pub above_player: bool,
    /// Sorted `(slot, graphic_path)` CharaChip overlay layers (`290` `0x331`; `<0` behind, `>0` front).
    pub overlay_graphics: Vec<(i32, String)>,
}

/// Resolves a single map actor into an optional [`DrawQuad`] (returns `Ok(None)` when invisible).
#[allow(clippy::too_many_arguments)]
pub fn emit_actor_quad(
    actor: &MapActorRenderInput,
    base_tileset_path: &str,
    tile_px: u32,
    camera: [i32; 2],
    directions: u8,
    patterns: u8,
    sub_order: i32,
    mut dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Result<Option<DrawQuad>, TileActorError> {
    if actor.opacity == 0 || (actor.tile_id < 0 && actor.graphic.is_empty()) {
        return Ok(None);
    }
    let path = if actor.tile_id >= 0 {
        base_tileset_path
    } else {
        actor.graphic.as_str()
    };
    if path.is_empty() {
        return Ok(None);
    }
    let image_size = dimensions(path).map_err(TileActorError::DimensionLookup)?;
    let layout = match resolve_actor_layout_with_forced_cell(
        ActorSpec {
            graphic: &actor.graphic,
            tile_id: actor.tile_id,
            direction: actor.direction,
            frame: actor.frame,
            animated: actor.animated,
        },
        actor.forced_cell,
        image_size,
        tile_px,
        directions,
        patterns,
    ) {
        Ok(layout) => layout,
        Err(TileActorError::ActorTileOutOfBounds(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let tile = tile_px as i32;
    let x = actor.render_quarters[0] / 4 + tile / 2 - camera[0] - layout.origin[0]
        + actor.offset_pixels[0];
    let y = actor.render_quarters[1] / 4 + tile
        - camera[1]
        - layout.origin[1]
        - actor.jump_offset_pixels
        + actor.offset_pixels[1];
    let depth_y = actor.position_half_tiles[1] * tile / 2 + tile - camera[1];
    let layer = if actor.above_player {
        RenderLayer::MapActorAbove { depth_y, sub_order }
    } else if actor.through {
        RenderLayer::MapActorBelow { depth_y, sub_order }
    } else {
        RenderLayer::MapInterleaved { depth_y, sub_order }
    };
    Ok(Some(DrawQuad {
        layer,
        texture: TextureRef::ImagePath(path.to_owned()),
        uv: UvRect::from_pixels(layout.source, image_size),
        geometry: QuadGeometry::Rect {
            x: x as f32,
            y: y as f32,
            width: layout.size[0] as f32,
            height: layout.size[1] as f32,
        },
        rotation: 0.0,
        opacity: actor.opacity,
        rgb_tint: actor.rgb_tint,
        blend: actor.blend,
        masked: actor.masked,
    }))
}

/// Parameters for emitting a visible map viewport and its actors as ordered [`DrawQuad`]s.
pub struct MapViewportInput<'a> {
    pub viewport: [u32; 2],
    pub camera: [i32; 2],
    pub map_size: [u32; 2],
    pub layers: u32,
    pub loop_axes: [bool; 2],
    pub tile_px: u32,
    pub tiles: &'a [i32],
    pub tileset_images: &'a [String],
    pub tileset_flags: &'a [i32],
    /// Number of tileset slots (`16` for WOLF 2.x, `32` for WOLF 3.x).
    pub tileset_slots: usize,
    pub tick: u64,
    pub directions: u8,
    pub patterns: u8,
    pub actors: &'a [MapActorRenderInput],
    /// Optional active map zoom (`290` `0x02`) used to expand visible tile culling bounds
    /// beyond `[0..vw, 0..vh]` when zooming out (`scale_percent < 100.0`) or skip when `<= 0.0`.
    pub scene_zoom: Option<SceneZoom>,
    /// Whether `290[mask]` mode 9 (`0x93`) map tile masking (`dword_14AD7BC`) is enabled.
    pub map_masked: bool,
}

/// Emits all visible map tile quadrants and actors in WOLF's exact painter's order:
/// priority 0 tiles -> interleaved actors & priority 1 tiles (actors precede tiles at equal
/// foot depth per `9D7437..9D7485`) -> priority 2 tiles.
pub fn emit_map_scene_quads(
    input: &MapViewportInput<'_>,
    mut dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Result<Vec<DrawQuad>, TileActorError> {
    if input.tile_px == 0 || input.tile_px > 8192 || !input.tile_px.is_multiple_of(2) {
        return Err(TileActorError::UnsupportedTileSize(input.tile_px));
    }
    let tile = input.tile_px as i32;
    let [vw, vh] = input.viewport;
    let [mw, mh] = input.map_size;
    let mut quads = Vec::new();

    if mw > 0 && mh > 0 && input.layers > 0 && vw > 0 && vh > 0 {
        let (mut left, mut right, mut top, mut bottom) = if let Some(z) = input.scene_zoom {
            let factor = f64::from(z.scale_percent) / 100.0;
            if factor <= 0.0 {
                return Ok(Vec::new());
            }
            let safe_factor = factor.max(0.005);
            let cx = f64::from(z.center[0]);
            let cy = f64::from(z.center[1]);
            let min_sx = (cx - cx / safe_factor).floor() as i64 - i64::from(tile);
            let max_sx = (cx + (f64::from(vw) - cx) / safe_factor).ceil() as i64 + i64::from(tile);
            let min_sy = (cy - cy / safe_factor).floor() as i64 - i64::from(tile);
            let max_sy = (cy + (f64::from(vh) - cy) / safe_factor).ceil() as i64 + i64::from(tile);
            let cam_x = i64::from(input.camera[0]);
            let cam_y = i64::from(input.camera[1]);
            let t64 = i64::from(tile);
            (
                (cam_x + min_sx).div_euclid(t64),
                (cam_x + max_sx - 1).div_euclid(t64),
                (cam_y + min_sy).div_euclid(t64),
                (cam_y + max_sy - 1).div_euclid(t64),
            )
        } else {
            (
                i64::from(input.camera[0].div_euclid(tile)),
                i64::from((input.camera[0] + vw as i32 - 1).div_euclid(tile)),
                i64::from(input.camera[1].div_euclid(tile)),
                i64::from((input.camera[1] + vh as i32 - 1).div_euclid(tile)),
            )
        };
        let max_span_x = ((vw / input.tile_px) as i64 + 8).max(160);
        let max_span_y = ((vh / input.tile_px) as i64 + 8).max(160);
        if !input.loop_axes[0] {
            left = left.max(0);
            right = right.min(i64::from(mw) - 1);
        }
        if right - left > max_span_x {
            let mid = (left + right) / 2;
            left = mid - max_span_x / 2;
            right = left + max_span_x;
            if !input.loop_axes[0] {
                left = left.max(0);
                right = right.min(i64::from(mw) - 1);
            }
        }
        if !input.loop_axes[1] {
            top = top.max(0);
            bottom = bottom.min(i64::from(mh) - 1);
        }
        if bottom - top > max_span_y {
            let mid = (top + bottom) / 2;
            top = mid - max_span_y / 2;
            bottom = top + max_span_y;
            if !input.loop_axes[1] {
                top = top.max(0);
                bottom = bottom.min(i64::from(mh) - 1);
            }
        }

        let mut tile_seq = 0_i32;
        for screen_x in (left as i32)..=(right as i32) {
            for screen_y in (top as i32)..=(bottom as i32) {
                if (!input.loop_axes[0] && !(0..mw as i32).contains(&screen_x))
                    || (!input.loop_axes[1] && !(0..mh as i32).contains(&screen_y))
                {
                    continue;
                }
                let x = screen_x.rem_euclid(mw as i32) as u32;
                let y = screen_y.rem_euclid(mh as i32) as u32;
                let px = screen_x * tile - input.camera[0];
                let py = screen_y * tile - input.camera[1];
                let mut cell_priority = 0_u8;
                for layer in 0..input.layers {
                    let index = ((layer * mw + x) * mh + y) as usize;
                    let word = *input
                        .tiles
                        .get(index)
                        .ok_or(TileActorError::MapTileIndexOutOfBounds(index))?;
                    let draws = match resolve_tile_word_with_slots(
                        word,
                        input.tileset_images,
                        input.tileset_flags,
                        input.tileset_slots,
                        input.tile_px,
                        input.tick,
                        &mut dimensions,
                    ) {
                        Ok(draws) => draws,
                        // Native WOLF / DxLib `DrawRectGraph` clips source rects beyond a trimmed
                        // tileset PNG's height to transparent rather than aborting map rendering.
                        Err(TileActorError::TileOutOfBounds { .. }) => continue,
                        Err(err) => return Err(err),
                    };
                    for mut draw in draws {
                        cell_priority = cell_priority.max(draw.priority);
                        draw.priority = cell_priority;
                        // Positive sub_order (> 0) ensures actors (negative/zero or lower sub_order)
                        // precede priority-1 tile markers at equal foot depth (9D7437..9D7485).
                        tile_seq = tile_seq.saturating_add(1);
                        let mut quad = draw.to_draw_quad(
                            [px as f32, py as f32],
                            py + tile,
                            1_000_000_i32.saturating_add(tile_seq),
                        );
                        quad.masked = input.map_masked;
                        quads.push(quad);
                    }
                }
            }
        }
    }

    let base_tileset = input
        .tileset_images
        .first()
        .map(String::as_str)
        .unwrap_or("");
    // Native `GamePro.exe` `0x4c07d0..0x4c12c3` 3-bucket actor ordering:
    // - Bucket 0 (`through && !above_player`): behind Bucket 1 & Priority-1 tiles
    // - Bucket 1 (`!through && !above_player`): interleaved with Priority-1 tiles
    // - Bucket 2 (`above_player`): above Bucket 1 & Priority-1 tiles, below Priority-2 tiles
    // Within equal bucket and foot Y, `push_back` insertion order (`0x4d22c0`) places:
    // Map Events (ascending id) -> Followers (-7..=-3, furthest first) -> Player (-2) LAST.
    let mut sorted_actors: Vec<&MapActorRenderInput> = input.actors.iter().collect();
    sorted_actors.sort_by_key(|a| {
        let bucket = if a.above_player {
            2_u8
        } else if a.through {
            0_u8
        } else {
            1_u8
        };
        let tie = if a.id == -2 {
            (2_u8, 0_i32)
        } else if (-7..=-3).contains(&a.id) {
            (1_u8, a.id)
        } else {
            (0_u8, a.id)
        };
        (bucket, a.position_half_tiles[1], tie)
    });
    let wrap_actor_for_loop = |actor: &MapActorRenderInput| -> MapActorRenderInput {
        let mut out = actor.clone();
        let map_w_px = (mw as i32).saturating_mul(tile);
        let map_h_px = (mh as i32).saturating_mul(tile);
        if input.loop_axes[0] && map_w_px > 0 {
            let base = (vw as i32 / 2).saturating_sub(map_w_px / 2);
            let rel = out.render_quarters[0] / 4 + tile / 2 - input.camera[0];
            let wrapped = (rel - base).rem_euclid(map_w_px) + base;
            let shift_px = wrapped - rel;
            if shift_px != 0 {
                out.render_quarters[0] = out.render_quarters[0].saturating_add(shift_px * 4);
            }
        }
        if input.loop_axes[1] && map_h_px > 0 {
            let base = (vh as i32 / 2).saturating_sub(map_h_px / 2);
            let rel = out.render_quarters[1] / 4 + tile - input.camera[1];
            let wrapped = (rel - base).rem_euclid(map_h_px) + base;
            let shift_px = wrapped - rel;
            if shift_px != 0 {
                out.render_quarters[1] = out.render_quarters[1].saturating_add(shift_px * 4);
                let shift_half = (shift_px * 2) / tile.max(1);
                out.position_half_tiles[1] = out.position_half_tiles[1].saturating_add(shift_half);
            }
        }
        out
    };
    let mut actor_seq = 0_i32;
    for raw_actor in sorted_actors {
        let wrapped_actor = if input.loop_axes[0] || input.loop_axes[1] {
            Some(wrap_actor_for_loop(raw_actor))
        } else {
            None
        };
        let actor = wrapped_actor.as_ref().unwrap_or(raw_actor);
        let bush = actor.jump_offset_pixels <= 0
            && tile_cell_is_bush(
                input,
                raw_actor.position_half_tiles[0],
                raw_actor.position_half_tiles[1],
            );
        let mut overlays: Vec<(i32, &str)> = actor
            .overlay_graphics
            .iter()
            .filter(|(_, p)| !p.is_empty())
            .map(|(slot, p)| (*slot, p.as_str()))
            .collect();
        overlays.sort_by_key(|(slot, _)| *slot);

        // Behind overlays (`slot < 0`) draw immediately before the base actor quad.
        for &(slot, path) in overlays.iter().filter(|(s, _)| *s < 0) {
            let _ = slot;
            let overlay_actor = MapActorRenderInput {
                graphic: path.to_owned(),
                tile_id: -1,
                overlay_graphics: Vec::new(),
                ..actor.clone()
            };
            if let Some(quad) = emit_actor_quad(
                &overlay_actor,
                base_tileset,
                input.tile_px,
                input.camera,
                input.directions,
                input.patterns,
                actor_seq,
                &mut dimensions,
            )? {
                push_actor_quad_with_bush(&mut quads, quad, bush);
                actor_seq = actor_seq.saturating_add(1);
            }
        }

        if let Some(quad) = emit_actor_quad(
            actor,
            base_tileset,
            input.tile_px,
            input.camera,
            input.directions,
            input.patterns,
            actor_seq,
            &mut dimensions,
        )? {
            push_actor_quad_with_bush(&mut quads, quad, bush);
            actor_seq = actor_seq.saturating_add(1);
        }

        // Front overlays (`slot > 0`) draw immediately after the base actor quad.
        for &(slot, path) in overlays.iter().filter(|(s, _)| *s > 0) {
            let _ = slot;
            let overlay_actor = MapActorRenderInput {
                graphic: path.to_owned(),
                tile_id: -1,
                overlay_graphics: Vec::new(),
                ..actor.clone()
            };
            if let Some(quad) = emit_actor_quad(
                &overlay_actor,
                base_tileset,
                input.tile_px,
                input.camera,
                input.directions,
                input.patterns,
                actor_seq,
                &mut dimensions,
            )? {
                push_actor_quad_with_bush(&mut quads, quad, bush);
                actor_seq = actor_seq.saturating_add(1);
            }
        }
    }

    quads.sort_by_key(|q| q.layer);
    Ok(quads)
}

/// Returns `true` if any visible tile layer at actor foot coordinate `(x2, y2)` carries
/// WOLF's `0x40` (`足元半透明` / lower-half bush transparency) tileset flag.
fn tile_cell_is_bush(input: &MapViewportInput<'_>, x2: i32, y2: i32) -> bool {
    let [mw, mh] = input.map_size;
    if mw == 0 || mh == 0 || input.layers == 0 {
        return false;
    }
    let raw_tx = x2.div_euclid(2);
    let raw_ty = y2.div_euclid(2);
    let tx = if input.loop_axes[0] {
        raw_tx.rem_euclid(mw as i32) as u32
    } else if (0..mw as i32).contains(&raw_tx) {
        raw_tx as u32
    } else {
        return false;
    };
    let ty = if input.loop_axes[1] {
        raw_ty.rem_euclid(mh as i32) as u32
    } else if (0..mh as i32).contains(&raw_ty) {
        raw_ty as u32
    } else {
        return false;
    };
    for layer in 0..input.layers {
        let index = ((layer * mw + tx) * mh + ty) as usize;
        let Some(&word) = input.tiles.get(index) else {
            continue;
        };
        if word < 0 || (100_000..200_000).contains(&word) {
            continue;
        }
        let flag_index = if word >= 100_000 {
            let group = word as usize / 100_000;
            if !(2..=input.tileset_slots).contains(&group) {
                continue;
            }
            group - 1
        } else {
            word as usize + input.tileset_slots
        };
        if (input.tileset_flags.get(flag_index).copied().unwrap_or(0) & 0x40) != 0 {
            return true;
        }
    }
    false
}

/// Emits `quad`, splitting it vertically into full-opacity upper half and half-opacity lower half
/// when the actor is standing on a `0x40` (`足元半透明` / bush) tile.
fn push_actor_quad_with_bush(quads: &mut Vec<DrawQuad>, quad: DrawQuad, bush: bool) {
    if !bush {
        quads.push(quad);
        return;
    }
    let QuadGeometry::Rect {
        x,
        y,
        width,
        height,
    } = quad.geometry
    else {
        quads.push(quad);
        return;
    };
    if height < 2.0 {
        quads.push(quad);
        return;
    }
    let half_h = height * 0.5;
    let v_mid = (quad.uv.v_min + quad.uv.v_max) * 0.5;
    let mut top = quad.clone();
    top.uv.v_max = v_mid;
    top.geometry = QuadGeometry::Rect {
        x,
        y,
        width,
        height: half_h,
    };
    let mut bottom = quad;
    bottom.uv.v_min = v_mid;
    bottom.geometry = QuadGeometry::Rect {
        x,
        y: y + half_h,
        width,
        height: height - half_h,
    };
    bottom.opacity /= 2;
    quads.push(top);
    quads.push(bottom);
}

#[cfg(test)]
mod tests;
