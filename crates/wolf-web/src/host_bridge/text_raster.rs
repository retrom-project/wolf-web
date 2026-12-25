//! Rich-text [`DynamicTextOverlay`] rasterization, inline `<ANIME/...>` image slicing, and RGBA blitting.

use std::collections::VecDeque;

use wolf_core::host::{
    Diagnostic, DiagnosticSeverity, ExecutionMode, HostError, push_diagnostic_dedup_deque,
};
use wolf_core::render_scene::{DynamicTextOverlay, DynamicTextRun, DynamicTextRunKind};
use wolf_media::{FontBank, FontSelector, RgbaImage, TextStyle, decode_image};
use wolf_vfs::WolfVfs;

use super::MAX_RETAINED_DIAGNOSTICS;
use crate::error::WebHostError;

pub(super) struct TextOverlayRasterCtx<'a> {
    pub vfs: Option<&'a WolfVfs>,
    pub font_bank: &'a mut FontBank,
    pub render_scale: u32,
    pub font_weight: u8,
    pub mode: ExecutionMode,
    pub diagnostics: &'a mut VecDeque<Diagnostic>,
    pub glyph_fallback_needed: Option<&'a mut bool>,
    pub anime_tick: u64,
}

struct PreparedOverlayRun {
    image: RgbaImage,
    dst_x: i32,
    dst_y: i32,
    target_w: u32,
    target_h: u32,
}

/// Returns `Some(steps)` when `overlay` contains one or more animated `<ANIME/...>` inline images,
/// collecting each run's `animation_step(tick)` bucket; returns `None` (zero allocations) for
/// static overlays so normal text caches skip re-rasterization on every tick.
pub(super) fn collect_overlay_anime_steps(
    overlay: &DynamicTextOverlay,
    tick: u64,
) -> Option<Vec<u64>> {
    let mut steps: Option<Vec<u64>> = None;
    for run in &overlay.runs {
        if let DynamicTextRunKind::InlineImage { path } = &run.kind
            && path.starts_with('<')
        {
            let spec = wolf_core::rich_text::parse_inline_image_spec(path);
            if let Some(step) = spec.animation_step(tick) {
                steps.get_or_insert_with(Vec::new).push(step);
            }
        }
    }
    steps
}

fn crop_rgba_subrect(img: RgbaImage, rect: [u32; 4]) -> Result<Option<RgbaImage>, WebHostError> {
    let [sx, sy, sw, sh] = rect;
    if sw == 0 || sh == 0 {
        return Ok(None);
    }
    if sx == 0 && sy == 0 && sw == img.width && sh == img.height {
        return Ok(Some(img));
    }
    let src_w = img.width as usize;
    let dst_w = sw as usize;
    let dst_h = sh as usize;
    let row_bytes = dst_w.saturating_mul(4);
    let mut cropped = vec![0u8; row_bytes.saturating_mul(dst_h)];
    let src_bytes = img.as_bytes();
    for row in 0..dst_h {
        let src_off = ((sy as usize + row) * src_w + sx as usize) * 4;
        let dst_off = row * row_bytes;
        if let Some(slice) = src_bytes.get(src_off..src_off + row_bytes) {
            cropped[dst_off..dst_off + row_bytes].copy_from_slice(slice);
        }
    }
    Ok(Some(RgbaImage::new(sw, sh, cropped)?))
}

fn compute_overlay_canvas_layout(
    overlay: &DynamicTextOverlay,
    render_scale: u32,
) -> (u32, u32, u32) {
    let cw_logical = if overlay.canvas_size[0] > 0 {
        overlay.canvas_size[0]
    } else {
        overlay.rect[2].ceil().max(1.0) as u32
    }
    .clamp(1, 8192);
    let ch_logical = if overlay.canvas_size[1] > 0 {
        overlay.canvas_size[1]
    } else {
        overlay.rect[3].ceil().max(1.0) as u32
    }
    .clamp(1, 8192);

    // Clamp supersample factor so oversized text pictures stay cleanly within RgbaImage limits.
    let mut scale = render_scale.clamp(1, 4);
    while scale > 1
        && (cw_logical.saturating_mul(scale) > 8192
            || ch_logical.saturating_mul(scale) > 8192
            || u64::from(cw_logical.saturating_mul(scale))
                .saturating_mul(u64::from(ch_logical.saturating_mul(scale)))
                > 16_000_000)
    {
        scale -= 1;
    }
    let cw = cw_logical.saturating_mul(scale).clamp(1, 8192);
    let ch = ch_logical.saturating_mul(scale).clamp(1, 8192);
    (cw, ch, scale)
}

