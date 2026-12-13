// Full-screen post-processing & GPU conversion-filter baking shaders:
// - Screen tone, screen flash, fade transition, IDA-verified tr_ink mask transition
// - Separable 1D Gaussian blur matching GamePro `8F6B20` weights (used for per-picture
//   `290[pic] 0x170` texture baking, map blur `290[map] 0xD2`, and screen blur `290[map] 0x122`)
// - Ordered 1-tap conversion color filters (`0x150` HSB Relative, `0x160` HSB Absolute/Colorize,
//   `0x180` Color Invert, `0x1A0` Level Correction) for GPU texture baking.

struct PostUniforms {
    tone_rgb: vec4<f32>,
    flash_rgba: vec4<f32>,
    // Screen transitions: x = opacity (0..1), y = tr_ink offset, z = black_backdrop (0/1), w = unused
    // Separable 1D blur / HSB passes: x = tap_count (0/1 = no blur, 4/8/16), y = texel_scale (1..=4),
    //                                 z = axis_x (1.0 for H, 0.0 for V), w = axis_y (0.0 for H, 1.0 for V)
    params: vec4<f32>,
    // For fs_filter_color mode 4 (Level): normalized [min, max, after_min, after_max] in 0..=1.
    zoom_shake: vec4<f32>,
    // xyz = [hue_deg, sat_delta, bright_delta],
    // w = mode (0 = off, 1 = relative HSB, 2 = hue-lock HSB, 3 = invert, 4 = level)
    hsb: vec4<f32>,
    // Precomputed IDA-verified GamePro 8F6B20 normalized Gaussian weights[0..16] (zero exp() in shader).
    blur_weights: array<vec4<f32>, 4>,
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

fn apply_level(rgb_in: vec3<f32>, level: vec4<f32>) -> vec3<f32> {
    let rgb = clamp(rgb_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let min_in = level.x;
    let max_in = level.y;
    let after_min = level.z;
    let after_max = level.w;
    let denom = max(max_in - min_in, 0.000001);
    let t = clamp(
        (rgb - vec3<f32>(min_in, min_in, min_in)) / vec3<f32>(denom, denom, denom),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
    let out_span = after_max - after_min;
    return clamp(
        vec3<f32>(after_min, after_min, after_min) + vec3<f32>(out_span, out_span, out_span) * t,
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
}

fn blur_weight(idx: u32) -> f32 {
    let chunk = post.blur_weights[idx >> 2u];
    switch idx & 3u {
        case 0u: { return chunk.x; }
        case 1u: { return chunk.y; }
        case 2u: { return chunk.z; }
        default: { return chunk.w; }
    }
}

fn sample_primary_blur_1d(uv: vec2<f32>, tap_count: u32, texel_scale: f32, axis: vec2<f32>) -> vec4<f32> {
    let clamped_uv = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    if (tap_count <= 1u) {
        return textureSampleLevel(primary_tex, post_sampler, clamped_uv, 0.0);
    }
    let tex_size = vec2<f32>(textureDimensions(primary_tex));
    let base_texel = vec2<f32>(1.0, 1.0) / max(tex_size, vec2<f32>(1.0, 1.0));
    let step_uv = axis * base_texel;
    let uv_lo = 0.5 * base_texel;
    let uv_hi = vec2<f32>(1.0, 1.0) - 0.5 * base_texel;

    var accum = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv, uv_lo, uv_hi), 0.0) * blur_weight(0u);
    let max_taps = min(tap_count, 16u);

    if (texel_scale <= 1.5) {
        // Scale 1x: DxLib 8F6B20 pairs adjacent taps `(2*k - 1)` and `(2*k)` with 0.5/0.5 weights,
        // which a single hardware linear-filtered fetch at offset `±(2*k - 0.5)` evaluates identically.
        for (var k: u32 = 1u; k < 16u; k = k + 1u) {
            if (k >= max_taps) {
                break;
            }
            let w = blur_weight(k);
            let offset = (f32(k) * 2.0 - 0.5) * step_uv;
            let s_pos = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv + offset, uv_lo, uv_hi), 0.0);
            let s_neg = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv - offset, uv_lo, uv_hi), 0.0);
            accum = accum + (s_pos + s_neg) * w;
        }
    } else {
        // HiDPI (`render_scale >= 2`): evaluate paired offsets `(2*k - 1)*scale` and `(2*k)*scale`
        // directly so logical pixel blocks match `filter.rs::blur_rgba_region_scaled` without seams.
        let s_step = step_uv * texel_scale;
        for (var k: u32 = 1u; k < 16u; k = k + 1u) {
            if (k >= max_taps) {
                break;
            }
            let half_w = blur_weight(k) * 0.5;
            let d0 = f32(k * 2u - 1u) * s_step;
            let d1 = f32(k * 2u) * s_step;
            let sp0 = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv + d0, uv_lo, uv_hi), 0.0);
            let sp1 = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv + d1, uv_lo, uv_hi), 0.0);
            let sn0 = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv - d0, uv_lo, uv_hi), 0.0);
            let sn1 = textureSampleLevel(primary_tex, post_sampler, clamp(clamped_uv - d1, uv_lo, uv_hi), 0.0);
            accum = accum + (sp0 + sp1 + sn0 + sn1) * half_w;
        }
    }
    return accum;
}

@fragment
fn fs_blur_1d(in: FullscreenOut) -> @location(0) vec4<f32> {
    let tap_count = u32(max(floor(post.params.x + 0.5), 0.0));
    let texel_scale = max(post.params.y, 1.0);
    let axis = vec2<f32>(post.params.z, post.params.w);
    return sample_primary_blur_1d(in.uv, tap_count, texel_scale, axis);
}

@fragment
fn fs_filter_color(in: FullscreenOut) -> @location(0) vec4<f32> {
    let s = textureSampleLevel(primary_tex, post_sampler, in.uv, 0.0);
    if (s.a <= 0.0001) {
        return s;
    }
    let mode = u32(max(floor(post.hsb.w + 0.5), 0.0));
    var rgb = s.rgb;
    if (mode == 1u) {
        rgb = apply_hsb(rgb, post.hsb.xyz, false);
    } else if (mode == 2u) {
        rgb = apply_hsb(rgb, post.hsb.xyz, true);
    } else if (mode == 3u) {
        rgb = vec3<f32>(1.0, 1.0, 1.0) - clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    } else if (mode == 4u) {
        rgb = apply_level(rgb, post.zoom_shake);
    }
    return vec4<f32>(rgb, s.a);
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
    let tap_count = u32(max(floor(post.params.x + 0.5), 0.0));
    let texel_scale = max(post.params.y, 1.0);
    let axis = vec2<f32>(post.params.z, post.params.w);
    let color = sample_primary_blur_1d(in.uv, tap_count, texel_scale, axis);
    if (post.hsb.w > 0.5) {
        let hue_lock = post.hsb.w > 1.5;
        let filtered = apply_hsb(color.rgb, post.hsb.xyz, hue_lock);
        return vec4<f32>(filtered, color.a);
    }
    return color;
}

@fragment
fn fs_zoom_blit(in: FullscreenOut) -> @location(0) vec4<f32> {
    let tap_count = u32(max(floor(post.params.x + 0.5), 0.0));
    let texel_scale = max(post.params.y, 1.0);
    let axis = vec2<f32>(post.params.z, post.params.w);
    let sampled = sample_primary_blur_1d(in.uv, tap_count, texel_scale, axis);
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
