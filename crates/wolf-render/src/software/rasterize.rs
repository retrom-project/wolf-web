//! Quad rasterization (axis-aligned, rotated, free-corner triangle) and baked filter LRU cache.

use super::effects::blend_pixel;
use super::surface::{SoftwareSurface, SoftwareTexture};
use crate::filter::{apply_color_op_rgb_u8, apply_conversion_filters_rgba_region};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, QuadGeometry, TextureRef, UvRect,
};

const MAX_BAKED_FILTER_CACHE_ENTRIES: usize = 32;
const MAX_BAKED_FILTER_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BakedFilterCacheKey {
    texture: TextureRef,
    region: [u32; 4],
    ops: Vec<ConversionFilterOp>,
    source_fingerprint: u64,
}

#[derive(Debug)]
struct BakedFilterCacheEntry {
    texture: Arc<SoftwareTexture>,
    last_used: u64,
}

#[derive(Debug, Default)]
pub(super) struct BakedFilterCache {
    entries: BTreeMap<BakedFilterCacheKey, BakedFilterCacheEntry>,
    total_bytes: usize,
    access_seq: u64,
    hits: u64,
    misses: u64,
}

impl BakedFilterCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    pub(super) fn stats(&self) -> (u64, u64, usize) {
        (self.hits, self.misses, self.entries.len())
    }

    fn get_or_bake(
        &mut self,
        texture_ref: &TextureRef,
        source: &SoftwareTexture,
        region: [u32; 4],
        filter_ops: &[ConversionFilterOp],
    ) -> Arc<SoftwareTexture> {
        let key = BakedFilterCacheKey {
            texture: texture_ref.clone(),
            region,
            ops: filter_ops.to_vec(),
            source_fingerprint: texture_content_fingerprint(source, region),
        };
        self.access_seq = self.access_seq.saturating_add(1);
        let seq = self.access_seq;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = seq;
            self.hits = self.hits.saturating_add(1);
            return Arc::clone(&entry.texture);
        }
        self.misses = self.misses.saturating_add(1);
        let (bw, bh, rgba) = apply_conversion_filters_rgba_region(
            source.width,
            source.height,
            &source.rgba,
            region,
            filter_ops,
        );
        let entry_bytes = rgba.len();
        let baked = Arc::new(SoftwareTexture {
            width: bw,
            height: bh,
            rgba,
        });
        if entry_bytes <= MAX_BAKED_FILTER_CACHE_BYTES {
            while self.entries.len() >= MAX_BAKED_FILTER_CACHE_ENTRIES
                || self.total_bytes.saturating_add(entry_bytes) > MAX_BAKED_FILTER_CACHE_BYTES
            {
                let Some(lru_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(evicted) = self.entries.remove(&lru_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.texture.rgba.len());
                }
            }
            self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
            self.entries.insert(
                key,
                BakedFilterCacheEntry {
                    texture: Arc::clone(&baked),
                    last_used: seq,
                },
            );
        }
        baked
    }
}

fn texture_content_fingerprint(source: &SoftwareTexture, region: [u32; 4]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(FNV_PRIME);
    };
    mix(&mut h, u64::from(source.width));
    mix(&mut h, u64::from(source.height));
    mix(&mut h, source.rgba.len() as u64);
    let [rx, ry, rw, rh] = region;
    if rw == 0 || rh == 0 || source.width == 0 || source.height == 0 {
        return h;
    }
    // Sample a deterministic 4x4 grid inside the cropped region so updated ScreenCaptures or
    // DynamicRgba textures invalidate cleanly while static ImagePaths hit in O(1).
    let steps = 4u32;
    for sy_i in 0..steps {
        let py =
            (ry + sy_i.saturating_mul(rh.saturating_sub(1)) / (steps - 1)).min(source.height - 1);
        for sx_i in 0..steps {
            let px = (rx + sx_i.saturating_mul(rw.saturating_sub(1)) / (steps - 1))
                .min(source.width - 1);
            let p = source.pixel(px, py);
            mix(&mut h, u64::from(u32::from_le_bytes(p)));
        }
    }
    h
}

