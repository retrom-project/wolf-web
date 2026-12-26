use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use wolf_core::render_scene::{
    DynamicTextOverlay, DynamicTextRun, DynamicTextRunKind, RenderScene, TextureRef, TransitionKind,
};
use wolf_media::{FontSelector, RgbaImage, TextStyle, encode_png};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};

use super::captures::{CliCaptureHistory, CliCaptureKey};
use super::host::VfsAssetHost;
use super::text_invariants::has_map_backdrop_quads;
use super::tracker::{InvariantReport, InvariantViolation};

struct PreparedOverlayBlit {
    pixels: Vec<u8>,
    src_w: u32,
    src_h: u32,
    ox: i32,
    oy: i32,
    target_w: u32,
    target_h: u32,
}

struct BlitSurface<'a> {
    rgba: &'a mut [u8],
    width: u32,
    height: u32,
}

struct BlitSource<'a> {
    rgba: &'a [u8],
    width: u32,
    height: u32,
}

struct BlitDestRect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

pub(super) fn dump_scene_png(
    dump_path: &Path,
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
    captures: &CliCaptureHistory,
) -> (Option<String>, Option<usize>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut dumped_frame = None;
    let mut non_black_pixels = None;

    if host.font_bank().face_count() == 0 && !scene.text_overlays.is_empty() {
        warnings.push(
            "no fonts loaded; text overlays rendered blank (pass --font <path.ttf>)".to_owned(),
        );
    }

    match render_scene_to_surface_with_captures(scene, host, captures, &mut warnings) {
        Ok(surface) => {
            let non_black = surface
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                .count();
            non_black_pixels = Some(non_black);
            if let Some(parent) = dump_path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = fs::create_dir_all(parent);
            }
            let img = RgbaImage {
                width: surface.width,
                height: surface.height,
                pixels: surface.rgba,
            };
            match encode_png(&img) {
                Ok(png_bytes) => {
                    if let Err(err) = fs::write(dump_path, png_bytes) {
                        warnings.push(format!("write png failed: {err}"));
                    } else {
                        dumped_frame = Some(dump_path.display().to_string());
                    }
                }
                Err(err) => warnings.push(format!("encode png failed: {err}")),
            }
        }
        Err(err) => warnings.push(format!("software render failed: {err}")),
    }

    (dumped_frame, non_black_pixels, warnings)
}

/// Renders sampled gameplay frames (latest first) to verify Rule 3(a): non-black Map 1 / gameplay
/// rendering and presence of map tiles/parallax/backdrop quads.
pub(crate) fn evaluate_gameplay_render_samples(
    samples: &[(u64, Option<u32>, RenderScene)],
    host: &mut VfsAssetHost<'_>,
    captures: &CliCaptureHistory,
    report: &mut InvariantReport,
    frame_non_black_pixels: &mut Option<usize>,
) {
    let mut best_non_black: Option<usize> = None;
    let mut any_backdrop = false;
    let mut last_sample_info: Option<(u64, Option<u32>, usize, [u32; 2])> = None;

    for (tick, map_id, scene) in samples.iter().rev() {
        let mut warnings = Vec::new();
        let non_black =
            match render_scene_to_surface_with_captures(scene, host, captures, &mut warnings) {
                Ok(surface) => surface
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                    .count(),
                Err(_) => 0,
            };
        if has_map_backdrop_quads(scene) {
            any_backdrop = true;
        }
        best_non_black = Some(best_non_black.map_or(non_black, |prev| prev.max(non_black)));
        if last_sample_info.is_none() {
            last_sample_info = Some((*tick, *map_id, scene.quads.len(), scene.viewport));
        }
        if non_black > 0 && any_backdrop {
            break;
        }
    }

    report.gameplay_sample_non_black_pixels = best_non_black;
    if frame_non_black_pixels.is_none() {
        *frame_non_black_pixels = best_non_black;
    }

    if let Some((tick, map_id, quad_count, vp)) = last_sample_info {
        let px = best_non_black.unwrap_or(0);
        let vp_px = (vp[0] as usize).saturating_mul(vp[1] as usize);
        if px == 0 {
            report.black_gameplay_frames.push(InvariantViolation {
                tick,
                detail: format!(
                    "gameplay render produced 0 non-black pixels (map={map_id:?}, quads={quad_count}, vp={}x{})",
                    vp[0], vp[1]
                ),
            });
        } else if map_id.is_some() && !any_backdrop && px < (vp_px / 100).max(1) {
            report.black_gameplay_frames.push(InvariantViolation {
                tick,
                detail: format!(
                    "map={map_id:?} rendered without map tiles/parallax/backdrop (non_black_px={px}/{vp_px}, quads={quad_count})"
                ),
            });
        }
    }
}