fn prepare_overlay_run(
    run: &DynamicTextRun,
    scale: u32,
    ctx: &mut TextOverlayRasterCtx<'_>,
) -> Result<Option<PreparedOverlayRun>, WebHostError> {
    let scale_i32 = scale as i32;
    match &run.kind {
        DynamicTextRunKind::Text {
            text,
            font_size,
            font_slot,
            color_rgb,
            outline_width,
            outline_color_rgb,
            letter_spacing,
            antialias,
        } => {
            if text.is_empty() {
                return Ok(None);
            }
            if let Some(flag) = ctx.glyph_fallback_needed.as_deref_mut()
                && !*flag
                && (ctx.font_bank.has_missing_glyphs(text)
                    || (*font_slot > 0
                        && ctx.font_bank.slot_font(usize::from(*font_slot)).is_none()))
            {
                *flag = true;
            }
            if ctx.font_bank.face_count() == 0 {
                return Ok(None);
            }
            let scaled_font_size = font_size.saturating_mul(scale).clamp(2, 999);
            // Native `GamePro.exe` `0x45989e`/`0x45f57c` + DxLib `0x5336d3`:
            // `EdgeSize` is passed unscaled in backbuffer pixels (NOT multiplied by
            // `render_scale`), and DxLib adds `2 * EdgeSize` to every glyph's `AddX`.
            let edge = (*outline_width).min(wolf_media::MAX_OUTLINE_WIDTH);
            let edge_advance = f32::from(edge) * 2.0;
            let scaled_spacing = edge_advance - ((*letter_spacing as f32) * (scale as f32));
            let style = TextStyle::new(scaled_font_size, *color_rgb)
                .with_outline(edge, *outline_color_rgb)
                .with_letter_spacing(scaled_spacing)
                .with_antialias(*antialias)
                .with_font_weight(ctx.font_weight);
            let selector = FontSelector::Slot(usize::from(*font_slot));
            let raster = ctx.font_bank.rasterize_text(text, selector, style)?;
            let dst_x = run
                .x
                .saturating_mul(scale_i32)
                .saturating_add(run.backbuffer_offset[0])
                .saturating_add(raster.offset_x);
            let dst_y = run
                .y
                .saturating_mul(scale_i32)
                .saturating_add(run.backbuffer_offset[1])
                .saturating_add(raster.offset_y);
            let target_w = raster.image.width;
            let target_h = raster.image.height;
            Ok(Some(PreparedOverlayRun {
                image: raster.image,
                dst_x,
                dst_y,
                target_w,
                target_h,
            }))
        }
        DynamicTextRunKind::InlineImage { path } => prepare_inline_image_run(run, path, scale, ctx),
    }
}

