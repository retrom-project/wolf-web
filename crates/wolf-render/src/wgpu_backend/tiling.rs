//! Virtual texture tiling for oversized strips/atlases exceeding `max_texture_dimension_2d`.

use wolf_core::render_scene::UvRect;

/// Pixel-space sub-rectangle of one GPU texture tile backing a logical texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureTileRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Computes the grid of GPU texture tiles needed to store a `width × height` image under a
/// `max_dim` (`device.limits().max_texture_dimension_2d`) per-axis texture limit.
///
/// Images within `max_dim × max_dim` produce a single tile `[0, 0, width, height]` with zero
/// tiling overhead. Oversized strips (e.g., `320×14640` tilesets or `12800×960` spritesheets)
/// split into non-overlapping tiles covering the full logical image at 1:1 texel fidelity.
pub fn compute_texture_tiles(width: u32, height: u32, max_dim: u32) -> Vec<TextureTileRect> {
    let w = width.max(1);
    let h = height.max(1);
    let limit = max_dim.max(1);
    let cols = w.div_ceil(limit);
    let rows = h.div_ceil(limit);
    let mut tiles = Vec::with_capacity((cols as usize).saturating_mul(rows as usize));
    for ty in 0..rows {
        let y = ty * limit;
        let th = (h - y).min(limit);
        for tx in 0..cols {
            let x = tx * limit;
            let tw = (w - x).min(limit);
            tiles.push(TextureTileRect {
                x,
                y,
                width: tw,
                height: th,
            });
        }
    }
    tiles
}

pub(super) fn extract_tile_rgba(rgba: &[u8], full_w: u32, tile: TextureTileRect) -> Vec<u8> {
    let tw = tile.width as usize;
    let th = tile.height as usize;
    let mut out = vec![0u8; tw.saturating_mul(th).saturating_mul(4)];
    let src_stride = (full_w as usize).saturating_mul(4);
    let row_bytes = tw.saturating_mul(4);
    let x_off = (tile.x as usize).saturating_mul(4);
    for row in 0..th {
        let src_start = (tile.y as usize + row)
            .saturating_mul(src_stride)
            .saturating_add(x_off);
        let src_end = src_start.saturating_add(row_bytes);
        if src_end <= rgba.len() {
            let dst_start = row * row_bytes;
            out[dst_start..dst_start + row_bytes].copy_from_slice(&rgba[src_start..src_end]);
        }
    }
    out
}

fn clip_axis_to_tile(
    p0: f64,
    p1: f64,
    tile_start: f64,
    tile_end: f64,
    logical_dim: f64,
) -> Option<(f64, f64, f32, f32)> {
    let tile_span = tile_end - tile_start;
    if tile_span <= 0.0 {
        return None;
    }
    let delta = p1 - p0;
    if delta.abs() <= 1e-9 {
        // Point-sample UV: match the single tile owning `p0` clamped to `[0, logical_dim]`.
        let clamped = p0.clamp(0.0, logical_dim);
        let is_last = tile_end >= logical_dim;
        if clamped >= tile_start && (clamped < tile_end || (is_last && clamped <= tile_end)) {
            let u = ((p0 - tile_start) / tile_span) as f32;
            return Some((0.0, 1.0, u, u));
        }
        return None;
    }
    // Extend outer edges on boundary tiles so out-of-range UVs preserve ClampToEdge semantics
    // without clipping destination quad geometry.
    let p_min = p0.min(p1);
    let p_max = p0.max(p1);
    let edge_min = if tile_start <= 0.0 {
        p_min.min(0.0)
    } else {
        tile_start
    };
    let edge_max = if tile_end >= logical_dim {
        p_max.max(logical_dim)
    } else {
        tile_end
    };
    let lo = p_min.max(edge_min);
    let hi = p_max.min(edge_max);
    if hi <= lo + 1e-6 {
        return None;
    }
    if delta > 0.0 {
        let s0 = ((lo - p0) / delta).clamp(0.0, 1.0);
        let s1 = ((hi - p0) / delta).clamp(0.0, 1.0);
        let u0 = ((lo - tile_start) / tile_span) as f32;
        let u1 = ((hi - tile_start) / tile_span) as f32;
        Some((s0, s1, u0, u1))
    } else {
        let span = -delta;
        let s0 = ((p0 - hi) / span).clamp(0.0, 1.0);
        let s1 = ((p0 - lo) / span).clamp(0.0, 1.0);
        let u0 = ((hi - tile_start) / tile_span) as f32;
        let u1 = ((lo - tile_start) / tile_span) as f32;
        Some((s0, s1, u0, u1))
    }
}

fn bilerp_quad(corners: [[f32; 2]; 4], s: f64, t: f64) -> [f32; 2] {
    let top_x =
        f64::from(corners[0][0]) + (f64::from(corners[1][0]) - f64::from(corners[0][0])) * s;
    let top_y =
        f64::from(corners[0][1]) + (f64::from(corners[1][1]) - f64::from(corners[0][1])) * s;
    let bot_x =
        f64::from(corners[3][0]) + (f64::from(corners[2][0]) - f64::from(corners[3][0])) * s;
    let bot_y =
        f64::from(corners[3][1]) + (f64::from(corners[2][1]) - f64::from(corners[3][1])) * s;
    [
        (top_x + (bot_x - top_x) * t) as f32,
        (top_y + (bot_y - top_y) * t) as f32,
    ]
}

/// Splits a quad (`corners = [TL, TR, BR, BL]`, `uv` in logical normalized space) across all
/// intersecting GPU tiles of a virtual tiled texture, remapping each piece to tile-local UVs
/// and bilinearly interpolated destination corners.
pub fn split_quad_across_tiles(
    corners: [[f32; 2]; 4],
    uv: UvRect,
    logical_dims: [u32; 2],
    tiles: &[TextureTileRect],
) -> Vec<(usize, [[f32; 2]; 4], UvRect)> {
    if tiles.len() <= 1 {
        return vec![(0, corners, uv)];
    }
    let lw = f64::from(logical_dims[0].max(1));
    let lh = f64::from(logical_dims[1].max(1));
    let pu0 = f64::from(uv.u_min) * lw;
    let pu1 = f64::from(uv.u_max) * lw;
    let pv0 = f64::from(uv.v_min) * lh;
    let pv1 = f64::from(uv.v_max) * lh;

    let mut out = Vec::new();
    for (tile_idx, tile) in tiles.iter().enumerate() {
        let tx0 = f64::from(tile.x);
        let tx1 = f64::from(tile.x + tile.width);
        let ty0 = f64::from(tile.y);
        let ty1 = f64::from(tile.y + tile.height);
        let Some((s0, s1, lu0, lu1)) = clip_axis_to_tile(pu0, pu1, tx0, tx1, lw) else {
            continue;
        };
        let Some((t0, t1, lv0, lv1)) = clip_axis_to_tile(pv0, pv1, ty0, ty1, lh) else {
            continue;
        };
        let sub_corners = [
            bilerp_quad(corners, s0, t0),
            bilerp_quad(corners, s1, t0),
            bilerp_quad(corners, s1, t1),
            bilerp_quad(corners, s0, t1),
        ];
        out.push((
            tile_idx,
            sub_corners,
            UvRect {
                u_min: lu0,
                v_min: lv0,
                u_max: lu1,
                v_max: lv1,
            },
        ));
    }
    out
}