fn insert_video_texture(
    store: &mut SoftwareTextureStore,
    host: &mut VfsAssetHost<'_>,
    fallback_black: &SoftwareTexture,
    warnings: &mut Vec<String>,
    label: &str,
    picture_id: i32,
    frame_index: u64,
) {
    let tex = match host.load_video_texture(picture_id) {
        Ok(tex) => tex,
        Err(err) => {
            warnings.push(format!("{label} {picture_id}: {err}"));
            fallback_black.clone()
        }
    };
    store.insert(
        TextureRef::Video {
            picture_id,
            frame_index,
        },
        tex,
    );
}

struct ScenePopulateCtx<'a, 'vfs> {
    store: &'a mut SoftwareTextureStore,
    seen_paths: &'a mut BTreeSet<String>,
    host: &'a mut VfsAssetHost<'vfs>,
    fallback_blank: &'a SoftwareTexture,
    fallback_black: &'a SoftwareTexture,
    warnings: &'a mut Vec<String>,
}

fn ensure_capture_fallback(
    store: &mut SoftwareTextureStore,
    key: TextureRef,
    fallback_black: &SoftwareTexture,
) {
    if store.resolve(&key).is_err() {
        store.insert(key, fallback_black.clone());
    }
}

fn populate_scene_textures(scene: &RenderScene, ctx: &mut ScenePopulateCtx<'_, '_>) {
    populate_quad_textures(scene, ctx);
    populate_mask_and_transition_textures(scene, ctx);
    populate_text_overlay_textures(scene, ctx);
}

fn populate_quad_textures(scene: &RenderScene, ctx: &mut ScenePopulateCtx<'_, '_>) {
    for quad in &scene.quads {
        match &quad.texture {
            TextureRef::ImagePath(path) => {
                if ctx.seen_paths.insert(path.clone()) {
                    match ctx.host.load_software_texture(path) {
                        Ok(tex) => ctx.store.insert_image(path.clone(), tex),
                        Err(err) => {
                            ctx.warnings.push(format!("texture '{path}': {err}"));
                            ctx.store
                                .insert_image(path.clone(), ctx.fallback_blank.clone());
                        }
                    }
                }
            }
            TextureRef::ScreenCapture { capture_id } => {
                ensure_capture_fallback(
                    ctx.store,
                    TextureRef::ScreenCapture {
                        capture_id: *capture_id,
                    },
                    ctx.fallback_black,
                );
            }
            TextureRef::MapCapture { capture_id } => {
                ensure_capture_fallback(
                    ctx.store,
                    TextureRef::MapCapture {
                        capture_id: *capture_id,
                    },
                    ctx.fallback_black,
                );
            }
            TextureRef::DynamicRgba { image_id } => {
                if let Some(img) = scene.dynamic_images.get(image_id)
                    && let Ok(tex) = SoftwareTexture::new(img.width, img.height, img.rgba.clone())
                {
                    ctx.store.insert(
                        TextureRef::DynamicRgba {
                            image_id: *image_id,
                        },
                        tex,
                    );
                } else {
                    ctx.store.insert(
                        TextureRef::DynamicRgba {
                            image_id: *image_id,
                        },
                        ctx.fallback_blank.clone(),
                    );
                }
            }
            TextureRef::Video {
                picture_id,
                frame_index,
            } => insert_video_texture(
                ctx.store,
                ctx.host,
                ctx.fallback_blank,
                ctx.warnings,
                "video picture",
                *picture_id,
                *frame_index,
            ),
            TextureRef::SolidWhite | TextureRef::Gradient(_) | TextureRef::DynamicText { .. } => {}
        }
    }
}

