//! IDA-verified WOLF map tile & actor geometry resolvers emitting pure [`DrawQuad`]s.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_tile_render.rs` `9D0B20`/`9D1132`/`9D14C4`/`9D244F`,
//! `native_actor_render.rs` `9CE970`/`9CA770`/`9F3AC0`, `native_scene_render.rs` `9D7360`).
//! Never copies or blits pixels on the CPU; every resolved tile/actor emits GPU-ready draw quads.

mod actor;
mod viewport;

pub use actor::{
    ActorLayout, ActorSheetMode, ActorSpec, MapActorRenderInput, detect_actor_sheet_mode,
    emit_actor_quad, resolve_actor_layout, resolve_actor_layout_with_forced_cell,
    resolve_actor_sheet_grid_cell,
};
pub use viewport::{MapViewportInput, emit_map_scene_quads, emit_map_scene_quads_with_missing};

use crate::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, TextureRef, UvRect};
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
    #[error(
        "actor image `{path}` ({width}x{height}) is smaller than its configured atlas ({columns}x{rows})"
    )]
    ActorImageTooSmall {
        path: String,
        width: u32,
        height: u32,
        columns: u32,
        rows: u32,
    },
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

#[cfg(test)]
mod tests;
