// Instanced 2D quad shader for WOLF RPG Editor compositing.
// Supports arbitrary 4-corner / rotated / mirrored quads, screen mask clipping,
// Normal / Add / Sub / Multiply blend pipelines, two-pass DxLib negative + positive RGB tint,
// and blue-channel ScreenMask composition (`290` `0x53`/`0x63`).
//
// Per-picture `290[pic]` conversion filters (`0x150..0x180`, `0x1A0`) are pre-baked into
// cached GPU textures by `WgpuCompositor` using `post.wgsl` (1-tap color ops + separable
// 2-pass 1D Gaussian blur), so all filtered quads sample their baked texture in 1 tap here!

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
}

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) screen_uv: vec2<f32>,
    @location(2) neg_tint_opacity: vec4<f32>,
    @location(3) pos_tint_mask: vec4<f32>,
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
    return out;
}

@fragment
fn fs_normal_fast(in: Varyings) -> @location(0) vec4<f32> {
    // Fast path for unmasked BlendMode::Normal quads (including pre-baked filtered pictures!):
    // single texture sample, avoids mask_tex fetch and discard (preserves Early-Z).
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
    let s = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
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
    let s = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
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
    let s = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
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
    let s = textureSampleLevel(src_tex, src_sampler, in.uv, 0.0);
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
