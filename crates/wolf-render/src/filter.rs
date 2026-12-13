//! Shared pure HSB color-space transforms and IDA-verified Gaussian blur weights/filtering
//! (`290` `0x150`/`0x160`/`0x170`/`0x102`/`0x112`) for exact software & GPU parity.
//!
//! Gaussian weight curve matches GamePro `9A4D7F -> 7755B0 -> 777200 -> 8F6B20`
//! (`strength = amount * (amount + 1) / 10.0`, tap count `4`/`8`/`16` for `<8`/`<12`/`>=12`,
//! normalized `exp(-0.5 * i * i / strength)` weights, two separable passes, clamp-to-edge).

use wolf_core::render_scene::{ConversionFilterOp, hsb_filter_is_active};

/// Applies WOLF/DxLib `DX_GRAPH_FILTER_HSB` adjustment (`[hue_deg, sat_delta, bright_delta]`,
/// `HueType=0` relative when `hue_lock == false`, `HueType=1` absolute hue lock / colorize when
/// `hue_lock == true`) to normalized `[0.0, 1.0]` RGB channels.
///
/// Matches `GamePro.exe` / DxLib `0x5720c0..0x57275c` (`Hsb_HSB_BASE` / `Hsb_HSB_HLOCK`) and
/// `apply_hsb` in `quad.wgsl` / `post.wgsl`:
/// 1. Brightness on RGB first (`b_norm = clamp(B / 255, -1, 1)`):
///    `b_norm > 0` blends linearly toward white; `b_norm < 0` multiplies by `1 + b_norm`.
/// 2. Convert RGB -> HSL (`c_max`, `c_min`, `d`, `l = 0.5*(c_max+c_min)`, `s`).
/// 3. Hue: relative (`(h + hue_deg).rem_euclid(360)`) vs hue-lock (`hue_deg.rem_euclid(360)`).
/// 4. Saturation multiplier (`s_norm = clamp(S / 255, -1, 1)`):
///    `s_mult = s_norm > 0 ? 1 + s_norm * 5 : 1 + s_norm`, `s_out = clamp(s * s_mult, 0, 1)`.
///    Pure grays (`d == 0`, `s == 0`) remain neutral.
/// 5. Standard HSL -> RGB.
#[inline]
pub fn apply_hsb_rgb_f32_mode(rgb: [f32; 3], hsb: [f32; 3], hue_lock: bool) -> [f32; 3] {
    if !hue_lock && !hsb_filter_is_active(hsb) {
        return rgb;
    }
    let mut r = rgb[0].clamp(0.0, 1.0);
    let mut g = rgb[1].clamp(0.0, 1.0);
    let mut b = rgb[2].clamp(0.0, 1.0);

    // Step 1: Brightness on RGB BEFORE RGB -> HSL (DxLib 0x57228c..0x5722db).
    let b_norm = (hsb[2] / 255.0).clamp(-1.0, 1.0);
    if b_norm > 0.0 {
        r += (1.0 - r) * b_norm;
        g += (1.0 - g) * b_norm;
        b += (1.0 - b) * b_norm;
    } else if b_norm < 0.0 {
        let scale = (1.0 + b_norm).max(0.0);
        r *= scale;
        g *= scale;
        b *= scale;
    }

    // Step 2: RGB -> HSL.
    let c_max = r.max(g).max(b);
    let c_min = r.min(g).min(b);
    let d = c_max - c_min;
    let l = 0.5 * (c_max + c_min);
    let mut h = 0.0_f32;
    let mut s = 0.0_f32;

    if d > 1e-6 {
        s = if l <= 0.5 {
            (d / (c_max + c_min).max(1e-6)).clamp(0.0, 1.0)
        } else {
            (d / (2.0 - c_max - c_min).max(1e-6)).clamp(0.0, 1.0)
        };
        if !hue_lock {
            let h_raw = if c_max == r {
                let seg = (g - b) / d;
                if g < b { seg + 6.0 } else { seg }
            } else if c_max == g {
                (b - r) / d + 2.0
            } else {
                (r - g) / d + 4.0
            };
            h = h_raw * 60.0;
        }
    }

    // Step 3: Hue (relative vs absolute hue lock).
    let h_raw_out = if hue_lock { hsb[0] } else { h + hsb[0] };
    let h_mod = h_raw_out - 360.0 * (h_raw_out / 360.0).floor();

    // Step 4: Multiplicative saturation boost/reduction (DxLib 0x57218f / 0x57232c).
    let s_norm = (hsb[1] / 255.0).clamp(-1.0, 1.0);
    let s_mult = if s_norm > 0.0 {
        1.0 + s_norm * 5.0
    } else {
        (1.0 + s_norm).max(0.0)
    };
    let s_out = (s * s_mult).clamp(0.0, 1.0);

    // Step 5: HSL -> RGB.
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s_out;
    let hp = h_mod / 60.0;
    let hp_mod2 = hp - 2.0 * (hp * 0.5).floor();
    let x = c * (1.0 - (hp_mod2 - 1.0).abs());
    let m = l - 0.5 * c;
    let (r1, g1, b1) = if hp < 1.0 {
        (c, x, 0.0)
    } else if hp < 2.0 {
        (x, c, 0.0)
    } else if hp < 3.0 {
        (0.0, c, x)
    } else if hp < 4.0 {
        (0.0, x, c)
    } else if hp < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [
        (r1 + m).clamp(0.0, 1.0),
        (g1 + m).clamp(0.0, 1.0),
        (b1 + m).clamp(0.0, 1.0),
    ]
}