/// Bundled sampling, masking, filter, and blend parameters shared across quad rasterizers.
pub(super) struct RasterStyle<'a> {
    pub(super) opacity: u32,
    pub(super) mode: BlendMode,
    pub(super) tint: [i16; 3],
    pub(super) screen_mask: Option<&'a [u8]>,
    pub(super) filter_ops: &'a [ConversionFilterOp],
    pub(super) bilinear: bool,
    /// Optional backing-pixel scissor clip `[left, top, right, bottom]` (`#106` map zoom letterbox).
    pub(super) clip_rect: Option<[i32; 4]>,
}

impl<'a> RasterStyle<'a> {
    pub(super) const fn plain(opacity: u32) -> Self {
        Self {
            opacity,
            mode: BlendMode::Normal,
            tint: [0, 0, 0],
            screen_mask: None,
            filter_ops: &[],
            bilinear: false,
            clip_rect: None,
        }
    }

    pub(super) fn for_quad(
        quad: &DrawQuad,
        screen_mask: Option<&'a [u8]>,
        filter_ops: &'a [ConversionFilterOp],
        bilinear: bool,
    ) -> Self {
        Self {
            opacity: u32::from(quad.opacity),
            mode: quad.blend,
            tint: quad.rgb_tint,
            screen_mask,
            filter_ops,
            bilinear,
            clip_rect: None,
        }
    }
}

pub(super) fn rasterize_quad(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    quad: &DrawQuad,
    style: &RasterStyle<'_>,
    filter_cache: Option<&Mutex<BakedFilterCache>>,
) {
    if style.filter_ops.iter().any(|op| op.is_blur()) {
        rasterize_blurred_quad(target, source, quad, style, filter_cache);
        return;
    }

    match quad.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } if quad.rotation == 0.0 && width > 0.0 && height > 0.0 => {
            rasterize_axis_aligned_quad(target, source, quad.uv, [x, y, width, height], style);
        }
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            rasterize_rotated_rect(target, source, quad, [x, y, width, height], style);
        }
        QuadGeometry::FreeCorners(_) => {
            rasterize_free_corners(target, source, quad, style);
        }
    }
}

fn rasterize_blurred_quad(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    quad: &DrawQuad,
    style: &RasterStyle<'_>,
    filter_cache: Option<&Mutex<BakedFilterCache>>,
) {
    let sw = source.width as f32;
    let sh = source.height as f32;
    let u_lo = quad.uv.u_min.min(quad.uv.u_max);
    let u_hi = quad.uv.u_min.max(quad.uv.u_max);
    let v_lo = quad.uv.v_min.min(quad.uv.v_max);
    let v_hi = quad.uv.v_min.max(quad.uv.v_max);
    let sx0 = (u_lo * sw).round().clamp(0.0, sw) as u32;
    let sy0 = (v_lo * sh).round().clamp(0.0, sh) as u32;
    let sx1 = (u_hi * sw).round().clamp(0.0, sw) as u32;
    let sy1 = (v_hi * sh).round().clamp(0.0, sh) as u32;
    let src_w = sx1
        .saturating_sub(sx0)
        .max(1)
        .min(source.width.saturating_sub(sx0));
    let src_h = sy1
        .saturating_sub(sy0)
        .max(1)
        .min(source.height.saturating_sub(sy0));
    let region = [sx0, sy0, src_w, src_h];
    let cacheable = !matches!(quad.texture, TextureRef::Video { .. });
    let filtered_arc = if cacheable
        && let Some(cache_mutex) = filter_cache
        && let Ok(mut cache) = cache_mutex.lock()
    {
        Some(cache.get_or_bake(&quad.texture, source, region, style.filter_ops))
    } else {
        None
    };
    let owned_tex;
    let filtered_ref: &SoftwareTexture = if let Some(ref arc) = filtered_arc {
        arc.as_ref()
    } else {
        let (bw, bh, rgba) = apply_conversion_filters_rgba_region(
            source.width,
            source.height,
            &source.rgba,
            region,
            style.filter_ops,
        );
        owned_tex = SoftwareTexture {
            width: bw,
            height: bh,
            rgba,
        };
        &owned_tex
    };
    let mut remapped = quad.clone();
    remapped.uv = UvRect {
        u_min: if quad.uv.u_min <= quad.uv.u_max {
            0.0
        } else {
            1.0
        },
        v_min: if quad.uv.v_min <= quad.uv.v_max {
            0.0
        } else {
            1.0
        },
        u_max: if quad.uv.u_min <= quad.uv.u_max {
            1.0
        } else {
            0.0
        },
        v_max: if quad.uv.v_min <= quad.uv.v_max {
            1.0
        } else {
            0.0
        },
    };
    let baked_style = RasterStyle {
        filter_ops: &[],
        ..*style
    };
    rasterize_quad(target, filtered_ref, &remapped, &baked_style, None);
}

