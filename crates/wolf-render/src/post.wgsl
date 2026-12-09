// Full-screen post-processing shaders: screen tone, screen flash, scene zoom blit + map HSB/blur
// (`290` `0xB2`/`0xC2`/`0xD2`), full-screen HSB/blur (`290` `0x102`/`0x112`/`0x122`), fade
// transition, and IDA-verified tr_ink mask transition (`saturate((mask + offset) * 4)`).

struct PostUniforms {
    tone_rgb: vec4<f32>,
    flash_rgba: vec4<f32>,
    // x = opacity (0..1) or blur_amount (0..16 in zoom/hsb), y = tr_ink offset or blur_texel_scale,
    // z = black_backdrop (0/1), w = zoom_factor
    params: vec4<f32>,
    // xy = zoom center (0..1 UV), zw = screen shake (normalized UV)
    zoom_shake: vec4<f32>,
    // xyz = [hue_deg, sat_delta, bright_delta], w = mode (0 = off, 1 = relative HSB, 2 = hue-lock HSB)
    hsb: vec4<f32>,
}

@group(0) @binding(0) var<uniform> post: PostUniforms;
@group(0) @binding(1) var primary_tex: texture_2d<f32>;
@group(0) @binding(2) var secondary_tex: texture_2d<f32>;
@group(0) @binding(3) var mask_tex: texture_2d<f32>;
@group(0) @binding(4) var post_sampler: sampler;

struct FullscreenOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_fullscreen(@builtin(vertex_index) idx: u32) -> FullscreenOut {
    // Full-screen triangle covering clip space [-1, 1]^2.
    var pos: vec2<f32>;
    var uv: vec2<f32>;
    switch idx {
        case 0u: {
            pos = vec2<f32>(-1.0, -1.0);
            uv = vec2<f32>(0.0, 1.0);
        }
        case 1u: {
            pos = vec2<f32>(3.0, -1.0);
            uv = vec2<f32>(2.0, 1.0);
        }
        default: {
            pos = vec2<f32>(-1.0, 3.0);
            uv = vec2<f32>(0.0, -1.0);
        }
    }
    var out: FullscreenOut;
    out.position = vec4<f32>(pos, 0.0, 1.0);
    out.uv = uv;
    return out;
}

