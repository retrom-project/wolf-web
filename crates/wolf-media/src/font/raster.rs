//! Glyph run compositing, synthetic bold dilation, and WOLF circular outline rasterization.

use crate::MediaError;
use crate::image::{RgbaImage, validate_dimensions};

use super::cache::CachedGlyph;
use super::{
    DEFAULT_FONT_WEIGHT, MAX_FONT_WEIGHT, MAX_OUTLINE_WIDTH, MIN_FONT_WEIGHT, RasterizedText,
    TextStyle,
};

pub(super) struct PlacedGlyph {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) glyph: CachedGlyph,
}

pub(super) fn compose_placed_glyphs(
    placed: &[PlacedGlyph],
    advance: f32,
    ascent: f32,
    logical_h: i32,
    style: TextStyle,
) -> Result<RasterizedText, MediaError> {
    let mut min_x = 0i32;
    let mut min_y = 0i32;
    let mut max_x = advance.ceil().max(1.0) as i32;
    let mut max_y = logical_h;

    for p in placed {
        if p.glyph.width > 0 && p.glyph.height > 0 {
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x.saturating_add(p.glyph.width as i32));
            max_y = max_y.max(p.y.saturating_add(p.glyph.height as i32));
        }
    }

    let effective_weight = if style.font_weight == 0 {
        DEFAULT_FONT_WEIGHT
    } else {
        style.font_weight.clamp(MIN_FONT_WEIGHT, MAX_FONT_WEIGHT)
    };
    let (bold_rx, bold_ry) = font_weight_dilation_px(effective_weight, style.size_px);
    if bold_rx > 0.0 {
        max_x = max_x.saturating_add(bold_rx.ceil() as i32);
    }
    if bold_ry > 0.0 {
        max_y = max_y.saturating_add(bold_ry.ceil() as i32);
    }

    let pad = i32::from(style.edge_width);
    min_x = min_x.saturating_sub(pad);
    min_y = min_y.saturating_sub(pad);
    max_x = max_x.saturating_add(pad);
    max_y = max_y.saturating_add(pad);

    let width =
        u32::try_from((max_x - min_x).max(1)).map_err(|_| MediaError::InvalidDimensions {
            width: 0,
            height: 0,
        })?;
    let height =
        u32::try_from((max_y - min_y).max(1)).map_err(|_| MediaError::InvalidDimensions {
            width: 0,
            height: 0,
        })?;
    validate_dimensions(width, height)?;

    let mut alpha_plane = vec![0u8; width as usize * height as usize];
    blit_placed_glyphs(
        &mut alpha_plane,
        width,
        height,
        min_x,
        min_y,
        placed,
        style.antialias,
    );

    if bold_rx > 0.0 || bold_ry > 0.0 {
        dilate_alpha_plane_bold(
            &mut alpha_plane,
            width,
            height,
            bold_rx,
            bold_ry,
            style.antialias,
        );
    }

    let pixels = compose_alpha_with_outline(
        &alpha_plane,
        width,
        height,
        style.color,
        style.edge_width,
        style.edge_color,
    )?;
    let image = RgbaImage::new(width, height, pixels)?;

    Ok(RasterizedText {
        image,
        advance,
        line_height: style.size_px,
        ascent,
        offset_x: min_x,
        offset_y: min_y,
    })
}

fn blit_placed_glyphs(
    alpha_plane: &mut [u8],
    width: u32,
    height: u32,
    min_x: i32,
    min_y: i32,
    placed: &[PlacedGlyph],
    antialias: bool,
) {
    for p in placed {
        if p.glyph.width == 0 || p.glyph.height == 0 {
            continue;
        }
        let dst_x0 = p.x - min_x;
        let dst_y0 = p.y - min_y;
        let gw = p.glyph.width as usize;
        let gh = p.glyph.height as usize;
        for sy in 0..gh {
            let dy = dst_y0 + sy as i32;
            if dy < 0 || dy >= height as i32 {
                continue;
            }
            let src_row = &p.glyph.coverage[sy * gw..(sy + 1) * gw];
            let dst_row = &mut alpha_plane[dy as usize * width as usize..];
            for (sx, &raw_a) in src_row.iter().enumerate() {
                let src_a = if antialias {
                    raw_a
                } else if raw_a >= 128 {
                    255
                } else {
                    0
                };
                if src_a == 0 {
                    continue;
                }
                let dx = dst_x0 + sx as i32;
                if dx < 0 || dx >= width as i32 {
                    continue;
                }
                let cell = &mut dst_row[dx as usize];
                // Straight-alpha coverage union (handles overlapping italic/kerned strokes).
                let inv = 255 - u32::from(src_a);
                let blended = u32::from(src_a) + (u32::from(*cell) * inv + 127) / 255;
                *cell = blended.min(255) as u8;
            }
        }
    }
}

