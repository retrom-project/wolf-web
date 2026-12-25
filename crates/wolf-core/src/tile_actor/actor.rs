//! Actor sprite-sheet layout resolution and map-space actor [`DrawQuad`] emission.

use super::TileActorError;
use crate::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, TextureRef, UvRect};
use serde::{Deserialize, Serialize};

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
    let row: u32 = match (actor.direction, dirs) {
        (4, _) | (3, 8) => 1,
        (6 | 7, _) => 2,
        (8 | 9, _) => 3,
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
        return Err(TileActorError::ActorImageTooSmall {
            path: actor.graphic.to_owned(),
            width,
            height,
            columns,
            rows: 4,
        });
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
    // Native WOLF (`Game.exe` `sub_4B3C90`): on a 4-direction sprite sheet (`directions == 4`),
    // diagonal actor directions (`1, 3, 7, 9`, e.g. from `cfg[2] == 8` movement or direct
    // `124` direction writes) never fault — native computes C integer `(dir - 2) / 2`
    // (`1|3 -> 0`, `7 -> 2`, `9 -> 3`) against the 4-row sheet without diagonal column shift.
    let row: u32 = match (actor.direction, directions) {
        (1 | 2, _) | (3, 4) => 0,
        (4, _) | (3, 8) => 1,
        (6 | 7, _) => 2,
        (8 | 9, _) => 3,
        (other, _) => return Err(TileActorError::UnsupportedActorDirection(other)),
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

/// Complete map-space actor instance for [`emit_actor_quad`] / [`super::emit_map_scene_quads`].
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
    let Ok(image_size) = dimensions(path) else {
        // Native WOLF (`LoadGraph` -> -1 -> `DrawRectGraph` no-op): an actor or overlay
        // referencing a missing image file (e.g. author-baked mojibake filename on a map event)
        // draws nothing instead of aborting map rendering.
        return Ok(None);
    };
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
        // Native WOLF (`DrawRectGraph`): out-of-bounds tile IDs or integer-truncated
        // 0-pixel cells (e.g., 8x4 invisible blocker CharaChips on a 10-column sheet)
        // draw nothing without faulting.
        Err(
            TileActorError::ActorTileOutOfBounds(_) | TileActorError::ActorImageTooSmall { .. },
        ) => return Ok(None),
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