fn rasterize_axis_aligned_quad(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    uv: UvRect,
    rect: [f32; 4],
    style: &RasterStyle<'_>,
) {
    let [x, y, width, height] = rect;
    let sw = source.width as f32;
    let sh = source.height as f32;
    let sx0 = (uv.u_min * sw).round().clamp(0.0, sw) as u32;
    let sy0 = (uv.v_min * sh).round().clamp(0.0, sh) as u32;
    let sx1 = (uv.u_max * sw).round().clamp(0.0, sw) as u32;
    let sy1 = (uv.v_max * sh).round().clamp(0.0, sh) as u32;
    let src_w = sx1.saturating_sub(sx0).max(1).min(source.width - sx0);
    let src_h = sy1.saturating_sub(sy0).max(1).min(source.height - sy0);
    // Shared-endpoint integer rounding: adjacent fractional zoomed tiles `[x, x + w]`
    // and `[x + w, x + 2w]` round their shared boundary `(x + w).round()` identically,
    // eliminating 1px black vertical/horizontal cracks between zoomed map tiles.
    let x0 = x.round() as i32;
    let y0 = y.round() as i32;
    let dst_w = ((x + width).round() as i32 - x0).max(1);
    let dst_h = ((y + height).round() as i32 - y0).max(1);
    rasterize_axis_aligned(
        target,
        source,
        [sx0, sy0, src_w, src_h],
        [x0, y0, dst_w, dst_h],
        style,
    );
}

fn rasterize_rotated_rect(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    quad: &DrawQuad,
    rect: [f32; 4],
    style: &RasterStyle<'_>,
) {
    let [x, y, width, height] = rect;
    if width.abs() < 0.0001 || height.abs() < 0.0001 {
        return;
    }
    let cx = f64::from(x) + f64::from(width) * 0.5;
    let cy = f64::from(y) + f64::from(height) * 0.5;
    let (sin, cos) = f64::from(quad.rotation).sin_cos();
    let half_x = (f64::from(width) * cos).abs() * 0.5 + (f64::from(height) * sin).abs() * 0.5;
    let half_y = (f64::from(width) * sin).abs() * 0.5 + (f64::from(height) * cos).abs() * 0.5;
    let mut left = (cx - half_x).floor().max(0.0) as u32;
    let mut top = (cy - half_y).floor().max(0.0) as u32;
    let mut right = (cx + half_x).ceil().clamp(0.0, f64::from(target.width)) as u32;
    let mut bottom = (cy + half_y).ceil().clamp(0.0, f64::from(target.height)) as u32;
    if let Some([cl, ct, cr, cb]) = style.clip_rect {
        left = left.max(cl.max(0) as u32);
        top = top.max(ct.max(0) as u32);
        right = right.min(cr.max(0) as u32);
        bottom = bottom.min(cb.max(0) as u32);
        if left >= right || top >= bottom {
            return;
        }
    }
    let uv_bounds = quad_uv_texel_bounds(source, quad.uv);

    for py in top..bottom {
        for px in left..right {
            let idx = py as usize * target.width as usize + px as usize;
            if style.screen_mask.is_some_and(|m| m[idx] != 0) {
                continue;
            }
            let dx = f64::from(px) + 0.5 - cx;
            let dy = f64::from(py) + 0.5 - cy;
            let u = (dx * cos + dy * sin) / f64::from(width) + 0.5;
            let v = (-dx * sin + dy * cos) / f64::from(height) + 0.5;
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                continue;
            }
            let tu = f64::from(quad.uv.u_min) + u * f64::from(quad.uv.u_max - quad.uv.u_min);
            let tv = f64::from(quad.uv.v_min) + v * f64::from(quad.uv.v_max - quad.uv.v_min);
            let sampled = if style.bilinear {
                sample_bilinear(
                    source,
                    tu * f64::from(source.width) - 0.5,
                    tv * f64::from(source.height) - 0.5,
                    uv_bounds,
                )
            } else {
                let sx =
                    (tu * f64::from(source.width)).clamp(0.0, f64::from(source.width - 1)) as u32;
                let sy =
                    (tv * f64::from(source.height)).clamp(0.0, f64::from(source.height - 1)) as u32;
                source.pixel(sx, sy)
            };
            let src = sample_with_filters(sampled, style.filter_ops);
            blend_pixel(
                &mut target.rgba[idx * 4..idx * 4 + 4],
                src,
                style.opacity,
                style.mode,
                style.tint,
            );
        }
    }
}

