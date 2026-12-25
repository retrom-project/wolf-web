//! Pixel blending, screen tone/flash/HSB, screen mask evaluation, and transitions for software rendering.

use super::rasterize::{RasterStyle, rasterize_axis_aligned};
use super::surface::{SoftwareSurface, SoftwareTextureStore};
use crate::RenderError;
use crate::filter::apply_hsb_rgba_slice_mode;
use wolf_core::render_scene::{
    BlendMode, ScreenFlash, ScreenMaskOp, TransitionKind, TransitionState,
};

/// Exact IDA-verified byte-space DxLib two-pass tint & blend equation (`99FA9D`/`99FDD1`/`9A1A1E`).
///
/// Pass 1 modulates `source` by negative tint `(255 + tint.min(0)).clamp(0, 255) / 255` and
/// blends into `destination` using `mode`.
/// Pass 2 adds raw `source * alpha * tint.max(0) / 65025` regardless of `mode`.
#[inline]
pub fn tinted_channel(destination: u8, source: u8, alpha: u32, mode: BlendMode, tint: i16) -> u8 {
    let tint = i32::from(tint);
    let base = u32::from(source) * (255 + tint.min(0)).clamp(0, 255) as u32 / 255;
    let first = match mode {
        BlendMode::Sub => u32::from(destination).saturating_sub((base * alpha + 127) / 255),
        BlendMode::Add => (u32::from(destination) + (base * alpha + 127) / 255).min(255),
        BlendMode::Multiply => {
            (u32::from(destination) * (255 * (255 - alpha) + base * alpha) + 32512) / 65025
        }
        BlendMode::Normal => (base * alpha + u32::from(destination) * (255 - alpha) + 127) / 255,
    };
    let positive = (u64::from(source) * u64::from(alpha) * tint.max(0) as u64 + 32512) / 65025;
    (u64::from(first) + positive).min(255) as u8
}

/// Applies IDA-verified screen tone (`151` / `native_media/screen.rs:77-87`) in place.
pub fn apply_screen_tone(surface: &mut SoftwareSurface, tone: [i16; 4]) {
    if tone[0] == 0 && tone[1] == 0 && tone[2] == 0 {
        return;
    }
    let tables: [[u8; 256]; 3] = std::array::from_fn(|c| {
        std::array::from_fn(|value| {
            let t = i32::from(tone[c]);
            let dark = (value as i32 * (255 + t.min(0)).clamp(0, 255) + 127) / 255;
            (dark + t.max(0)).clamp(0, 255) as u8
        })
    });
    for pixel in surface.rgba.as_chunks_mut::<4>().0 {
        for (c, channel) in pixel[..3].iter_mut().enumerate() {
            *channel = tables[c][*channel as usize];
        }
    }
}

/// Applies IDA-verified screen flash (`A41408..A414D6`) in place.
pub fn apply_screen_flash(surface: &mut SoftwareSurface, flash: ScreenFlash) {
    if flash.alpha == 0 {
        return;
    }
    let alpha = i32::from(flash.alpha);
    for pixel in surface.rgba.as_chunks_mut::<4>().0 {
        for (c, channel) in pixel[..3].iter_mut().enumerate() {
            *channel =
                ((i32::from(*channel) * (255 - alpha) + i32::from(flash.rgb[c]) * alpha + 127)
                    / 255) as u8;
        }
    }
}

/// Applies WOLF/DxLib HSB filter (`290` `0xB2`/`0xC2`/`0x102`/`0x112`) in place across `surface`.
pub fn apply_hsb_surface_mode(surface: &mut SoftwareSurface, hsb: [f32; 3], hue_lock: bool) {
    apply_hsb_rgba_slice_mode(&mut surface.rgba, hsb, hue_lock);
}

/// Applies relative (`HueType=0`) WOLF/DxLib HSB filter in place across `surface`.
pub fn apply_hsb_surface(surface: &mut SoftwareSurface, hsb: [f32; 3]) {
    apply_hsb_surface_mode(surface, hsb, false);
}

/// Evaluates [`ScreenMaskOp`] commands into a binary byte mask buffer (`0` = drawable, `255` = clipped).
///
/// Matches GamePro `78AE8D`/`78AF20`: reads the BLUE channel (`pixel[2]`) of mask images.
pub fn build_screen_mask(
    width: u32,
    height: u32,
    ops: &[ScreenMaskOp],
    store: &SoftwareTextureStore,
) -> Result<Option<Vec<u8>>, RenderError> {
    build_screen_mask_scaled(width, height, 1, ops, store)
}