fn populate_mask_and_transition_textures(scene: &RenderScene, ctx: &mut ScenePopulateCtx<'_, '_>) {
    // Preload `op=290` ScreenMask image/capture textures (`#41`: missing mask textures must never
    // fail the entire CLI software frame dump).
    for op in &scene.screen_mask_ops {
        let tex_ref = match op {
            wolf_core::render_scene::ScreenMaskOp::AndImage { texture, .. }
            | wolf_core::render_scene::ScreenMaskOp::OrImage { texture, .. } => Some(texture),
            wolf_core::render_scene::ScreenMaskOp::Clear
            | wolf_core::render_scene::ScreenMaskOp::Fill => None,
        };
        match tex_ref {
            Some(TextureRef::ImagePath(path)) if ctx.seen_paths.insert(path.clone()) => {
                match ctx.host.load_software_texture(path) {
                    Ok(tex) => ctx.store.insert_image(path.clone(), tex),
                    Err(err) => {
                        ctx.warnings.push(format!("screen mask '{path}': {err}"));
                        ctx.store
                            .insert_image(path.clone(), ctx.fallback_black.clone());
                    }
                }
            }
            Some(TextureRef::ScreenCapture { capture_id }) => {
                ensure_capture_fallback(
                    ctx.store,
                    TextureRef::ScreenCapture {
                        capture_id: *capture_id,
                    },
                    ctx.fallback_black,
                );
            }
            Some(TextureRef::MapCapture { capture_id }) => {
                ensure_capture_fallback(
                    ctx.store,
                    TextureRef::MapCapture {
                        capture_id: *capture_id,
                    },
                    ctx.fallback_black,
                );
            }
            Some(TextureRef::Video {
                picture_id,
                frame_index,
            }) => insert_video_texture(
                ctx.store,
                ctx.host,
                ctx.fallback_black,
                ctx.warnings,
                "screen mask video picture",
                *picture_id,
                *frame_index,
            ),
            _ => {}
        }
    }

    if let Some(tr) = &scene.transition {
        match tr.captured {
            TextureRef::ScreenCapture { capture_id } => {
                ensure_capture_fallback(
                    ctx.store,
                    TextureRef::ScreenCapture { capture_id },
                    ctx.fallback_black,
                );
            }
            TextureRef::MapCapture { capture_id } => {
                ensure_capture_fallback(
                    ctx.store,
                    TextureRef::MapCapture { capture_id },
                    ctx.fallback_black,
                );
            }
            _ => {}
        }
        if let TransitionKind::Mask {
            texture: TextureRef::ImagePath(path),
        } = &tr.kind
            && ctx.seen_paths.insert(path.clone())
        {
            match ctx.host.load_software_texture(path) {
                Ok(tex) => ctx.store.insert_image(path.clone(), tex),
                Err(err) => {
                    ctx.warnings
                        .push(format!("transition mask '{path}': {err}"));
                    ctx.store
                        .insert_image(path.clone(), ctx.fallback_black.clone());
                }
            }
        }
    }
}

fn populate_text_overlay_textures(scene: &RenderScene, ctx: &mut ScenePopulateCtx<'_, '_>) {
    let render_scale = scene.effective_render_scale();
    let font_weight = scene.font_weight;
    for overlay in &scene.text_overlays {
        let key = TextureRef::DynamicText {
            picture_id: overlay.picture_id,
            revision: overlay.revision,
        };
        if ctx.store.resolve(&key).is_err() {
            let tex = rasterize_overlay(overlay, ctx.host, render_scale, font_weight, ctx.warnings);
            ctx.store.insert(key, tex);
        }
    }

    // Ensure any DynamicText quad lacking a matching overlay still resolves cleanly.
    for quad in &scene.quads {
        if let TextureRef::DynamicText {
            picture_id,
            revision,
        } = quad.texture
        {
            let key = TextureRef::DynamicText {
                picture_id,
                revision,
            };
            if ctx.store.resolve(&key).is_err() {
                ctx.store.insert(key, ctx.fallback_blank.clone());
            }
        }
    }
}

