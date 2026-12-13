// Instanced 2D quad shader for WOLF RPG Editor compositing.
// Supports arbitrary 4-corner / rotated / mirrored quads, screen mask clipping,
// Normal / Add / Sub / Multiply blend pipelines, two-pass DxLib negative + positive RGB tint,
// per-quad HSB (`290` `0x150`/`0x160`), bounded Gaussian blur (`290` `0x170`),
// Color Invert (`290` `0x180`), Level Correction (`290` `0x1A0`),
// and blue-channel ScreenMask composition (`290` `0x53`/`0x63`).

struct SceneUniforms {
    viewport: vec2<f32>,
    camera: vec2<f32>,
    shake: vec2<f32>,
    flags: u32,
    _pad: u32,
}

@group(0) @binding(0) var<uniform> scene: SceneUniforms;
@group(0) @binding(1) var mask_tex: texture_2d<f32>;
@group(0) @binding(2) var mask_sampler: sampler;

@group(1) @binding(0) var src_tex: texture_2d<f32>;
@group(1) @binding(1) var src_sampler: sampler;

struct QuadInstance {
    @location(0) c0: vec2<f32>,
    @location(1) c1: vec2<f32>,
    @location(2) c2: vec2<f32>,
    @location(3) c3: vec2<f32>,
    @location(4) uv_rect: vec4<f32>,
    @location(5) neg_tint_opacity: vec4<f32>,
    @location(6) pos_tint_mask: vec4<f32>,
    // [hue_deg (-180..=180), sat_delta (-255..=255), light_delta (-255..=255), packed_flags]
    // packed_flags = blur_radius(0..=16) | (hue_lock ? 32 : 0) | (invert ? 64 : 0) | (has_level ? 128 : 0)
    @location(7) filter_hsb_blur: vec4<f32>,
    // Normalized [min, max, after_min, after_max] in 0.0..=1.0 for 290[pic] 0x1A0 Level Correction.
    @location(8) filter_level: vec4<f32>,
}

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) screen_uv: vec2<f32>,
    @location(2) neg_tint_opacity: vec4<f32>,
    @location(3) pos_tint_mask: vec4<f32>,
    @location(4) uv_bounds: vec4<f32>,
    @location(5) filter_hsb_blur: vec4<f32>,
    @location(6) filter_level: vec4<f32>,
}

@vertex
fn vs_main(inst: QuadInstance, @builtin(vertex_index) vertex: u32) -> Varyings {
    // Two triangles covering (TL=0, TR=1, BL=3) and (BL=3, TR=1, BR=2).
    var pos: vec2<f32>;
    var local_uv: vec2<f32>;
    switch vertex {
        case 0u: {
            pos = inst.c0;
            local_uv = vec2<f32>(0.0, 0.0);
        }
        case 1u, 4u: {
            pos = inst.c1;
            local_uv = vec2<f32>(1.0, 0.0);
        }
        case 2u, 3u: {
            pos = inst.c3;
            local_uv = vec2<f32>(0.0, 1.0);
        }
        default: {
            pos = inst.c2;
            local_uv = vec2<f32>(1.0, 1.0);
        }
    }

    let screen_uv = pos / max(scene.viewport, vec2<f32>(1.0, 1.0));
    var out: Varyings;
    out.position = vec4<f32>(screen_uv.x * 2.0 - 1.0, 1.0 - screen_uv.y * 2.0, 0.0, 1.0);
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, local_uv);
    out.screen_uv = screen_uv;
    out.neg_tint_opacity = inst.neg_tint_opacity;
    out.pos_tint_mask = inst.pos_tint_mask;
    out.uv_bounds = inst.uv_rect;
    out.filter_hsb_blur = inst.filter_hsb_blur;
    out.filter_level = inst.filter_level;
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

fn apply_color_filters(
    s_in: vec4<f32>,
    hsb: vec3<f32>,
    has_hsb: bool,
    hue_lock: bool,
    has_level: bool,
    level: vec4<f32>,
    invert: bool,
) -> vec4<f32> {
    if (s_in.a <= 0.0001) {
        return s_in;
    }
    var rgb = s_in.rgb;
    if (has_hsb) {
        rgb = apply_hsb(rgb, hsb, hue_lock);
    }
    if (has_level) {
        rgb = apply_level(rgb, level);
    }
    if (invert) {
        rgb = vec3<f32>(1.0, 1.0, 1.0) - clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    }
    return vec4<f32>(rgb, s_in.a);
}