fn prepare_inline_image_run(
    run: &DynamicTextRun,
    path: &str,
    scale: u32,
    ctx: &mut TextOverlayRasterCtx<'_>,
) -> Result<Option<PreparedOverlayRun>, WebHostError> {
    let scale_i32 = scale as i32;
    let spec = wolf_core::rich_text::parse_inline_image_spec(path);
    let decoded = ctx
        .vfs
        .ok_or_else(|| WebHostError::Host(HostError::NotFound(spec.path.clone())))
        .and_then(|v| Ok(v.read_bytes(&spec.path)?))
        .and_then(|raw| Ok(decode_image(&raw)?));
    match decoded {
        Ok(img) => {
            let rect = spec.resolve_rect([img.width, img.height], ctx.anime_tick);
            let Some(sliced) = crop_rgba_subrect(img, rect)? else {
                return Ok(None);
            };
            let dst_x = run.x.saturating_mul(scale_i32);
            let dst_y = run.y.saturating_mul(scale_i32);
            let target_w = if run.width > 0 {
                run.width
            } else {
                sliced.width
            }
            .saturating_mul(scale)
            .clamp(1, 8192);
            let target_h = if run.height > 0 {
                run.height
            } else {
                sliced.height
            }
            .saturating_mul(scale)
            .clamp(1, 8192);
            Ok(Some(PreparedOverlayRun {
                image: sliced,
                dst_x,
                dst_y,
                target_w,
                target_h,
            }))
        }
        Err(err) => match ctx.mode {
            ExecutionMode::Strict => Err(err),
            ExecutionMode::Compat => {
                push_diagnostic_dedup_deque(
                    ctx.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "missing_inline_text_image",
                        format!("{}: {err}", spec.path),
                        None,
                    ),
                    MAX_RETAINED_DIAGNOSTICS,
                );
                Ok(None)
            }
        },
    }
}

fn rasterize_plain_text_overlay(
    overlay: &DynamicTextOverlay,
    canvas: &mut RgbaImage,
    scale: u32,
    ctx: &mut TextOverlayRasterCtx<'_>,
) -> Result<(), WebHostError> {
    if let Some(flag) = ctx.glyph_fallback_needed.as_deref_mut()
        && !*flag
        && ctx.font_bank.has_missing_glyphs(&overlay.text)
    {
        *flag = true;
    }
    if ctx.font_bank.face_count() == 0 {
        return Ok(());
    }
    let scale_i32 = scale as i32;
    let style = TextStyle::new(
        overlay.font_size.saturating_mul(scale).clamp(2, 999),
        [overlay.color[0], overlay.color[1], overlay.color[2]],
    )
    .with_outline((scale as u8).min(9), [0, 0, 0])
    .with_font_weight(ctx.font_weight);
    let raster = ctx
        .font_bank
        .rasterize_text(&overlay.text, FontSelector::Default, style)?;
    blit_rgba_over(
        canvas,
        &raster.image,
        scale_i32.saturating_add(raster.offset_x).max(0),
        scale_i32.saturating_add(raster.offset_y).max(0),
    );
    Ok(())
}

pub(super) fn rasterize_dynamic_text_overlay(
    overlay: &DynamicTextOverlay,
    ctx: &mut TextOverlayRasterCtx<'_>,
) -> Result<RgbaImage, WebHostError> {
    if overlay.runs.is_empty() && overlay.text.is_empty() {
        return Ok(RgbaImage::blank(1, 1)?);
    }

    let (cw, ch, scale) = compute_overlay_canvas_layout(overlay, ctx.render_scale);
    let mut canvas = RgbaImage::blank(cw, ch)?;
    if !overlay.runs.is_empty() {
        let mut prepared = Vec::with_capacity(overlay.runs.len());
        let mut min_dst_y = 0i32;
        for run in &overlay.runs {
            if let Some(item) = prepare_overlay_run(run, scale, ctx)? {
                min_dst_y = min_dst_y.min(item.dst_y);
                prepared.push(item);
            }
        }
        // Preserve top pixels of overhanging display/accented glyphs uniformly across the overlay
        // so glyphs whose vertical bearing reaches above `y = 0` are never clipped at `dy < 0`.
        let top_shift = (-min_dst_y).max(0);
        for item in prepared {
            blit_rgba_over_rect(
                &mut canvas,
                &item.image,
                item.dst_x,
                item.dst_y.saturating_add(top_shift),
                item.target_w,
                item.target_h,
            );
        }
        return Ok(canvas);
    }

    rasterize_plain_text_overlay(overlay, &mut canvas, scale, ctx)?;
    Ok(canvas)
}