/// Apply WOLF's bounded circular outline (`edge_width` `0..=9`) over an existing RGBA coverage image.
///
/// Matches the exact circular disk dilation and straight-alpha compositing math of `native_text_win.rs`.
pub fn apply_circular_outline(
    source: &RgbaImage,
    color: [u8; 3],
    edge_width: u8,
    edge_color: [u8; 3],
) -> Result<RgbaImage, MediaError> {
    source.validate()?;
    if edge_width > MAX_OUTLINE_WIDTH {
        return Err(MediaError::InvalidOutlineWidth(edge_width));
    }
    let alpha_plane: Vec<u8> = source
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3])
        .collect();
    let pixels = compose_alpha_with_outline(
        &alpha_plane,
        source.width,
        source.height,
        color,
        edge_width,
        edge_color,
    )?;
    RgbaImage::new(source.width, source.height, pixels)
}

fn font_weight_dilation_px(weight: u8, size_px: u32) -> (f32, f32) {
    if weight <= DEFAULT_FONT_WEIGHT {
        return (0.0, 0.0);
    }
    let steps = f32::from(weight.min(MAX_FONT_WEIGHT) - DEFAULT_FONT_WEIGHT);
    let size_scale = (size_px as f32 / 20.0).clamp(1.0, 3.0);
    let rx = (steps * 0.5 * size_scale).min(6.0);
    let ry = if steps >= 3.0 {
        ((steps - 2.0) * 0.35 * size_scale).min(3.0)
    } else {
        0.0
    };
    (rx, ry)
}

fn dilate_alpha_plane_bold(
    alpha_plane: &mut Vec<u8>,
    width: u32,
    height: u32,
    bold_rx: f32,
    bold_ry: f32,
    antialias: bool,
) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }
    if bold_rx > 0.0 {
        let whole_x = bold_rx.floor() as usize;
        let frac_x = bold_rx - whole_x as f32;
        let mut tmp = vec![0u8; w * h];
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let mut acc = alpha_plane[row + x];
                let max_d = whole_x.min(x);
                for d in 1..=max_d {
                    acc = acc.max(alpha_plane[row + x - d]);
                }
                if frac_x > 1e-4 && x > whole_x {
                    let partial = (f32::from(alpha_plane[row + x - whole_x - 1]) * frac_x)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    acc = acc.max(partial);
                }
                tmp[row + x] = acc;
            }
        }
        *alpha_plane = tmp;
    }
    if bold_ry > 0.0 {
        let whole_y = bold_ry.floor() as usize;
        let frac_y = bold_ry - whole_y as f32;
        let mut tmp = vec![0u8; w * h];
        for y in 0..h {
            let max_d = whole_y.min(y);
            for x in 0..w {
                let mut acc = alpha_plane[y * w + x];
                for d in 1..=max_d {
                    acc = acc.max(alpha_plane[(y - d) * w + x]);
                }
                if frac_y > 1e-4 && y > whole_y {
                    let partial = (f32::from(alpha_plane[(y - whole_y - 1) * w + x]) * frac_y)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    acc = acc.max(partial);
                }
                tmp[y * w + x] = acc;
            }
        }
        *alpha_plane = tmp;
    }
    if !antialias {
        for a in alpha_plane.iter_mut() {
            *a = if *a >= 128 { 255 } else { 0 };
        }
    }
}

fn compose_alpha_with_outline(
    alpha_plane: &[u8],
    width: u32,
    height: u32,
    color: [u8; 3],
    edge_width: u8,
    edge_color: [u8; 3],
) -> Result<Vec<u8>, MediaError> {
    if edge_width > MAX_OUTLINE_WIDTH {
        return Err(MediaError::InvalidOutlineWidth(edge_width));
    }
    let w = width as usize;
    let h = height as usize;
    let mut pixels = vec![0u8; w * h * 4];

    if edge_width == 0 {
        for (idx, &a) in alpha_plane.iter().enumerate() {
            if a == 0 {
                continue;
            }
            let base = idx * 4;
            pixels[base] = color[0];
            pixels[base + 1] = color[1];
            pixels[base + 2] = color[2];
            pixels[base + 3] = a;
        }
        return Ok(pixels);
    }

    let radius = i32::from(edge_width);
    let r_sq = radius * radius;
    let mut disk: Vec<(i32, i32)> = Vec::new();
    for oy in -radius..=radius {
        for ox in -radius..=radius {
            if ox * ox + oy * oy <= r_sq {
                disk.push((ox, oy));
            }
        }
    }

    let w_i32 = width as i32;
    let h_i32 = height as i32;
    for y in 0..h_i32 {
        let row_base = y as usize * w;
        for x in 0..w_i32 {
            let mut coverage = 0u32;
            for &(ox, oy) in &disk {
                let px = x + ox;
                let py = y + oy;
                if px >= 0 && py >= 0 && px < w_i32 && py < h_i32 {
                    let s = u32::from(alpha_plane[py as usize * w + px as usize]);
                    if s > coverage {
                        coverage = s;
                        if coverage == 255 {
                            break;
                        }
                    }
                }
            }
            let a = u32::from(alpha_plane[row_base + x as usize]);
            let combined = a * 255 + coverage * (255 - a);
            if combined == 0 {
                continue;
            }
            let base = (row_base + x as usize) * 4;
            for c in 0..3 {
                pixels[base + c] = ((u32::from(color[c]) * a * 255
                    + u32::from(edge_color[c]) * coverage * (255 - a)
                    + combined / 2)
                    / combined) as u8;
            }
            pixels[base + 3] = ((combined + 127) / 255) as u8;
        }
    }
    Ok(pixels)
}
