//! Section 6 PC native WOLF `.sav` -> [`PictureManager`] importer (images, divided sheets,
//! `<CUT>`, `<XY_IMAGE>`/`<XYN_IMAGE>`, NineSlice/procedural shapes, dynamic rich text, videos,
//! in-flight `op=150`/`op=290` tweens, filters, ScreenMask, and `290 0x341` actor attachments).

use super::import::{NativeSavImportCtx, decode_blend};
use super::{DecodedNativeSav, NativePicture, NativeSavPath};
use crate::engine::EngineError;
use crate::host::{AssetHost, Diagnostic, DiagnosticSeverity};
use crate::picture::{
    NativeDynamicRgbaPicRestore, NativeGeneratedPicRestore, NativeImagePicRestore, NativePicCommon,
    NativePicEffectsRestore, NativeTextPicRestore, NativeVideoPicRestore, PictureManager,
    PictureSource, clamp_cut_rect, parse_cut_prefix, parse_generated_window_spec,
};
use crate::render_scene::NineSliceSpec;
use crate::rich_text::TextReveal;
use crate::scene::MapScene;
use crate::video_probe::is_video_picture_path;
use crate::vm::picture_cmd::layout_picture_text;
use crate::vm::resolve_default_text_font_size;
use crate::world::WorldState;
use wolf_data::TextEncoding;

pub(super) fn build_pictures_from_native(
    decoded: &DecodedNativeSav,
    scene: &MapScene,
    world: &mut WorldState,
    ctx: &NativeSavImportCtx<'_>,
    assets: &mut dyn AssetHost,
) -> Result<PictureManager, EngineError> {
    let mut pictures = PictureManager::new(ctx.viewport[0], ctx.viewport[1])?;
    pictures.set_base_screen_scale(ctx.base_screen_scale);
    pictures.set_allow_text_picture_rotation(
        ctx.game_config.is_utf8
            || ctx
                .game_config
                .native_version_word()
                .is_some_and(|ver| ver >= 230),
    );
    pictures.set_snap_text_coords(ctx.game_config.configuration.get(14).copied().unwrap_or(0) >= 1);
    if let Some(zt) = decoded.map.zoom_tween {
        pictures.set_native_scene_zoom_tween(zt);
    } else if let Some((center, percent)) = decoded.map.zoom {
        pictures.set_native_scene_zoom(center, percent);
    }
    pictures.set_native_screen_tone(decoded.media.screen_tone);
    pictures.set_native_screen_filters(decoded.media.screen_filters);
    pictures.restore_native_screen_mask_ops(
        &decoded.screen_mask_ops,
        ctx.text_encoding,
        Some(assets),
    );

    let mut diagnostics = Vec::new();
    let env = PictureRestoreEnv {
        world,
        viewport: ctx.viewport,
        text_encoding: ctx.text_encoding,
        palette: world.text_color_palette(),
        shadow_offset: world.systems.number(21).clamp(-8, 8),
        default_font_size: resolve_default_text_font_size(world.systems.number(8), ctx.viewport[1]),
    };

    for pic in &decoded.pictures {
        if pic.deleted || pic.content.is_empty() || (pic.deleting && pic.remaining <= 0) {
            continue;
        }
        import_single_native_picture(pic, &mut pictures, &env, assets, &mut diagnostics);
    }
    world.pending_compat_diagnostics.extend(diagnostics);

    // Restore actor-attached pictures (`290[chara] 0x341`, `Chara+0x1a4..+0x1bc`, `sver >= 147`).
    for ap in &decoded.hero.hero.attached_pictures {
        pictures.restore_native_attached_actor(
            ap.pic_id,
            -2,
            ap.relative_layer,
            ap.ignore_map_zoom,
        );
    }
    for (idx, fol) in decoded.hero.followers.iter().take(5).enumerate() {
        let fid = -3 - idx as i32;
        for ap in &fol.attached_pictures {
            pictures.restore_native_attached_actor(
                ap.pic_id,
                fid,
                ap.relative_layer,
                ap.ignore_map_zoom,
            );
        }
    }
    for ev in &decoded.map.events {
        for ap in &ev.attached_pictures {
            pictures.restore_native_attached_actor(
                ap.pic_id,
                ev.id,
                ap.relative_layer,
                ap.ignore_map_zoom,
            );
        }
    }
    pictures.sync_attached_actor_positions_ext(|aid, ground| {
        if ground {
            scene.actor_ground_screen_position(aid)
        } else {
            scene.actor_screen_position(aid)
        }
    });
    Ok(pictures)
}