/// Applies relative (`HueType=0`) WOLF/DxLib HSB adjustment to normalized `[0.0, 1.0]` RGB channels.
#[inline]
pub fn apply_hsb_rgb_f32(rgb: [f32; 3], hsb: [f32; 3]) -> [f32; 3] {
    apply_hsb_rgb_f32_mode(rgb, hsb, false)
}

/// Applies [`apply_hsb_rgb_f32_mode`] to an 8-bit RGB triple.
#[inline]
pub fn apply_hsb_rgb_u8_mode(rgb: [u8; 3], hsb: [f32; 3], hue_lock: bool) -> [u8; 3] {
    if !hue_lock && !hsb_filter_is_active(hsb) {
        return rgb;
    }
    let out = apply_hsb_rgb_f32_mode(
        [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ],
        hsb,
        hue_lock,
    );
    [
        (out[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out[2] * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Applies [`apply_hsb_rgb_f32`] (relative `HueType=0`) to an 8-bit RGB triple.
#[inline]
pub fn apply_hsb_rgb_u8(rgb: [u8; 3], hsb: [f32; 3]) -> [u8; 3] {
    apply_hsb_rgb_u8_mode(rgb, hsb, false)
}

/// Applies HSB adjustment (`hue_lock == false`: relative, `true`: absolute hue lock) in place to
/// every non-transparent pixel in an RGBA8 buffer.
pub fn apply_hsb_rgba_slice_mode(rgba: &mut [u8], hsb: [f32; 3], hue_lock: bool) {
    if !hue_lock && !hsb_filter_is_active(hsb) {
        return;
    }
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        let rgb = apply_hsb_rgb_u8_mode([px[0], px[1], px[2]], hsb, hue_lock);
        px[0] = rgb[0];
        px[1] = rgb[1];
        px[2] = rgb[2];
    }
}

/// Applies relative (`HueType=0`) HSB adjustment in place to every non-transparent pixel in an RGBA8 buffer.
pub fn apply_hsb_rgba_slice(rgba: &mut [u8], hsb: [f32; 3]) {
    apply_hsb_rgba_slice_mode(rgba, hsb, false);
}

/// Applies WOLF/DxLib `290[pic] 0x1A0` Level Correction (`DX_GRAPH_FILTER_LEVEL`, gamma 1.0)
/// with `[min, max, after_min, after_max]` (`0..=255`) to normalized `[0.0, 1.0]` RGB channels.
///
/// Exact formula:
/// `out = clamp(after_min + (after_max - after_min) * clamp((in - min) / max(max - min, 1e-6), 0, 1), 0, 1)`.
#[inline]
pub fn apply_level_rgb_f32(rgb: [f32; 3], level: [u8; 4]) -> [f32; 3] {
    let min_in = f32::from(level[0]) / 255.0;
    let max_in = f32::from(level[1]) / 255.0;
    let after_min = f32::from(level[2]) / 255.0;
    let after_max = f32::from(level[3]) / 255.0;
    let denom = (max_in - min_in).max(1e-6);
    let out_span = after_max - after_min;
    rgb.map(|c| {
        let t = ((c.clamp(0.0, 1.0) - min_in) / denom).clamp(0.0, 1.0);
        (after_min + out_span * t).clamp(0.0, 1.0)
    })
}

/// Applies [`apply_level_rgb_f32`] to an 8-bit RGB triple.
#[inline]
pub fn apply_level_rgb_u8(rgb: [u8; 3], level: [u8; 4]) -> [u8; 3] {
    if level == [0, 255, 0, 255] {
        return rgb;
    }
    let out = apply_level_rgb_f32(
        [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ],
        level,
    );
    [
        (out[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out[2] * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Applies WOLF/DxLib `290[pic] 0x1A0` Level Correction in place to every non-transparent pixel
/// in an RGBA8 buffer, preserving alpha.
pub fn apply_level_rgba_slice(rgba: &mut [u8], level: [u8; 4]) {
    if level == [0, 255, 0, 255] {
        return;
    }
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        let rgb = apply_level_rgb_u8([px[0], px[1], px[2]], level);
        px[0] = rgb[0];
        px[1] = rgb[1];
        px[2] = rgb[2];
    }
}

/// Applies WOLF/DxLib `290[pic] 0x180` Color Invert (`DX_GRAPH_FILTER_INVERT`, `1.0 - rgb`)
/// to normalized `[0.0, 1.0]` RGB channels.
#[inline]
pub fn apply_invert_rgb_f32(rgb: [f32; 3]) -> [f32; 3] {
    rgb.map(|c| (1.0 - c.clamp(0.0, 1.0)).clamp(0.0, 1.0))
}

/// Applies [`apply_invert_rgb_f32`] to an 8-bit RGB triple (`255 - c`).
#[inline]
pub fn apply_invert_rgb_u8(rgb: [u8; 3]) -> [u8; 3] {
    [255 - rgb[0], 255 - rgb[1], 255 - rgb[2]]
}

/// Applies WOLF/DxLib `290[pic] 0x180` Color Invert in place to every non-transparent pixel
/// in an RGBA8 buffer, preserving alpha.
pub fn apply_invert_rgba_slice(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        px[0] = 255 - px[0];
        px[1] = 255 - px[1];
        px[2] = 255 - px[2];
    }
}

/// Computes the IDA-verified GamePro Gaussian blur tap count and normalized weights (`8F6B20`).
pub fn gaussian_weights(amount: u8) -> (usize, [f32; 16]) {
    let amount = amount.min(16);
    if amount == 0 {
        let mut weights = [0.0_f32; 16];
        weights[0] = 1.0;
        return (1, weights);
    }
    let count = if amount < 8 {
        4
    } else if amount < 12 {
        8
    } else {
        16
    };
    let strength = f32::from(u16::from(amount) * (u16::from(amount) + 1)) / 10.0;
    let mut weights = [0.0_f32; 16];
    let mut total = 0.0_f32;
    for (i, weight) in weights[..count].iter_mut().enumerate() {
        *weight = (-0.5 * (i * i) as f32 / strength).exp();
        total += *weight * if i == 0 { 1.0 } else { 2.0 };
    }
    for weight in &mut weights[..count] {
        *weight /= total;
    }
    (count, weights)
}

/// Runs the IDA-verified 2-pass separable Gaussian blur over `src_rect = [sx0, sy0, sw, sh]`
/// of an RGBA8 texture, clamping strictly within `src_rect` so atlas neighbors never bleed.
pub fn blur_rgba_region(
    tex_width: u32,
    tex_height: u32,
    tex_rgba: &[u8],
    src_rect: [u32; 4],
    amount: u8,
) -> (u32, u32, Vec<u8>) {
    blur_rgba_region_scaled(tex_width, tex_height, tex_rgba, src_rect, amount, 1)
}

/// Runs the IDA-verified 2-pass separable Gaussian blur with an explicit physical tap stride
/// (`stride = render_scale.max(1)`) so HiDPI backing framebuffers match logical `1×` blur width.
pub fn blur_rgba_region_scaled(
    tex_width: u32,
    tex_height: u32,
    tex_rgba: &[u8],
    src_rect: [u32; 4],
    amount: u8,
    stride: u32,
) -> (u32, u32, Vec<u8>) {
    let sx0 = src_rect[0].min(tex_width.saturating_sub(1));
    let sy0 = src_rect[1].min(tex_height.saturating_sub(1));
    let sw = src_rect[2].max(1).min(tex_width.saturating_sub(sx0));
    let sh = src_rect[3].max(1).min(tex_height.saturating_sub(sy0));
    let (w, h) = (sw as usize, sh as usize);

    let mut input = vec![0u8; w * h * 4];
    for y in 0..h {
        let src_row = ((sy0 as usize + y) * tex_width as usize + sx0 as usize) * 4;
        let dst_row = y * w * 4;
        input[dst_row..dst_row + w * 4].copy_from_slice(&tex_rgba[src_row..src_row + w * 4]);
    }

    let amount = amount.min(16);
    if amount == 0 {
        return (sw, sh, input);
    }

    let tap_stride = stride.clamp(1, 4) as isize;
    let (count, weights) = gaussian_weights(amount);
    let mut output = vec![0u8; input.len()];
    for axis in 0..2 {
        for y in 0..h {
            for x in 0..w {
                let at = (y * w + x) * 4;
                let mut color: [f32; 4] =
                    std::array::from_fn(|c| f32::from(input[at + c]) * weights[0]);
                for (i, &weight) in weights[1..count].iter().enumerate() {
                    let base_dist = (i * 2 + 1) as isize;
                    let d0 = base_dist * tap_stride;
                    let d1 = (base_dist + 1) * tap_stride;
                    let half_w = weight * 0.5;
                    for delta in [-d0, -d1, d0, d1] {
                        let sx = if axis == 0 {
                            (x as isize + delta).clamp(0, w as isize - 1) as usize
                        } else {
                            x
                        };
                        let sy = if axis == 1 {
                            (y as isize + delta).clamp(0, h as isize - 1) as usize
                        } else {
                            y
                        };
                        let sample = (sy * w + sx) * 4;
                        for c in 0..4 {
                            color[c] += f32::from(input[sample + c]) * half_w;
                        }
                    }
                }
                for c in 0..4 {
                    output[at + c] = color[c].round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        std::mem::swap(&mut input, &mut output);
    }
    (sw, sh, input)
}

/// Applies a single color [`ConversionFilterOp`] (`HsbRelative`, `HsbAbsolute`, `Invert`, `Level`)
/// to an 8-bit RGB triple (`GaussianBlur` is a no-op here; use
/// [`apply_conversion_filters_rgba_region`] for stacks containing blur).
#[inline]
pub fn apply_color_op_rgb_u8(rgb: [u8; 3], op: ConversionFilterOp) -> [u8; 3] {
    match op {
        ConversionFilterOp::HsbRelative {
            hue_deg,
            sat_delta,
            bright_delta,
        } => apply_hsb_rgb_u8_mode(
            rgb,
            [hue_deg as f32, sat_delta as f32, bright_delta as f32],
            false,
        ),
        ConversionFilterOp::HsbAbsolute {
            hue_deg,
            sat_delta,
            bright_delta,
        } => apply_hsb_rgb_u8_mode(
            rgb,
            [hue_deg as f32, sat_delta as f32, bright_delta as f32],
            true,
        ),
        ConversionFilterOp::Invert => apply_invert_rgb_u8(rgb),
        ConversionFilterOp::Level {
            min,
            max,
            after_min,
            after_max,
        } => apply_level_rgb_u8(rgb, [min, max, after_min, after_max]),
        ConversionFilterOp::GaussianBlur { .. } => rgb,
    }
}

/// Applies an ordered `290[pic]` [`ConversionFilterOp`] stack to `src_rect = [sx0, sy0, sw, sh]`
/// of an RGBA8 texture in exact native WOLF 3.72 DxLib order (`HsbRelative`, `HsbAbsolute`,
/// separable 2-pass `GaussianBlur`, `Invert`, `Level`).
pub fn apply_conversion_filters_rgba_region(
    tex_width: u32,
    tex_height: u32,
    tex_rgba: &[u8],
    src_rect: [u32; 4],
    ops: &[ConversionFilterOp],
) -> (u32, u32, Vec<u8>) {
    let (w, h, mut buf) = blur_rgba_region(tex_width, tex_height, tex_rgba, src_rect, 0);
    for &op in ops {
        match op.normalized() {
            ConversionFilterOp::HsbRelative {
                hue_deg,
                sat_delta,
                bright_delta,
            } => {
                apply_hsb_rgba_slice_mode(
                    &mut buf,
                    [hue_deg as f32, sat_delta as f32, bright_delta as f32],
                    false,
                );
            }
            ConversionFilterOp::HsbAbsolute {
                hue_deg,
                sat_delta,
                bright_delta,
            } => {
                apply_hsb_rgba_slice_mode(
                    &mut buf,
                    [hue_deg as f32, sat_delta as f32, bright_delta as f32],
                    true,
                );
            }
            ConversionFilterOp::GaussianBlur { radius } if radius > 0 => {
                let (_, _, blurred) = blur_rgba_region(w, h, &buf, [0, 0, w, h], radius);
                buf = blurred;
            }
            ConversionFilterOp::GaussianBlur { .. } => {}
            ConversionFilterOp::Invert => {
                apply_invert_rgba_slice(&mut buf);
            }
            ConversionFilterOp::Level {
                min,
                max,
                after_min,
                after_max,
            } => {
                apply_level_rgba_slice(&mut buf, [min, max, after_min, after_max]);
            }
        }
    }
    (w, h, buf)
}