fn blit_rgba_over_rect(
    dst: &mut RgbaImage,
    src: &RgbaImage,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
) {
    if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
        return;
    }
    if dst_w == src.width && dst_h == src.height {
        blit_rgba_over(dst, src, dst_x, dst_y);
        return;
    }
    let dw = dst.width as i32;
    let dh = dst.height as i32;
    let sw = dst_w.min(i32::MAX as u32) as i32;
    let sh = dst_h.min(i32::MAX as u32) as i32;
    let x_start = (-dst_x).max(0);
    let y_start = (-dst_y).max(0);
    let x_end = sw.min(dw.saturating_sub(dst_x));
    let y_end = sh.min(dh.saturating_sub(dst_y));
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let dst_width = dst.width as usize;
    let src_width = src.width as usize;
    let src_height = src.height as usize;
    let src_w_u64 = u64::from(src.width);
    let src_h_u64 = u64::from(src.height);
    let dst_w_u64 = u64::from(dst_w);
    let dst_h_u64 = u64::from(dst_h);
    let src_bytes = src.as_bytes();
    let dst_bytes = dst.as_bytes_mut();
    for oy in y_start..y_end {
        let dy = (dst_y + oy) as usize;
        let sy = ((oy as u64 * src_h_u64) / dst_h_u64).min((src_height - 1) as u64) as usize;
        let src_row = sy * src_width * 4;
        let dst_row = dy * dst_width * 4;
        for ox in x_start..x_end {
            let sx = ((ox as u64 * src_w_u64) / dst_w_u64).min((src_width - 1) as u64) as usize;
            let sp = src_row + sx * 4;
            let sa = u32::from(src_bytes[sp + 3]);
            if sa == 0 {
                continue;
            }
            let dp = dst_row + ((dst_x + ox) as usize) * 4;
            if sa == 255 || dst_bytes[dp + 3] == 0 {
                dst_bytes[dp..dp + 4].copy_from_slice(&src_bytes[sp..sp + 4]);
                continue;
            }
            let da = u32::from(dst_bytes[dp + 3]);
            let inv_sa = 255 - sa;
            let out_a = sa + (da * inv_sa + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let sc = u32::from(src_bytes[sp + c]);
                let dc = u32::from(dst_bytes[dp + c]);
                let num = sc * sa * 255 + dc * da * inv_sa;
                dst_bytes[dp + c] = ((num + out_a * 127) / (out_a * 255)).min(255) as u8;
            }
            dst_bytes[dp + 3] = out_a.min(255) as u8;
        }
    }
}

fn blit_rgba_over(dst: &mut RgbaImage, src: &RgbaImage, dst_x: i32, dst_y: i32) {
    let dw = dst.width as i32;
    let dh = dst.height as i32;
    let sw = src.width as i32;
    let sh = src.height as i32;
    let x_start = (-dst_x).max(0);
    let y_start = (-dst_y).max(0);
    let x_end = sw.min(dw.saturating_sub(dst_x));
    let y_end = sh.min(dh.saturating_sub(dst_y));
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let dst_width = dst.width as usize;
    let src_width = src.width as usize;
    let src_bytes = src.as_bytes();
    let dst_bytes = dst.as_bytes_mut();
    for sy in y_start..y_end {
        let dy = (dst_y + sy) as usize;
        let src_row = (sy as usize) * src_width * 4;
        let dst_row = dy * dst_width * 4;
        for sx in x_start..x_end {
            let sp = src_row + (sx as usize) * 4;
            let sa = u32::from(src_bytes[sp + 3]);
            if sa == 0 {
                continue;
            }
            let dp = dst_row + ((dst_x + sx) as usize) * 4;
            if sa == 255 || dst_bytes[dp + 3] == 0 {
                dst_bytes[dp..dp + 4].copy_from_slice(&src_bytes[sp..sp + 4]);
                continue;
            }
            let da = u32::from(dst_bytes[dp + 3]);
            let inv_sa = 255 - sa;
            let out_a = sa + (da * inv_sa + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let sc = u32::from(src_bytes[sp + c]);
                let dc = u32::from(dst_bytes[dp + c]);
                let num = sc * sa * 255 + dc * da * inv_sa;
                dst_bytes[dp + c] = ((num + out_a * 127) / (out_a * 255)).min(255) as u8;
            }
            dst_bytes[dp + 3] = out_a.min(255) as u8;
        }
    }
}