struct PictureRestoreEnv<'a> {
    world: &'a WorldState,
    viewport: [u32; 2],
    text_encoding: TextEncoding,
    palette: Vec<[u8; 3]>,
    shadow_offset: i32,
    default_font_size: u32,
}

fn effects_restore_from_native(pic: &NativePicture) -> NativePicEffectsRestore {
    NativePicEffectsRestore {
        from_pos: pic.from_position,
        from_opacity: pic.from_opacity,
        from_scale: pic.from_scale,
        from_rotation: pic.from_angle,
        base_color_to: pic.base_color_to,
        base_color_from: pic.base_color_from,
        duration: pic.duration,
        remaining: pic.remaining,
        deleting: pic.deleting,
        color_transition: pic.color_transition,
        offset_effect: Some(pic.offset_effect),
        zoom: Some(pic.zoom),
        free_deform: pic.free_deform,
        color_effect: pic.color_effect,
        scale_pulse: pic.scale_pulse,
        pattern_anim: pic.pattern_anim,
        rot_scale_offset: Some(pic.rot_scale_offset),
        scale_effect: Some(pic.scale_effect),
        rotation_effect: Some(pic.rotation_effect),
        opacity_effect: Some(pic.opacity_effect),
        conversion_filters: pic.conversion_filters.clone(),
        draw_priority: pic.draw_priority,
        sharp: pic.sharp,
        color_overlay: pic.color_overlay,
        color_flash: pic.color_flash,
        swing: pic.swing,
    }
}

fn split_native_cut_prefix(content: &NativeSavPath) -> (Option<[i32; 4]>, NativeSavPath) {
    let raw = content.raw_bytes();
    if raw.len() >= 7
        && raw[..6].eq_ignore_ascii_case(b"<CUT/X")
        && let Some(gt) = raw.iter().position(|&b| b == b'>')
        && let Ok(prefix_str) = std::str::from_utf8(&raw[..=gt])
    {
        let (cut_rect, _) = parse_cut_prefix(prefix_str);
        if cut_rect.is_some() {
            return (
                cut_rect,
                NativeSavPath {
                    raw: raw[gt + 1..].to_vec(),
                    is_utf8: content.is_utf8,
                },
            );
        }
    }
    (None, content.clone())
}

fn push_pic_diag(diagnostics: &mut Vec<Diagnostic>, code: &str, pic_id: i32, message: String) {
    diagnostics.push(Diagnostic::new(
        DiagnosticSeverity::Warning,
        code,
        message,
        Some(format!("native_sav/picture/{pic_id}")),
    ));
}