fn rasterize_free_corners(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    quad: &DrawQuad,
    style: &RasterStyle<'_>,
) {
    let corners = quad.geometry.to_corners(quad.rotation);
    let uv0 = [quad.uv.u_min, quad.uv.v_min];
    let uv1 = [quad.uv.u_max, quad.uv.v_min];
    let uv2 = [quad.uv.u_max, quad.uv.v_max];
    let uv3 = [quad.uv.u_min, quad.uv.v_max];
    let uv_bounds = quad_uv_texel_bounds(source, quad.uv);
    // Same triangulation as quad.wgsl: (0, 1, 3) and (3, 1, 2).
    rasterize_triangle(
        target,
        source,
        [corners[0], corners[1], corners[3]],
        [uv0, uv1, uv3],
        uv_bounds,
        style,
    );
    rasterize_triangle(
        target,
        source,
        [corners[3], corners[1], corners[2]],
        [uv3, uv1, uv2],
        uv_bounds,
        style,
    );
}

#[inline]
fn sample_with_filters(mut src: [u8; 4], filter_ops: &[ConversionFilterOp]) -> [u8; 4] {
    if filter_ops.is_empty() || src[3] == 0 {
        return src;
    }
    let mut rgb = [src[0], src[1], src[2]];
    for &op in filter_ops {
        rgb = apply_color_op_rgb_u8(rgb, op);
    }
    src[0] = rgb[0];
    src[1] = rgb[1];
    src[2] = rgb[2];
    src
}

fn quad_uv_texel_bounds(source: &SoftwareTexture, uv: UvRect) -> [u32; 4] {
    let sw = source.width as f32;
    let sh = source.height as f32;
    let u_lo = uv.u_min.min(uv.u_max);
    let u_hi = uv.u_min.max(uv.u_max);
    let v_lo = uv.v_min.min(uv.v_max);
    let v_hi = uv.v_min.max(uv.v_max);
    let x0 = (u_lo * sw).floor().clamp(0.0, (source.width - 1) as f32) as u32;
    let y0 = (v_lo * sh).floor().clamp(0.0, (source.height - 1) as f32) as u32;
    let x1 = ((u_hi * sw).ceil().max(1.0) as u32)
        .saturating_sub(1)
        .clamp(x0, source.width - 1);
    let y1 = ((v_hi * sh).ceil().max(1.0) as u32)
        .saturating_sub(1)
        .clamp(y0, source.height - 1);
    [x0, y0, x1, y1]
}

#[inline]
fn sample_bilinear(source: &SoftwareTexture, fx: f64, fy: f64, bounds: [u32; 4]) -> [u8; 4] {
    let [bx0, by0, bx1, by1] = bounds;
    let cx = fx.clamp(f64::from(bx0), f64::from(bx1));
    let cy = fy.clamp(f64::from(by0), f64::from(by1));
    let x0 = (cx.floor() as u32).clamp(bx0, bx1);
    let x1 = (x0 + 1).min(bx1);
    let y0 = (cy.floor() as u32).clamp(by0, by1);
    let y1 = (y0 + 1).min(by1);
    let tx = (cx - f64::from(x0)).clamp(0.0, 1.0);
    let ty = (cy - f64::from(y0)).clamp(0.0, 1.0);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    let p00 = source.pixel(x0, y0);
    let p10 = source.pixel(x1, y0);
    let p01 = source.pixel(x0, y1);
    let p11 = source.pixel(x1, y1);
    std::array::from_fn(|c| {
        let v = f64::from(p00[c]) * w00
            + f64::from(p10[c]) * w10
            + f64::from(p01[c]) * w01
            + f64::from(p11[c]) * w11;
        v.round().clamp(0.0, 255.0) as u8
    })
}