/// Evaluates [`ScreenMaskOp`] commands into a backing mask buffer scaled by `render_scale`.
pub fn build_screen_mask_scaled(
    width: u32,
    height: u32,
    render_scale: u32,
    ops: &[ScreenMaskOp],
    store: &SoftwareTextureStore,
) -> Result<Option<Vec<u8>>, RenderError> {
    if ops.is_empty() {
        return Ok(None);
    }
    let scale = i64::from(render_scale.clamp(1, 4));
    let mut mask = vec![0u8; width as usize * height as usize];
    for op in ops {
        match op {
            ScreenMaskOp::Clear => mask.fill(0),
            ScreenMaskOp::Fill => mask.fill(255),
            ScreenMaskOp::AndImage {
                texture,
                x,
                y,
                centered,
            }
            | ScreenMaskOp::OrImage {
                texture,
                x,
                y,
                centered,
            } => {
                let is_and = matches!(op, ScreenMaskOp::AndImage { .. });
                let tex = store.resolve(texture)?;
                let ox = (i64::from(*x)
                    - if *centered {
                        i64::from(tex.width / 2)
                    } else {
                        0
                    })
                    * scale;
                let oy = (i64::from(*y)
                    - if *centered {
                        i64::from(tex.height / 2)
                    } else {
                        0
                    })
                    * scale;
                let dw = i64::from(tex.width) * scale;
                let dh = i64::from(tex.height) * scale;
                for py in 0..dh {
                    let dy = oy + py;
                    if dy < 0 || dy >= i64::from(height) {
                        continue;
                    }
                    let sy = (py / scale).min(i64::from(tex.height - 1)) as u32;
                    for px in 0..dw {
                        let dx = ox + px;
                        if dx < 0 || dx >= i64::from(width) {
                            continue;
                        }
                        let sx = (px / scale).min(i64::from(tex.width - 1)) as u32;
                        let value = tex.pixel(sx, sy)[2];
                        let dst = &mut mask[dy as usize * width as usize + dx as usize];
                        if is_and {
                            *dst &= value;
                        } else {
                            *dst |= value;
                        }
                    }
                }
            }
        }
    }
    Ok(Some(mask))
}

pub(super) fn apply_transition(
    target: &mut SoftwareSurface,
    transition: &TransitionState,
    store: &SoftwareTextureStore,
) -> Result<(), RenderError> {
    if transition.black_backdrop {
        for pixel in target.rgba.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
    let captured = store.resolve(&transition.captured)?;
    match &transition.kind {
        TransitionKind::Fade => {
            let style = RasterStyle::plain(u32::from(transition.opacity));
            rasterize_axis_aligned(
                target,
                &captured,
                [0, 0, captured.width, captured.height],
                [0, 0, target.width as i32, target.height as i32],
                &style,
            );
        }
        TransitionKind::Mask { texture } => {
            let mask = store.resolve(texture)?;
            let (tw, th) = (target.width, target.height);
            let (mw, mh) = (mask.width, mask.height);
            let (cw, ch) = (captured.width, captured.height);
            for y in 0..th {
                let my = ((u64::from(y) * 2 + 1) * u64::from(mh) / (u64::from(th) * 2))
                    .min(u64::from(mh - 1)) as u32;
                let cy = ((u64::from(y) * 2 + 1) * u64::from(ch) / (u64::from(th) * 2))
                    .min(u64::from(ch - 1)) as u32;
                for x in 0..tw {
                    let mx = ((u64::from(x) * 2 + 1) * u64::from(mw) / (u64::from(tw) * 2))
                        .min(u64::from(mw - 1)) as u32;
                    let cx = ((u64::from(x) * 2 + 1) * u64::from(cw) / (u64::from(tw) * 2))
                        .min(u64::from(cw - 1)) as u32;
                    let mask_red = mask.pixel(mx, my)[0];
                    let alpha =
                        TransitionState::evaluate_mask_alpha(mask_red, transition.ink_offset);
                    let old_px = captured.pixel(cx, cy);
                    let at = (y as usize * tw as usize + x as usize) * 4;
                    let dst = &mut target.rgba[at..at + 4];
                    for c in 0..3 {
                        let old = f32::from(old_px[c]);
                        let new = f32::from(dst[c]);
                        dst[c] = (old * alpha + new * (1.0 - alpha))
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                    dst[3] = 255;
                }
            }
        }
    }
    Ok(())
}

#[inline]
pub(super) fn blend_pixel(
    dst: &mut [u8],
    src: [u8; 4],
    opacity: u32,
    mode: BlendMode,
    tint: [i16; 3],
) {
    let alpha = (u32::from(src[3]) * opacity + 127) / 255;
    if alpha == 0 {
        return;
    }
    let da = u32::from(dst[3]);
    if da == 255 {
        for c in 0..3 {
            dst[c] = tinted_channel(dst[c], src[c], alpha, mode, tint[c]);
        }
        return;
    }
    // Straight-alpha Porter-Duff compositing onto a non-opaque buffer (e.g. offscreen map layer
    // under scene_zoom / screen_shake), matching GamePro / wolf-rs native_scene_render.rs.
    let out = alpha * 255 + da * (255 - alpha);
    if out == 0 {
        return;
    }
    for c in 0..3 {
        let t = i32::from(tint[c]);
        let base = u32::from(src[c]) * (255 + t.min(0)).clamp(0, 255) as u32 / 255;
        let d = u32::from(dst[c]);
        let numerator = match mode {
            BlendMode::Add => base * alpha * 255 + d * da * 255,
            BlendMode::Sub => (d * da * 255).saturating_sub(base * alpha * 255),
            BlendMode::Multiply => (base * d / 255) * alpha * 255 + d * da * (255 - alpha),
            BlendMode::Normal => base * alpha * 255 + d * da * (255 - alpha),
        };
        let first = ((numerator + out / 2) / out).min(255);
        let positive = (u64::from(src[c]) * u64::from(alpha) * t.max(0) as u64 + 32512) / 65025;
        dst[c] = (u64::from(first) + positive).min(255) as u8;
    }
    dst[3] = ((out + 127) / 255) as u8;
}
