// Full-screen post-processing shaders: screen tone, screen flash, scene zoom blit,
// fade transition, and IDA-verified tr_ink mask transition (`saturate((mask + offset) * 4)`).

struct PostUniforms {
    tone_rgb: vec4<f32>,
    flash_rgba: vec4<f32>,
    // x = opacity (0..1), y = tr_ink offset, z = black_backdrop (0 or 1), w = zoom_factor
    params: vec4<f32>,
    // xy = zoom center (0..1 UV), zw = screen shake (normalized UV)
    zoom_shake: vec4<f32>,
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