fn apply_hsb(rgb_in: vec3<f32>, hsb: vec3<f32>, hue_lock: bool) -> vec3<f32> {
    // Match DxLib DX_GRAPH_FILTER_HSB (0x5720c0..0x57275c, Hsb_HSB_BASE / Hsb_HSB_HLOCK):
    // 1. Apply Brightness on RGB first.
    var rgb = clamp(rgb_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let b_norm = clamp(hsb.z / 255.0, -1.0, 1.0);
    if (b_norm > 0.0) {
        rgb = mix(rgb, vec3<f32>(1.0, 1.0, 1.0), b_norm);
    } else if (b_norm < 0.0) {
        rgb = rgb * max(1.0 + b_norm, 0.0);
    }

    // 2. Convert RGB -> HSL.
    let c_max = max(rgb.r, max(rgb.g, rgb.b));
    let c_min = min(rgb.r, min(rgb.g, rgb.b));
    let d = c_max - c_min;
    let l = 0.5 * (c_max + c_min);
    var h = 0.0;
    var s = 0.0;

    if (d > 0.000001) {
        if (l <= 0.5) {
            s = clamp(d / max(c_max + c_min, 0.000001), 0.0, 1.0);
        } else {
            s = clamp(d / max(2.0 - c_max - c_min, 0.000001), 0.0, 1.0);
        }
        if (!hue_lock) {
            var h_raw = 0.0;
            if (c_max == rgb.r) {
                h_raw = (rgb.g - rgb.b) / d;
                if (rgb.g < rgb.b) {
                    h_raw = h_raw + 6.0;
                }
            } else if (c_max == rgb.g) {
                h_raw = (rgb.b - rgb.r) / d + 2.0;
            } else {
                h_raw = (rgb.r - rgb.g) / d + 4.0;
            }
            h = h_raw * 60.0;
        }
    }

    // 3. Hue (HueType=0 relative vs HueType=1 absolute hue lock).
    let h_raw_out = select(h + hsb.x, hsb.x, hue_lock);
    let h_mod = h_raw_out - 360.0 * floor(h_raw_out / 360.0);

    // 4. Multiplicative saturation scale (positive S uses * 5.0 per DxLib 0x57218f).
    let s_norm = clamp(hsb.y / 255.0, -1.0, 1.0);
    let s_mult = select(max(1.0 + s_norm, 0.0), 1.0 + s_norm * 5.0, s_norm > 0.0);
    let s_out = clamp(s * s_mult, 0.0, 1.0);

    // 5. HSL -> RGB.
    let c = (1.0 - abs(2.0 * l - 1.0)) * s_out;
    let hp = h_mod / 60.0;
    let hp_mod2 = hp - 2.0 * floor(hp * 0.5);
    let x = c * (1.0 - abs(hp_mod2 - 1.0));
    let m = l - 0.5 * c;

    var rgb1 = vec3<f32>(0.0, 0.0, 0.0);
    if (hp < 1.0) {
        rgb1 = vec3<f32>(c, x, 0.0);
    } else if (hp < 2.0) {
        rgb1 = vec3<f32>(x, c, 0.0);
    } else if (hp < 3.0) {
        rgb1 = vec3<f32>(0.0, c, x);
    } else if (hp < 4.0) {
        rgb1 = vec3<f32>(0.0, x, c);
    } else if (hp < 5.0) {
        rgb1 = vec3<f32>(x, 0.0, c);
    } else {
        rgb1 = vec3<f32>(c, 0.0, x);
    }
    return clamp(rgb1 + vec3<f32>(m, m, m), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn sample_primary_blurred(uv: vec2<f32>, blur_amt: f32, texel_scale: f32) -> vec4<f32> {
    if (blur_amt < 0.5) {
        return textureSampleLevel(primary_tex, post_sampler, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0);
    }
    let amt = clamp(blur_amt, 1.0, 16.0);
    let tex_size = vec2<f32>(textureDimensions(primary_tex));
    let scale = max(texel_scale, 1.0);
    let base_texel = vec2<f32>(1.0, 1.0) / max(tex_size, vec2<f32>(1.0, 1.0));
    let texel = base_texel * scale;
    let uv_lo = 0.5 * base_texel;
    let uv_hi = vec2<f32>(1.0, 1.0) - 0.5 * base_texel;

    let strength = amt * (amt + 1.0) / 10.0;
    let sigma_px = 2.0 * sqrt(strength);
    let inv_two_sigma2 = 0.5 / max(sigma_px * sigma_px, 0.25);

    let radius: i32 = select(4, 5, amt >= 8.0);
    let step_px = max(1.0, (2.2 * sigma_px) / f32(radius));

    var accum = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    var weight_sum = 0.0;
    for (var iy: i32 = -5; iy <= 5; iy = iy + 1) {
        if (iy < -radius || iy > radius) {
            continue;
        }
        let dy_px = f32(iy) * step_px;
        let wy = exp(-dy_px * dy_px * inv_two_sigma2);
        for (var ix: i32 = -5; ix <= 5; ix = ix + 1) {
            if (ix < -radius || ix > radius) {
                continue;
            }
            let dx_px = f32(ix) * step_px;
            let w = wy * exp(-dx_px * dx_px * inv_two_sigma2);
            let sample_uv = clamp(uv + vec2<f32>(dx_px, dy_px) * texel, uv_lo, uv_hi);
            accum = accum + textureSampleLevel(primary_tex, post_sampler, sample_uv, 0.0) * w;
            weight_sum = weight_sum + w;
        }
    }
    return accum / max(weight_sum, 0.00001);
}

@fragment
fn fs_screen_tone(in: FullscreenOut) -> @location(0) vec4<f32> {
    let color = textureSample(primary_tex, post_sampler, in.uv);
    let tone = post.tone_rgb.rgb;
    let dark_scale = clamp(vec3<f32>(1.0) + min(tone, vec3<f32>(0.0)), vec3<f32>(0.0), vec3<f32>(1.0));
    let darkened = color.rgb * dark_scale;
    let lit = clamp(darkened + max(tone, vec3<f32>(0.0)), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(lit, color.a);
}

@fragment
fn fs_screen_flash(in: FullscreenOut) -> @location(0) vec4<f32> {
    let color = textureSample(primary_tex, post_sampler, in.uv);
    let blended = mix(color.rgb, post.flash_rgba.rgb, post.flash_rgba.a);
    return vec4<f32>(blended, color.a);
}

@fragment
fn fs_screen_hsb(in: FullscreenOut) -> @location(0) vec4<f32> {
    let color = sample_primary_blurred(in.uv, post.params.x, post.params.y);
    if (post.hsb.w > 0.5) {
        let hue_lock = post.hsb.w > 1.5;
        let filtered = apply_hsb(color.rgb, post.hsb.xyz, hue_lock);
        return vec4<f32>(filtered, color.a);
    }
    return color;
}

@fragment
fn fs_zoom_blit(in: FullscreenOut) -> @location(0) vec4<f32> {
    if (post.params.w <= 0.0) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let factor = post.params.w;
    let center = post.zoom_shake.xy;
    let shake = post.zoom_shake.zw;
    let shifted = in.uv - shake;
    let src_uv = (shifted - center) / factor + center;
    let sampled = sample_primary_blurred(src_uv, post.params.x, post.params.y);
    let in_bounds = src_uv.x >= 0.0 && src_uv.x <= 1.0 && src_uv.y >= 0.0 && src_uv.y <= 1.0;
    if (!in_bounds) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    if (post.hsb.w > 0.5 && sampled.a > 0.0001) {
        let hue_lock = post.hsb.w > 1.5;
        let unpremul = sampled.rgb / sampled.a;
        let filtered = apply_hsb(unpremul, post.hsb.xyz, hue_lock);
        return vec4<f32>(filtered * sampled.a, sampled.a);
    }
    return sampled;
}

@fragment
fn fs_transition_fade(in: FullscreenOut) -> @location(0) vec4<f32> {
    let current_sample = textureSample(primary_tex, post_sampler, in.uv);
    let captured = textureSample(secondary_tex, post_sampler, in.uv);
    let dest_rgb = select(current_sample.rgb, vec3<f32>(0.0, 0.0, 0.0), post.params.z > 0.5);
    let out_rgb = mix(dest_rgb, captured.rgb, post.params.x);
    return vec4<f32>(out_rgb, 1.0);
}

@fragment
fn fs_transition_mask(in: FullscreenOut) -> @location(0) vec4<f32> {
    let current_sample = textureSample(primary_tex, post_sampler, in.uv);
    let captured = textureSample(secondary_tex, post_sampler, in.uv);
    // GamePro 760720/73A587 uses RED channel as transition mask alpha.
    let mask_r = textureSample(mask_tex, post_sampler, in.uv).r;
    let alpha = clamp((mask_r + post.params.y) * 4.0, 0.0, 1.0);
    let dest_rgb = select(current_sample.rgb, vec3<f32>(0.0, 0.0, 0.0), post.params.z > 0.5);
    let out_rgb = mix(dest_rgb, captured.rgb, alpha);
    return vec4<f32>(out_rgb, 1.0);
}
