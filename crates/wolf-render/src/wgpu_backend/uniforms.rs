//! GPU uniform and instance vertex buffer layouts (`quad.wgsl` and `post.wgsl`).

use crate::filter::gaussian_weights;
use wolf_core::render_scene::{DrawQuad, QuadGeometry};

/// Per-scene uniform buffer uploaded to `@group(0) @binding(0)` in `quad.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SceneUniforms {
    pub viewport: [f32; 2],
    pub camera: [f32; 2],
    pub shake: [f32; 2],
    pub flags: u32,
    pub _pad: u32,
}

/// Per-quad instance buffer element matching `QuadInstance` in `quad.wgsl` (80 bytes).
///
/// Per-picture conversion filters (`290[pic]` `0x150..0x180`, `0x1A0`) are pre-baked into
/// cached GPU textures by [`super::WgpuCompositor`], keeping quad instances compact and allowing
/// filtered unmasked `Normal` quads to execute on `fs_normal_fast` (1 texture fetch/pixel).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct QuadInstance {
    pub c0: [f32; 2],
    pub c1: [f32; 2],
    pub c2: [f32; 2],
    pub c3: [f32; 2],
    pub uv_rect: [f32; 4],
    pub neg_tint_opacity: [f32; 4],
    pub pos_tint_mask: [f32; 4],
}

impl QuadInstance {
    /// Converts a [`DrawQuad`] into GPU instance vertex data.
    pub fn from_draw_quad(quad: &DrawQuad) -> Self {
        Self::from_draw_quad_geometry(quad, quad.geometry)
    }

    /// Converts a [`DrawQuad`] with an already-transformed [`QuadGeometry`] into GPU instance data.
    pub fn from_draw_quad_geometry(quad: &DrawQuad, geometry: QuadGeometry) -> Self {
        let corners = geometry.to_corners(quad.rotation);
        let neg = quad.negative_tint_factors();
        let pos = quad.positive_tint_factors();
        Self {
            c0: corners[0],
            c1: corners[1],
            c2: corners[2],
            c3: corners[3],
            uv_rect: quad.uv.as_array(),
            neg_tint_opacity: [neg[0], neg[1], neg[2], f32::from(quad.opacity) / 255.0],
            pos_tint_mask: [pos[0], pos[1], pos[2], if quad.masked { 1.0 } else { 0.0 }],
        }
    }
}

/// Packs IDA-verified GamePro `8F6B20` normalized Gaussian weights (`0..16`) into four `vec4<f32>` chunks.
fn pack_gaussian_weights(radius: u8) -> (usize, [[f32; 4]; 4]) {
    let (count, w) = gaussian_weights(radius);
    let packed = [
        [w[0], w[1], w[2], w[3]],
        [w[4], w[5], w[6], w[7]],
        [w[8], w[9], w[10], w[11]],
        [w[12], w[13], w[14], w[15]],
    ];
    (count, packed)
}

/// Full-screen post-processing & GPU filter baking uniform buffer matching `PostUniforms` in `post.wgsl` (144 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PostUniforms {
    pub tone_rgb: [f32; 4],
    pub flash_rgba: [f32; 4],
    /// Transition: `[opacity, tr_ink_offset, black_backdrop, 0.0]`
    /// Separable 1D blur: `[tap_count, texel_scale, axis_x, axis_y]`
    pub params: [f32; 4],
    /// For `fs_filter_color` Level mode (`hsb[3] == 4.0`): normalized `[min, max, after_min, after_max]`.
    pub zoom_shake: [f32; 4],
    /// `[hue_deg, sat_delta, light_delta, mode]` (`0=off, 1=rel HSB, 2=abs HSB, 3=invert, 4=level`).
    pub hsb: [f32; 4],
    /// Precomputed GamePro `8F6B20` normalized Gaussian weights (`0..16`).
    pub blur_weights: [[f32; 4]; 4],
}

impl PostUniforms {
    /// Zeroed identity uniforms.
    pub const ZERO: Self = Self {
        tone_rgb: [0.0; 4],
        flash_rgba: [0.0; 4],
        params: [0.0; 4],
        zoom_shake: [0.0; 4],
        hsb: [0.0; 4],
        blur_weights: [[0.0; 4]; 4],
    };

    /// Uniforms for a 1-tap `fs_filter_color` HSB pass (`hue_lock == false`: relative, `true`: colorize).
    pub fn filter_hsb(hsb: [f32; 3], hue_lock: bool) -> Self {
        Self {
            hsb: [hsb[0], hsb[1], hsb[2], if hue_lock { 2.0 } else { 1.0 }],
            ..Self::ZERO
        }
    }

    /// Uniforms for a 1-tap `fs_filter_color` Color Invert (`0x180`) pass.
    pub const fn filter_invert() -> Self {
        Self {
            hsb: [0.0, 0.0, 0.0, 3.0],
            ..Self::ZERO
        }
    }

    /// Uniforms for a 1-tap `fs_filter_color` Level Correction (`0x1A0`) pass.
    pub fn filter_level(level: [u8; 4]) -> Self {
        Self {
            zoom_shake: [
                f32::from(level[0]) / 255.0,
                f32::from(level[1]) / 255.0,
                f32::from(level[2]) / 255.0,
                f32::from(level[3]) / 255.0,
            ],
            hsb: [0.0, 0.0, 0.0, 4.0],
            ..Self::ZERO
        }
    }

    /// Uniforms for a separable 1D Gaussian blur pass (`axis = [1.0, 0.0]` for H, `[0.0, 1.0]` for V).
    pub fn blur_1d(radius: u8, texel_scale: u32, axis: [f32; 2]) -> Self {
        Self::blur_1d_with_hsb(radius, texel_scale, axis, [0.0; 3], 0.0)
    }

    /// Uniforms for a separable 1D Gaussian blur pass combined with an optional trailing HSB transform.
    pub fn blur_1d_with_hsb(
        radius: u8,
        texel_scale: u32,
        axis: [f32; 2],
        hsb: [f32; 3],
        hsb_mode: f32,
    ) -> Self {
        let (tap_count, blur_weights) = if radius > 0 {
            pack_gaussian_weights(radius)
        } else {
            (0, [[0.0; 4]; 4])
        };
        Self {
            params: [
                tap_count as f32,
                texel_scale.clamp(1, 4) as f32,
                axis[0],
                axis[1],
            ],
            hsb: [hsb[0], hsb[1], hsb[2], hsb_mode],
            blur_weights,
            ..Self::ZERO
        }
    }
}
