//! Shared pure HSB color-space transforms and IDA-verified Gaussian blur weights/filtering
//! (`290` `0x150`/`0x160`/`0x170`/`0x102`/`0x112`) for exact software & GPU parity.
//!
//! Gaussian weight curve matches GamePro `9A4D7F -> 7755B0 -> 777200 -> 8F6B20`
//! (`strength = amount * (amount + 1) / 10.0`, tap count `4`/`8`/`16` for `<8`/`<12`/`>=12`,
//! normalized `exp(-0.5 * i * i / strength)` weights, two separable passes, clamp-to-edge).

use wolf_core::render_scene::hsb_filter_is_active;

/// Applies WOLF/DxLib HSB adjustment `[hue_deg (-180..=180), sat_delta (-255..=255), light_delta (-255..=255)]`
/// to normalized linear-range `[0.0, 1.0]` RGB channels.
///
/// Exact match to `apply_hsb` in `quad.wgsl` and `post.wgsl`:
/// - `sat_delta = -255.0` yields true grayscale (`r == g == b`).
/// - `light_delta = -255.0` yields pure black; `+255.0` yields pure white.
/// - Pure neutral gray pixels (`s == 0`) remain neutral under positive `sat_delta`.
#[inline]
pub fn apply_hsb_rgb_f32(rgb: [f32; 3], hsb: [f32; 3]) -> [f32; 3] {
    if !hsb_filter_is_active(hsb) {
        return rgb;
    }
    let r = rgb[0].clamp(0.0, 1.0);
    let g = rgb[1].clamp(0.0, 1.0);
    let b = rgb[2].clamp(0.0, 1.0);
    let c_max = r.max(g).max(b);
    let c_min = r.min(g).min(b);
    let d = c_max - c_min;
    let mut l = 0.5 * (c_max + c_min);
    let mut h = 0.0_f32;
    let mut s = 0.0_f32;

    if d > 1e-6 {
        let denom = 1.0 - (2.0 * l - 1.0).abs();
        s = if denom > 1e-6 {
            (d / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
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

    let h_shifted = h + hsb[0];
    let h_mod = h_shifted - 360.0 * (h_shifted / 360.0).floor();

    let s_delta = (hsb[1] / 255.0).clamp(-1.0, 1.0);
    if s_delta < 0.0 {
        s *= (1.0 + s_delta).max(0.0);
    } else if s > 1e-5 {
        s = (s + s_delta).min(1.0);
    }

    let l_delta = (hsb[2] / 255.0).clamp(-1.0, 1.0);
    if l_delta < 0.0 {
        l *= (1.0 + l_delta).max(0.0);
    } else {
        l += (1.0 - l) * l_delta;
    }

    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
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

/// Applies [`apply_hsb_rgb_f32`] to an 8-bit RGB triple.
#[inline]
pub fn apply_hsb_rgb_u8(rgb: [u8; 3], hsb: [f32; 3]) -> [u8; 3] {
    if !hsb_filter_is_active(hsb) {
        return rgb;
    }
    let out = apply_hsb_rgb_f32(
        [
            f32::from(rgb[0]) / 255.0,
            f32::from(rgb[1]) / 255.0,
            f32::from(rgb[2]) / 255.0,
        ],
        hsb,
    );
    [
        (out[0] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out[1] * 255.0).round().clamp(0.0, 255.0) as u8,
        (out[2] * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Applies HSB adjustment in place to every non-transparent pixel in an RGBA8 buffer.
pub fn apply_hsb_rgba_slice(rgba: &mut [u8], hsb: [f32; 3]) {
    if !hsb_filter_is_active(hsb) {
        return;
    }
    for px in rgba.chunks_exact_mut(4) {
        if px[3] == 0 {
            continue;
        }
        let rgb = apply_hsb_rgb_u8([px[0], px[1], px[2]], hsb);
        px[0] = rgb[0];
        px[1] = rgb[1];
        px[2] = rgb[2];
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

    let (count, weights) = gaussian_weights(amount);
    let mut output = vec![0u8; input.len()];
    for axis in 0..2 {
        for y in 0..h {
            for x in 0..w {
                let at = (y * w + x) * 4;
                let mut color: [f32; 4] =
                    std::array::from_fn(|c| f32::from(input[at + c]) * weights[0]);
                for (i, &weight) in weights[1..count].iter().enumerate() {
                    let distance = (i * 2 + 1) as isize;
                    let half_w = weight * 0.5;
                    for delta in [-distance, -distance - 1, distance, distance + 1] {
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