#[cfg(test)]
pub(super) fn render_scene_to_surface(
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
    warnings: &mut Vec<String>,
) -> Result<SoftwareSurface, String> {
    render_scene_to_surface_with_captures(scene, host, &CliCaptureHistory::default(), warnings)
}

pub(super) fn render_scene_to_surface_with_captures(
    scene: &RenderScene,
    host: &mut VfsAssetHost<'_>,
    captures: &CliCaptureHistory,
    warnings: &mut Vec<String>,
) -> Result<SoftwareSurface, String> {
    let mut store = SoftwareTextureStore::new();
    let fallback_blank = SoftwareTexture::solid(1, 1, [0, 0, 0, 0]).map_err(|e| e.to_string())?;
    let fallback_black = SoftwareTexture::solid(1, 1, [0, 0, 0, 255]).map_err(|e| e.to_string())?;
    let mut seen_paths = BTreeSet::new();
    let renderer = SoftwareRenderer::new();

    // Replay transitive `<SCREENSHOT>`, `<MAP_SCREENSHOT>`, and transition captures in dependency
    // order so target scene quads sample real captured pixels instead of black fallbacks.
    for cap_key in captures.replay_order(scene) {
        let Some(cap_scene) = captures.get(cap_key) else {
            continue;
        };
        let mut ctx = ScenePopulateCtx {
            store: &mut store,
            seen_paths: &mut seen_paths,
            host,
            fallback_blank: &fallback_blank,
            fallback_black: &fallback_black,
            warnings,
        };
        populate_scene_textures(cap_scene, &mut ctx);
        let tex = match renderer.render_scene(cap_scene, &store) {
            Ok(surface) => surface.to_texture(),
            Err(err) => {
                warnings.push(format!("capture {cap_key:?} replay failed: {err}"));
                fallback_black.clone()
            }
        };
        match cap_key {
            CliCaptureKey::Screen(capture_id) => store.insert_capture(capture_id, tex),
            CliCaptureKey::Map(capture_id) => store.insert_map_capture(capture_id, tex),
        }
    }

    let mut ctx = ScenePopulateCtx {
        store: &mut store,
        seen_paths: &mut seen_paths,
        host,
        fallback_blank: &fallback_blank,
        fallback_black: &fallback_black,
        warnings,
    };
    populate_scene_textures(scene, &mut ctx);
    renderer
        .render_scene(scene, &store)
        .map_err(|e| e.to_string())
}

fn overlay_canvas_layout(overlay: &DynamicTextOverlay, render_scale: u32) -> (u32, u32, u32) {
    let [cw, ch] = overlay.canvas_size;
    let cw_logical = if cw > 0 {
        cw
    } else {
        overlay.rect[2].ceil().max(1.0) as u32
    }
    .clamp(1, 4096);
    let ch_logical = if ch > 0 {
        ch
    } else {
        overlay.rect[3].ceil().max(1.0) as u32
    }
    .clamp(1, 4096);

    let mut scale = render_scale.clamp(1, 4);
    while scale > 1
        && (cw_logical.saturating_mul(scale) > 4096
            || ch_logical.saturating_mul(scale) > 4096
            || u64::from(cw_logical.saturating_mul(scale))
                .saturating_mul(u64::from(ch_logical.saturating_mul(scale)))
                > 16_000_000)
    {
        scale -= 1;
    }
    let w = cw_logical.saturating_mul(scale).clamp(1, 4096);
    let h = ch_logical.saturating_mul(scale).clamp(1, 4096);
    (scale, w, h)
}