pub(super) fn rasterize_axis_aligned(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    src_rect: [u32; 4],
    dst_rect: [i32; 4],
    style: &RasterStyle<'_>,
) {
    let [sx0, sy0, sw, sh] = src_rect;
    let [dx0, dy0, dw, dh] = dst_rect;
    if style.opacity == 0 || sw == 0 || sh == 0 || dw <= 0 || dh <= 0 {
        return;
    }
    let mut left = i64::from(dx0).clamp(0, i64::from(target.width));
    let mut right = (i64::from(dx0) + i64::from(dw)).clamp(0, i64::from(target.width));
    let mut top = i64::from(dy0).clamp(0, i64::from(target.height));
    let mut bottom = (i64::from(dy0) + i64::from(dh)).clamp(0, i64::from(target.height));
    if let Some([cl, ct, cr, cb]) = style.clip_rect {
        left = left.max(i64::from(cl));
        top = top.max(i64::from(ct));
        right = right.min(i64::from(cr));
        bottom = bottom.min(i64::from(cb));
    }
    if left >= right || top >= bottom {
        return;
    }

    // 1:1 unscaled axis-aligned fast path: at exact integer scale (`dw == sw && dh == sh`),
    // bilinear sampling `(x + 0.5) * 1.0 - 0.5 == x` reduces bit-identically to direct texel
    // lookup, skipping 4-tap f64 bilinear math and transparently skipping `alpha == 0` pixels.
    let one_to_one = dw as u32 == sw && dh as u32 == sh;
    if one_to_one {
        rasterize_axis_aligned_1to1(
            target,
            source,
            [sx0, sy0],
            [dx0, dy0],
            [left, right, top, bottom],
            style,
        );
        return;
    }

    let bounds = [sx0, sy0, sx0 + sw - 1, sy0 + sh - 1];

    for py in top..bottom {
        // Pixel-center nearest sampling `floor(((py - dy0) + 0.5) * sh / dh)` matches GPU
        // `nearest_sampler`, `rasterize_rotated_rect`, and `rasterize_triangle`.
        let sy_nearest = sy0
            + (((py - i64::from(dy0)) as u64 * 2 + 1) * u64::from(sh) / (dh as u64 * 2))
                .min(u64::from(sh - 1)) as u32;
        let fy_linear = f64::from(sy0)
            + ((py - i64::from(dy0)) as f64 + 0.5) * f64::from(sh) / f64::from(dh)
            - 0.5;
        for px in left..right {
            let idx = (py as usize) * (target.width as usize) + (px as usize);
            if style.screen_mask.is_some_and(|m| m[idx] != 0) {
                continue;
            }
            let sampled = if style.bilinear {
                let fx_linear = f64::from(sx0)
                    + ((px - i64::from(dx0)) as f64 + 0.5) * f64::from(sw) / f64::from(dw)
                    - 0.5;
                sample_bilinear(source, fx_linear, fy_linear, bounds)
            } else {
                let sx = sx0
                    + (((px - i64::from(dx0)) as u64 * 2 + 1) * u64::from(sw) / (dw as u64 * 2))
                        .min(u64::from(sw - 1)) as u32;
                source.pixel(sx, sy_nearest)
            };
            if sampled[3] == 0 {
                continue;
            }
            let src = sample_with_filters(sampled, style.filter_ops);
            blend_pixel(
                &mut target.rgba[idx * 4..idx * 4 + 4],
                src,
                style.opacity,
                style.mode,
                style.tint,
            );
        }
    }
}