fn sample_filtered(in: Varyings) -> vec4<f32> {
    let flags_u = u32(max(floor(in.filter_hsb_blur.w + 0.5), 0.0));
    let blur_amt = f32(flags_u & 31u);
    let hue_lock = (flags_u & 32u) != 0u;
    let invert = (flags_u & 64u) != 0u;
    let has_level = (flags_u & 128u) != 0u;
    let hsb = in.filter_hsb_blur.xyz;
    let has_hsb = hue_lock || abs(hsb.x) >= 0.0001 || abs(hsb.y) >= 0.0001 || abs(hsb.z) >= 0.0001;
    let has_color = has_hsb || has_level || invert;

    if (blur_amt < 0.5) {
        var s = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
        if (has_color) {
            s = apply_color_filters(s, hsb, has_hsb, hue_lock, has_level, in.filter_level, invert);
        }
        return s;
    }

    let amt = clamp(blur_amt, 1.0, 16.0);
    let tex_size = vec2<f32>(textureDimensions(src_tex));
    let texel = vec2<f32>(1.0, 1.0) / max(tex_size, vec2<f32>(1.0, 1.0));
    let uv_min = min(in.uv_bounds.xy, in.uv_bounds.zw);
    let uv_max = max(in.uv_bounds.xy, in.uv_bounds.zw);
    let uv_lo = min(uv_min + 0.5 * texel, uv_max);
    let uv_hi = max(uv_max - 0.5 * texel, uv_lo);

    // Match GamePro 8F6B20 sigma curve: strength = amt*(amt+1)/10, paired 2px taps -> sigma_px = 2*sqrt(strength).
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
            let sample_uv = clamp(in.uv + vec2<f32>(dx_px, dy_px) * texel, uv_lo, uv_hi);
            var tap = textureSampleLevel(src_tex, src_sampler, sample_uv, 0.0);
            if (has_color) {
                tap = apply_color_filters(tap, hsb, has_hsb, hue_lock, has_level, in.filter_level, invert);
            }
            accum = accum + tap * w;
            weight_sum = weight_sum + w;
        }
    }
    return accum / max(weight_sum, 0.00001);
}

@fragment
fn fs_normal_fast(in: Varyings) -> @location(0) vec4<f32> {
    // Fast path for unmasked, unfiltered BlendMode::Normal quads (99%+ of tiles, sprites & UI):
    // avoids mask_tex fetch, discard (preserves Early-Z), HSB math, and Gaussian blur loops.
    let s = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
    return vec4<f32>(s.rgb * in.neg_tint_opacity.rgb, s.a * in.neg_tint_opacity.w);
}

@fragment
fn fs_normal(in: Varyings) -> @location(0) vec4<f32> {
    if (in.pos_tint_mask.w > 0.5) {
        if (textureSampleLevel(mask_tex, mask_sampler, in.screen_uv, 0.0).r > 0.5) {
            discard;
        }
    }
    let s = sample_filtered(in);
    let a = s.a * in.neg_tint_opacity.w;
    let rgb = s.rgb * in.neg_tint_opacity.rgb;
    return vec4<f32>(rgb, a);
}

@fragment
fn fs_add_sub(in: Varyings) -> @location(0) vec4<f32> {
    if (in.pos_tint_mask.w > 0.5) {
        if (textureSampleLevel(mask_tex, mask_sampler, in.screen_uv, 0.0).r > 0.5) {
            discard;
        }
    }
    let s = sample_filtered(in);
    let a = s.a * in.neg_tint_opacity.w;
    let rgb = s.rgb * in.neg_tint_opacity.rgb * a;
    return vec4<f32>(rgb, a);
}

@fragment
fn fs_multiply(in: Varyings) -> @location(0) vec4<f32> {
    if (in.pos_tint_mask.w > 0.5) {
        if (textureSampleLevel(mask_tex, mask_sampler, in.screen_uv, 0.0).r > 0.5) {
            discard;
        }
    }
    let s = sample_filtered(in);
    let a = s.a * in.neg_tint_opacity.w;
    let base_rgb = s.rgb * in.neg_tint_opacity.rgb;
    // Hardware blend is Dst * Src + 0, yielding dst * (1 - a + base * a).
    let factor = mix(vec3<f32>(1.0, 1.0, 1.0), base_rgb, a);
    return vec4<f32>(factor, 1.0);
}

@fragment
fn fs_positive_tint(in: Varyings) -> @location(0) vec4<f32> {
    if (in.pos_tint_mask.w > 0.5) {
        if (textureSampleLevel(mask_tex, mask_sampler, in.screen_uv, 0.0).r > 0.5) {
            discard;
        }
    }
    let s = sample_filtered(in);
    let a = s.a * in.neg_tint_opacity.w;
    // Second pass additive tint: raw source * effective_alpha * positive_tint.
    let add_rgb = s.rgb * a * in.pos_tint_mask.rgb;
    return vec4<f32>(add_rgb, 0.0);
}

@fragment
fn fs_mask_blue(in: Varyings) -> @location(0) vec4<f32> {
    // GamePro 78AE8D/78AF20: ScreenMask AndImage/OrImage reads BLUE channel of mask graphic.
    let b = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0).b;
    return vec4<f32>(b, b, b, 1.0);
}