fn prepare_run_blit(
    run: &DynamicTextRun,
    host: &mut VfsAssetHost<'_>,
    scale: u32,
    font_weight: u8,
    warnings: &mut Vec<String>,
) -> Option<PreparedOverlayBlit> {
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
            if text.is_empty() || host.font_bank.face_count() == 0 {
                return None;
            }
            let size_px = font_size.saturating_mul(scale).clamp(2, 999);
            let edge = (*outline_width).min(wolf_media::MAX_OUTLINE_WIDTH);
            let edge_advance = f32::from(edge) * 2.0;
            let scaled_spacing = edge_advance - ((*letter_spacing as f32) * (scale as f32));
            let style = TextStyle::new(size_px, *color_rgb)
                .with_outline(edge, *outline_color_rgb)
                .with_letter_spacing(scaled_spacing)
                .with_antialias(*antialias)
                .with_font_weight(font_weight);
            let selector = FontSelector::Slot(usize::from(*font_slot));
            let rast = host.font_bank.rasterize_text(text, selector, style).ok()?;
            let ox = run
                .x
                .saturating_mul(scale_i32)
                .saturating_add(run.backbuffer_offset[0])
                .saturating_add(rast.offset_x);
            let oy = run
                .y
                .saturating_mul(scale_i32)
                .saturating_add(run.backbuffer_offset[1])
                .saturating_add(rast.offset_y);
            let rw = rast.image.width;
            let rh = rast.image.height;
            Some(PreparedOverlayBlit {
                pixels: rast.image.pixels,
                src_w: rw,
                src_h: rh,
                ox,
                oy,
                target_w: rw,
                target_h: rh,
            })
        }
        DynamicTextRunKind::InlineImage { path } => {
            let spec = wolf_core::rich_text::parse_inline_image_spec(path);
            let tex = match host.load_software_texture(&spec.path) {
                Ok(tex) => tex,
                Err(err) => {
                    warnings.push(format!("inline text image '{path}': {err}"));
                    return None;
                }
            };
            let [sx, sy, sw, sh] = spec.resolve_rect([tex.width, tex.height], 0);
            if sw == 0 || sh == 0 {
                return None;
            }
            let src_pixels = if sx == 0 && sy == 0 && sw == tex.width && sh == tex.height {
                tex.rgba
            } else {
                crop_rgba(&tex.rgba, tex.width, sx, sy, sw, sh)
            };
            let ox = run.x.saturating_mul(scale_i32);
            let oy = run.y.saturating_mul(scale_i32);
            let target_w = if run.width > 0 { run.width } else { sw }
                .saturating_mul(scale)
                .clamp(1, 4096);
            let target_h = if run.height > 0 { run.height } else { sh }
                .saturating_mul(scale)
                .clamp(1, 4096);
            Some(PreparedOverlayBlit {
                pixels: src_pixels,
                src_w: sw,
                src_h: sh,
                ox,
                oy,
                target_w,
                target_h,
            })
        }
    }
}

fn crop_rgba(rgba: &[u8], tex_w: u32, sx: u32, sy: u32, sw: u32, sh: u32) -> Vec<u8> {
    let mut cropped = vec![0u8; (sw as usize) * (sh as usize) * 4];
    let row_bytes = (sw as usize) * 4;
    for row in 0..sh {
        let src_row = (((sy + row) as usize) * (tex_w as usize) + (sx as usize)) * 4;
        let dst_row = (row as usize) * row_bytes;
        if let Some(src_slice) = rgba.get(src_row..src_row + row_bytes) {
            cropped[dst_row..dst_row + row_bytes].copy_from_slice(src_slice);
        }
    }
    cropped
}

