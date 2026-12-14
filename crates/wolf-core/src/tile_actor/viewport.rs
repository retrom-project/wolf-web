//! Visible map viewport culling, tile quadrant emission, 3-bucket actor ordering, and bush split.

use super::actor::{MapActorRenderInput, emit_actor_quad};
use super::{TileActorError, resolve_tile_word_with_slots};
use crate::render_scene::{DrawQuad, QuadGeometry, SceneZoom};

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

#[derive(Debug, Clone, Copy)]
enum TileCullResult {
    /// Zoom scale `<= 0.0`: entire map scene is invisible (skip actors too).
    SkipEntireScene,
    /// Map/viewport has no tiles to iterate, but actors may still be processed.
    NoTiles,
    /// Visible tile bounds `(left, right, top, bottom)` inclusive.
    Bounds {
        left: i32,
        right: i32,
        top: i32,
        bottom: i32,
    },
}

fn clamp_axis_bounds(
    mut min_tile: i64,
    mut max_tile: i64,
    map_dim: u32,
    loop_axis: bool,
    max_span: i64,
) -> (i32, i32) {
    if !loop_axis {
        min_tile = min_tile.max(0);
        max_tile = max_tile.min(i64::from(map_dim) - 1);
    }
    if max_tile - min_tile > max_span {
        let mid = (min_tile + max_tile) / 2;
        min_tile = mid - max_span / 2;
        max_tile = min_tile + max_span;
        if !loop_axis {
            min_tile = min_tile.max(0);
            max_tile = max_tile.min(i64::from(map_dim) - 1);
        }
    }
    (min_tile as i32, max_tile as i32)
}

fn compute_visible_tile_bounds(input: &MapViewportInput<'_>, tile: i32) -> TileCullResult {
    let [vw, vh] = input.viewport;
    let [mw, mh] = input.map_size;
    if mw == 0 || mh == 0 || input.layers == 0 || vw == 0 || vh == 0 {
        return TileCullResult::NoTiles;
    }
    let (raw_left, raw_right, raw_top, raw_bottom) = if let Some(z) = input.scene_zoom {
        let factor = f64::from(z.scale_percent) / 100.0;
        if factor <= 0.0 {
            return TileCullResult::SkipEntireScene;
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
    let (left, right) = clamp_axis_bounds(raw_left, raw_right, mw, input.loop_axes[0], max_span_x);
    let (top, bottom) = clamp_axis_bounds(raw_top, raw_bottom, mh, input.loop_axes[1], max_span_y);
    TileCullResult::Bounds {
        left,
        right,
        top,
        bottom,
    }
}

fn emit_visible_tile_quads(
    input: &MapViewportInput<'_>,
    bounds: [i32; 4],
    tile: i32,
    dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    quads: &mut Vec<DrawQuad>,
) -> Result<(), TileActorError> {
    let [mw, mh] = input.map_size;
    let [left, right, top, bottom] = bounds;
    let mut tile_seq = 0_i32;
    for screen_x in left..=right {
        for screen_y in top..=bottom {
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
                    &mut *dimensions,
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
    Ok(())
}

fn wrap_actor_for_loop(
    input: &MapViewportInput<'_>,
    actor: &MapActorRenderInput,
    tile: i32,
) -> MapActorRenderInput {
    let [vw, vh] = input.viewport;
    let [mw, mh] = input.map_size;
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
}

fn emit_overlay_slice(
    overlays: &[(i32, &str)],
    actor: &MapActorRenderInput,
    input: &MapViewportInput<'_>,
    base_tileset: &str,
    bush: bool,
    actor_seq: &mut i32,
    dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    quads: &mut Vec<DrawQuad>,
) -> Result<(), TileActorError> {
    for &(_slot, path) in overlays {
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
            *actor_seq,
            &mut *dimensions,
        )? {
            push_actor_quad_with_bush(quads, quad, bush);
            *actor_seq = actor_seq.saturating_add(1);
        }
    }
    Ok(())
}

fn emit_sorted_actor_quads(
    input: &MapViewportInput<'_>,
    tile: i32,
    dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
    quads: &mut Vec<DrawQuad>,
) -> Result<(), TileActorError> {
    let base_tileset = input.tileset_images.first().map_or("", String::as_str);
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

    let mut actor_seq = 0_i32;
    for raw_actor in sorted_actors {
        let wrapped_actor = if input.loop_axes[0] || input.loop_axes[1] {
            Some(wrap_actor_for_loop(input, raw_actor, tile))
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
        let split_idx = overlays.partition_point(|(slot, _)| *slot < 0);
        let behind_overlays = &overlays[..split_idx];
        let front_start = split_idx + overlays[split_idx..].partition_point(|(slot, _)| *slot == 0);
        let front_overlays = &overlays[front_start..];

        // Behind overlays (`slot < 0`) draw immediately before the base actor quad.
        emit_overlay_slice(
            behind_overlays,
            actor,
            input,
            base_tileset,
            bush,
            &mut actor_seq,
            dimensions,
            quads,
        )?;

        if let Some(quad) = emit_actor_quad(
            actor,
            base_tileset,
            input.tile_px,
            input.camera,
            input.directions,
            input.patterns,
            actor_seq,
            &mut *dimensions,
        )? {
            push_actor_quad_with_bush(quads, quad, bush);
            actor_seq = actor_seq.saturating_add(1);
        }

        // Front overlays (`slot > 0`) draw immediately after the base actor quad.
        emit_overlay_slice(
            front_overlays,
            actor,
            input,
            base_tileset,
            bush,
            &mut actor_seq,
            dimensions,
            quads,
        )?;
    }
    Ok(())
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
    let mut quads = Vec::new();

    match compute_visible_tile_bounds(input, tile) {
        TileCullResult::SkipEntireScene => return Ok(Vec::new()),
        TileCullResult::NoTiles => {}
        TileCullResult::Bounds {
            left,
            right,
            top,
            bottom,
        } => {
            emit_visible_tile_quads(
                input,
                [left, right, top, bottom],
                tile,
                &mut dimensions,
                &mut quads,
            )?;
        }
    }

    emit_sorted_actor_quads(input, tile, &mut dimensions, &mut quads)?;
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