fn import_generated_picture(
    pic: &NativePicture,
    common: NativePicCommon,
    pictures: &mut PictureManager,
    env: &PictureRestoreEnv<'_>,
    assets: &mut dyn AssetHost,
    diagnostics: &mut Vec<Diagnostic>,
) {
    // Generated window (`NineSlice` skin or procedural `<SQUARE>`/`<GRADATION>` shape):
    // in native `.sav` Section 6, `div_x` and `div_y` store pixel `[width, height]`.
    let raw_trimmed = pic.content.raw_bytes().trim_ascii();
    if raw_trimmed.starts_with(b"<") {
        let spec_text = pic.content.decode_picture_text(env.text_encoding);
        let trimmed = spec_text.trim();
        match parse_generated_window_spec(trimmed, pic.div_x, pic.div_y) {
            Ok(mut source) => {
                if let PictureSource::Shape { thickness, .. } = &mut source
                    && *thickness <= 1
                    && pic.line_thickness > 1
                {
                    *thickness = pic.line_thickness.clamp(1, 64) as u32;
                }
                pictures.restore_native_generated_picture(NativeGeneratedPicRestore {
                    id: pic.id,
                    path: trimmed.to_owned(),
                    source,
                    common,
                });
                pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
            }
            Err(err) => push_pic_diag(
                diagnostics,
                "NATIVE_SAV_INVALID_PICTURE_SPEC",
                pic.id,
                format!(
                    "failed to parse generated picture {} spec `{trimmed}`: {err}",
                    pic.id
                ),
            ),
        }
        return;
    }
    let path = pic.content.resolve_asset(env.text_encoding, Some(assets));
    if path.is_empty() {
        return;
    }
    let skin_size = match assets.image_dimensions(&path) {
        Ok(dims) => dims,
        Err(err) => {
            push_pic_diag(
                diagnostics,
                "NATIVE_SAV_MISSING_PICTURE_ASSET",
                pic.id,
                format!(
                    "missing nine-slice skin `{path}` for picture {}: {err}",
                    pic.id
                ),
            );
            return;
        }
    };
    let nine_slice = match NineSliceSpec::new(&path, skin_size, pic.div_x, pic.div_y) {
        Ok(ns) => ns,
        Err(err) => {
            push_pic_diag(
                diagnostics,
                "NATIVE_SAV_INVALID_PICTURE_SPEC",
                pic.id,
                format!(
                    "invalid nine-slice spec for picture {} (`{path}`): {err}",
                    pic.id
                ),
            );
            return;
        }
    };
    pictures.restore_native_generated_picture(NativeGeneratedPicRestore {
        id: pic.id,
        path,
        source: PictureSource::NineSlice(nine_slice),
        common,
    });
    pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
}

fn import_image_or_special_picture(
    pic: &NativePicture,
    common: NativePicCommon,
    pictures: &mut PictureManager,
    env: &PictureRestoreEnv<'_>,
    assets: &mut dyn AssetHost,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let (cut_rect, effective_path) = split_native_cut_prefix(&pic.content);
    let raw_trim = effective_path.raw_bytes().trim_ascii();
    if pic.special_source_kind == 1
        || pic.special_source_kind == 2
        || raw_trim.eq_ignore_ascii_case(b"<SCREENSHOT>")
        || raw_trim.eq_ignore_ascii_case(b"<MAP_SCREENSHOT>")
    {
        // Native `GamePro.exe` `0x98c8d5..0x98c8ef` deletes screenshot slots on load.
        return;
    }
    if pic.special_source_kind == 3
        || raw_trim.starts_with(b"<XY_IMAGE/")
        || raw_trim.starts_with(b"<XYN_IMAGE/")
    {
        let spec_text = effective_path.decode_picture_text(env.text_encoding);
        let trimmed = spec_text.trim();
        let full_path = pic.content.decode_picture_text(env.text_encoding);
        if let Some(image) = env.world.build_xy_image_rgba(trimmed) {
            let effective_cut =
                cut_rect.or_else(|| pic.crop_rect.map(|[cx, cy, cw, ch]| [cx, cw, cy, ch]));
            let crop = effective_cut.map(|c| clamp_cut_rect(c, [image.width, image.height]));
            pictures.restore_native_dynamic_rgba_picture(NativeDynamicRgbaPicRestore {
                id: pic.id,
                path: full_path.trim().to_owned(),
                image,
                crop,
                div: [pic.div_x, pic.div_y],
                pattern: pic.pattern,
                common,
            });
            pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
        } else {
            push_pic_diag(
                diagnostics,
                "NATIVE_SAV_INVALID_PICTURE_SPEC",
                pic.id,
                format!(
                    "failed to synthesize XY image picture {} from `{trimmed}`",
                    pic.id
                ),
            );
        }
        return;
    }
    let path = effective_path.resolve_asset(env.text_encoding, Some(assets));
    if path.is_empty() {
        return;
    }
    if path.starts_with('<') {
        push_pic_diag(
            diagnostics,
            "NATIVE_SAV_INVALID_PICTURE_SPEC",
            pic.id,
            format!("unrecognized special picture {} tag `{path}`", pic.id),
        );
        return;
    }
    if is_video_picture_path(&path) {
        let size = assets.image_dimensions(&path).unwrap_or(env.viewport);
        pictures.restore_native_video_picture(NativeVideoPicRestore {
            id: pic.id,
            path,
            size,
            video: pic.video,
            common,
        });
        pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
        return;
    }
    let sheet_size = match assets.image_dimensions(&path) {
        Ok(dims) => dims,
        Err(err) => {
            push_pic_diag(
                diagnostics,
                "NATIVE_SAV_MISSING_PICTURE_ASSET",
                pic.id,
                format!("missing image asset `{path}` for picture {}: {err}", pic.id),
            );
            return;
        }
    };
    let effective_cut = cut_rect.or_else(|| pic.crop_rect.map(|[cx, cy, cw, ch]| [cx, cw, cy, ch]));
    let crop = effective_cut.map(|c| clamp_cut_rect(c, sheet_size));
    pictures.restore_native_image_picture(NativeImagePicRestore {
        id: pic.id,
        path,
        sheet_size,
        crop,
        div: [pic.div_x, pic.div_y],
        pattern: pic.pattern,
        common,
    });
    pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
}

