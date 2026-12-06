// Full-screen post-processing shaders: screen tone, screen flash, scene zoom blit + map HSB,
// full-screen HSB (`290` `0x102`/`0x112`), fade transition, and IDA-verified tr_ink mask
// transition (`saturate((mask + offset) * 4)`).

struct PostUniforms {
    tone_rgb: vec4<f32>,
    flash_rgba: vec4<f32>,
    // x = opacity (0..1), y = tr_ink offset, z = black_backdrop (0 or 1), w = zoom_factor
    params: vec4<f32>,
    // xy = zoom center (0..1 UV), zw = screen shake (normalized UV)
    zoom_shake: vec4<f32>,
    // xyz = [hue_deg (-180..=180), sat_delta (-255..=255), light_delta (-255..=255)], w = active (>0.5)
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

fn apply_hsb(rgb_in: vec3<f32>, hsb: vec3<f32>) -> vec3<f32> {
    let rgb = clamp(rgb_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let c_max = max(rgb.r, max(rgb.g, rgb.b));
    let c_min = min(rgb.r, min(rgb.g, rgb.b));
    let d = c_max - c_min;
    var l = 0.5 * (c_max + c_min);
    var h = 0.0;
    var s = 0.0;

    if (d > 0.000001) {
        let denom = 1.0 - abs(2.0 * l - 1.0);
        if (denom > 0.000001) {
            s = clamp(d / denom, 0.0, 1.0);
        }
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

    let h_shifted = h + hsb.x;
    let h_mod = h_shifted - 360.0 * floor(h_shifted / 360.0);

    let s_delta = clamp(hsb.y / 255.0, -1.0, 1.0);
    if (s_delta < 0.0) {
        s = s * max(1.0 + s_delta, 0.0);
    } else if (s > 0.00001) {
        s = min(s + s_delta, 1.0);
    }

    let l_delta = clamp(hsb.z / 255.0, -1.0, 1.0);
    if (l_delta < 0.0) {
        l = l * max(1.0 + l_delta, 0.0);
    } else {
        l = l + (1.0 - l) * l_delta;
    }

    let c = (1.0 - abs(2.0 * l - 1.0)) * s;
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
    let color = textureSample(primary_tex, post_sampler, in.uv);
    let filtered = apply_hsb(color.rgb, post.hsb.xyz);
    return vec4<f32>(filtered, color.a);
}

@fragment
fn fs_zoom_blit(in: FullscreenOut) -> @location(0) vec4<f32> {
    let factor = max(post.params.w, 0.0001);
    let center = post.zoom_shake.xy;
    let shake = post.zoom_shake.zw;
    let shifted = in.uv - shake;
    let src_uv = (shifted - center) / factor + center;
    let sampled = textureSample(primary_tex, post_sampler, clamp(src_uv, vec2<f32>(0.0), vec2<f32>(1.0)));
    let in_bounds = src_uv.x >= 0.0 && src_uv.x <= 1.0 && src_uv.y >= 0.0 && src_uv.y <= 1.0;
    if (!in_bounds) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    if (post.hsb.w > 0.5 && sampled.a > 0.0001) {
        let unpremul = sampled.rgb / sampled.a;
        let filtered = apply_hsb(unpremul, post.hsb.xyz);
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