pub(super) fn rasterize_overlay(
    overlay: &DynamicTextOverlay,
    host: &mut VfsAssetHost<'_>,
    render_scale: u32,
    font_weight: u8,
    warnings: &mut Vec<String>,
) -> SoftwareTexture {
    let (scale, w, h) = overlay_canvas_layout(overlay, render_scale);
    let scale_i32 = scale as i32;
    let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4];

    if !overlay.runs.is_empty() {
        let mut prepared = Vec::with_capacity(overlay.runs.len());
        let mut min_dst_y = 0i32;
        for run in &overlay.runs {
            if let Some(blit) = prepare_run_blit(run, host, scale, font_weight, warnings) {
                min_dst_y = min_dst_y.min(blit.oy);
                prepared.push(blit);
            }
        }
        let top_shift = (-min_dst_y).max(0);
        let mut surface = BlitSurface {
            rgba: &mut canvas,
            width: w,
            height: h,
        };
        for item in prepared {
            blit_rgba_over_rect(
                &mut surface,
                &BlitSource {
                    rgba: &item.pixels,
                    width: item.src_w,
                    height: item.src_h,
                },
                BlitDestRect {
                    x: item.ox,
                    y: item.oy.saturating_add(top_shift),
                    width: item.target_w,
                    height: item.target_h,
                },
            );
        }
        return SoftwareTexture {
            width: w,
            height: h,
            rgba: canvas,
        };
    }

    if host.font_bank.face_count() == 0 || overlay.text.is_empty() {
        return SoftwareTexture {
            width: w,
            height: h,
            rgba: canvas,
        };
    }

    let size_px = overlay.font_size.saturating_mul(scale).clamp(2, 999);
    let style = TextStyle::new(
        size_px,
        [overlay.color[0], overlay.color[1], overlay.color[2]],
    )
    .with_outline(1, [0, 0, 0])
    .with_font_weight(font_weight);

    let mut surface = BlitSurface {
        rgba: &mut canvas,
        width: w,
        height: h,
    };
    let mut cursor_y: i32 = scale_i32;
    for line in overlay.text.lines() {
        if cursor_y >= h as i32 {
            break;
        }
        if !line.is_empty()
            && let Ok(rast) = host
                .font_bank
                .rasterize_text(line, FontSelector::Default, style)
        {
            blit_rgba_over_rect(
                &mut surface,
                &BlitSource {
                    rgba: &rast.image.pixels,
                    width: rast.image.width,
                    height: rast.image.height,
                },
                BlitDestRect {
                    x: scale_i32.saturating_add(rast.offset_x),
                    y: cursor_y.saturating_add(rast.offset_y),
                    width: rast.image.width,
                    height: rast.image.height,
                },
            );
        }
        cursor_y = cursor_y.saturating_add(size_px as i32 + 4 * scale_i32);
    }

    SoftwareTexture {
        width: w,
        height: h,
        rgba: canvas,
    }
}

fn blit_rgba_over_rect(dst: &mut BlitSurface<'_>, src: &BlitSource<'_>, rect: BlitDestRect) {
    if src.width == 0 || src.height == 0 || rect.width == 0 || rect.height == 0 {
        return;
    }
    for ty in 0..rect.height {
        let dy = rect.y + ty as i32;
        if dy < 0 || dy >= dst.height as i32 {
            continue;
        }
        let sy = ((u64::from(ty) * u64::from(src.height)) / u64::from(rect.height))
            .min(u64::from(src.height - 1)) as u32;
        for tx in 0..rect.width {
            let dx = rect.x + tx as i32;
            if dx < 0 || dx >= dst.width as i32 {
                continue;
            }
            let sx = ((u64::from(tx) * u64::from(src.width)) / u64::from(rect.width))
                .min(u64::from(src.width - 1)) as u32;
            let s_idx = (sy as usize * src.width as usize + sx as usize) * 4;
            let sa = u32::from(src.rgba[s_idx + 3]);
            if sa == 0 {
                continue;
            }
            let d_idx = (dy as usize * dst.width as usize + dx as usize) * 4;
            let da = u32::from(dst.rgba[d_idx + 3]);
            let out_a = sa + (da * (255 - sa) + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let s = u32::from(src.rgba[s_idx + c]);
                let d = u32::from(dst.rgba[d_idx + c]);
                let num = s * sa * 255 + d * da * (255 - sa);
                let den = out_a * 255;
                dst.rgba[d_idx + c] = ((num + den / 2) / den).min(255) as u8;
            }
            dst.rgba[d_idx + 3] = out_a.min(255) as u8;
        }
    }
}