fn import_single_native_picture(
    pic: &NativePicture,
    pictures: &mut PictureManager,
    env: &PictureRestoreEnv<'_>,
    assets: &mut dyn AssetHost,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let common = NativePicCommon {
        anchor: u32::from(pic.anchor),
        blend: decode_blend(pic.blend),
        pos: pic.position,
        opacity: pic.opacity,
        scale: [pic.scale_x, pic.scale_y],
        rotation: pic.angle,
        color: pic.color_rgb,
        map_relative: pic.map_relative,
        masked: pic.masked,
    };
    if (pic.pic_type == 0 && pic.special_flag == 1) || pic.pic_type == 2 {
        import_generated_picture(pic, common, pictures, env, assets, diagnostics);
        return;
    }

    match pic.pic_type {
        0 => import_image_or_special_picture(pic, common, pictures, env, assets, diagnostics),
        1 => {
            let text = pic.content.decode_picture_text(env.text_encoding);
            if text.is_empty() {
                return;
            }
            let display_text = env
                .world
                .text_hook()
                .and_then(|hook| hook.resolve_text(&text))
                .unwrap_or(text);
            let layout = match layout_picture_text(
                &display_text,
                env.default_font_size,
                false,
                pictures,
                env.world,
                Some(assets),
                None,
            ) {
                Ok(l) => l,
                Err(err) => {
                    push_pic_diag(
                        diagnostics,
                        "NATIVE_SAV_TEXT_PICTURE_LAYOUT_FAILED",
                        pic.id,
                        format!("failed to layout text picture {}: {err}", pic.id),
                    );
                    return;
                }
            };
            let mut reveal = TextReveal::from_layout_styled_with_shadow(
                &layout,
                0,
                &env.palette,
                0,
                env.shadow_offset,
            );
            reveal.default_font_size = env.default_font_size;
            reveal.reveal_all();
            pictures.restore_native_text_picture(NativeTextPicRestore {
                id: pic.id,
                source_text: display_text,
                reveal,
                common,
            });
            pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
        }
        other => push_pic_diag(
            diagnostics,
            "NATIVE_SAV_UNSUPPORTED_PICTURE_TYPE",
            pic.id,
            format!("unsupported native picture {} pic_type {other}", pic.id),
        ),
    }
}