fn rasterize_axis_aligned_1to1(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    src_origin: [u32; 2],
    dst_origin: [i32; 2],
    clip: [i64; 4],
    style: &RasterStyle<'_>,
) {
    let [sx0, sy0] = src_origin;
    let [dx0, dy0] = dst_origin;
    let [left, right, top, bottom] = clip;
    let target_w = target.width as usize;
    let src_w_stride = source.width as usize;
    let direct_normal = style.filter_ops.is_empty()
        && style.screen_mask.is_none()
        && style.opacity == 255
        && style.mode == BlendMode::Normal
        && style.tint == [0, 0, 0];
    for py in top..bottom {
        let sy = sy0 as usize + (py - i64::from(dy0)) as usize;
        let src_row_off = sy * src_w_stride;
        let dst_row_off = (py as usize) * target_w;
        let sx_start = sx0 as usize + (left - i64::from(dx0)) as usize;
        let span = (right - left) as usize;
        if direct_normal {
            let dst_base = (dst_row_off + left as usize) * 4;
            let src_base = (src_row_off + sx_start) * 4;
            for i in 0..span {
                let sb = src_base + i * 4;
                let a = source.rgba[sb + 3];
                if a == 0 {
                    continue;
                }
                let db = dst_base + i * 4;
                if a == 255 {
                    target.rgba[db..db + 4].copy_from_slice(&source.rgba[sb..sb + 4]);
                } else {
                    let src = [source.rgba[sb], source.rgba[sb + 1], source.rgba[sb + 2], a];
                    blend_pixel(
                        &mut target.rgba[db..db + 4],
                        src,
                        255,
                        BlendMode::Normal,
                        [0, 0, 0],
                    );
                }
            }
        } else {
            for i in 0..span {
                let px = left as usize + i;
                let idx = dst_row_off + px;
                if style.screen_mask.is_some_and(|m| m[idx] != 0) {
                    continue;
                }
                let sb = (src_row_off + sx_start + i) * 4;
                let a = source.rgba[sb + 3];
                if a == 0 {
                    continue;
                }
                let sampled = [source.rgba[sb], source.rgba[sb + 1], source.rgba[sb + 2], a];
                let src = sample_with_filters(sampled, style.filter_ops);
                blend_pixel(
                    &mut target.rgba[idx * 4..idx * 4 + 4],
                    src,
                    style.opacity,
                    style.mode,
                    style.tint,
                );
            }
        }
    }
}

fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (p[0] - a[0]) * (b[1] - a[1]) - (p[1] - a[1]) * (b[0] - a[0])
}

fn rasterize_triangle(
    target: &mut SoftwareSurface,
    source: &SoftwareTexture,
    v: [[f32; 2]; 3],
    uvs: [[f32; 2]; 3],
    uv_bounds: [u32; 4],
    style: &RasterStyle<'_>,
) {
    let area = edge(v[0], v[1], v[2]);
    if area.abs() < 1e-6 {
        return;
    }
    let mut min_x = v[0][0].min(v[1][0]).min(v[2][0]).floor().max(0.0) as u32;
    let mut min_y = v[0][1].min(v[1][1]).min(v[2][1]).floor().max(0.0) as u32;
    let mut max_x = v[0][0]
        .max(v[1][0])
        .max(v[2][0])
        .ceil()
        .clamp(0.0, target.width as f32) as u32;
    let mut max_y = v[0][1]
        .max(v[1][1])
        .max(v[2][1])
        .ceil()
        .clamp(0.0, target.height as f32) as u32;
    if let Some([cl, ct, cr, cb]) = style.clip_rect {
        min_x = min_x.max(cl.max(0) as u32);
        min_y = min_y.max(ct.max(0) as u32);
        max_x = max_x.min(cr.max(0) as u32);
        max_y = max_y.min(cb.max(0) as u32);
        if min_x >= max_x || min_y >= max_y {
            return;
        }
    }

    for py in min_y..max_y {
        for px in min_x..max_x {
            let p = [px as f32 + 0.5, py as f32 + 0.5];
            let w0 = edge(v[1], v[2], p) / area;
            let w1 = edge(v[2], v[0], p) / area;
            let w2 = edge(v[0], v[1], p) / area;
            if w0 < -1e-5 || w1 < -1e-5 || w2 < -1e-5 {
                continue;
            }
            let idx = py as usize * target.width as usize + px as usize;
            if style.screen_mask.is_some_and(|m| m[idx] != 0) {
                continue;
            }
            let u = (w0 * uvs[0][0] + w1 * uvs[1][0] + w2 * uvs[2][0]).clamp(0.0, 1.0);
            let vt = (w0 * uvs[0][1] + w1 * uvs[1][1] + w2 * uvs[2][1]).clamp(0.0, 1.0);
            let sampled = if style.bilinear {
                sample_bilinear(
                    source,
                    f64::from(u) * f64::from(source.width) - 0.5,
                    f64::from(vt) * f64::from(source.height) - 0.5,
                    uv_bounds,
                )
            } else {
                let sx = ((u * source.width as f32).floor() as i32)
                    .clamp(0, source.width as i32 - 1) as u32;
                let sy = ((vt * source.height as f32).floor() as i32)
                    .clamp(0, source.height as i32 - 1) as u32;
                source.pixel(sx, sy)
            };
            let src = sample_with_filters(sampled, style.filter_ops);
            blend_pixel(
                &mut target.rgba[idx * 4..idx * 4 + 4],
                src,
                style.opacity,
                style.mode,
                style.tint,
            );
        }
    }
}
