//! Picture, screen-tone, character-effect, and transition command bridge (`150`/`151`/`160..=162`/`290`).

use super::{VmError, resolve_default_text_font_size};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::host::{
    AssetHost, GlyphMetrics, HostError, ProportionalTextMetrics, TextMeasureStyle,
    TextMetricsProvider,
};
use crate::picture::{MediaOutcome, PictureManager};
use crate::rich_text::{
    LayoutOptions, TextReveal, layout_rich_text_lenient, resolve_rich_text_cursor_scale,
};
use crate::scene::{MapScene, PLAYER_ACTOR_ID};
use crate::world::{VarContext, WorldState};
use std::collections::BTreeMap;
use wolf_data::{RawCommand, WolfString};

pub(crate) struct AssetBackedTextMetrics<'a, 'b, 'c> {
    pub(crate) assets: Option<&'a mut (dyn AssetHost + 'b)>,
    pub(crate) text_metrics: Option<&'a mut (dyn TextMetricsProvider + 'c)>,
    pub(crate) icon_table: Option<&'a BTreeMap<u32, String>>,
}

impl TextMetricsProvider for AssetBackedTextMetrics<'_, '_, '_> {
    fn measure_text(
        &mut self,
        text: &str,
        style: &TextMeasureStyle,
    ) -> Result<GlyphMetrics, HostError> {
        if let Some(provider) = self.text_metrics.as_deref_mut()
            && let Ok(metrics) = provider.measure_text(text, style)
        {
            return Ok(metrics);
        }
        if let Some(host) = self.assets.as_deref_mut()
            && let Ok(Some(metrics)) = host.measure_text(text, style)
        {
            return Ok(metrics);
        }
        ProportionalTextMetrics.measure_text(text, style)
    }

    fn measure_inline_image(&mut self, path: &str) -> Result<[u32; 2], HostError> {
        if let Some(provider) = self.text_metrics.as_deref_mut()
            && let Ok(dims) = provider.measure_inline_image(path)
        {
            return Ok(dims);
        }
        if let Some(host) = self.assets.as_deref_mut()
            && let Ok(dims) = host.image_dimensions(path)
        {
            return Ok(dims);
        }
        // Native WOLF (`cappy_game.exe` `0x4a0e1a..0x4a0e66`): missing inline images/icons are
        // skipped cleanly rather than emitting phantom 16x16 placeholder boxes.
        Err(HostError::NotFound(path.to_owned()))
    }

    fn resolve_icon_path(&mut self, icon_id: u32) -> Option<String> {
        if let Some(path) = self.icon_table.and_then(|table| table.get(&icon_id))
            && self.assets.as_deref().is_none_or(|host| host.exists(path))
        {
            return Some(path.clone());
        }
        if let Some(host) = self.assets.as_deref() {
            let candidates = [
                format!("BasicData/icon{icon_id}.png"),
                format!("BasicData/icon{icon_id:03}.png"),
                format!("BasicData/icon{icon_id:04}.png"),
                format!("BasicData/icon{icon_id}.bmp"),
                format!("BasicData/icon{icon_id:03}.bmp"),
            ];
            for candidate in candidates {
                if host.exists(&candidate) {
                    return Some(candidate);
                }
            }
            return None;
        }
        if let Some(provider) = self.text_metrics.as_deref_mut() {
            return provider.resolve_icon_path(icon_id);
        }
        None
    }

    fn sync_font_slot_overrides(&mut self, overrides: [Option<&str>; 5]) {
        if let Some(provider) = self.text_metrics.as_deref_mut() {
            provider.sync_font_slot_overrides(overrides);
        }
        if let Some(host) = self.assets.as_deref_mut() {
            host.sync_font_slot_overrides(overrides);
        }
    }
}

pub(super) fn exec_picture_command(
    cmd: &RawCommand,
    pictures: &mut PictureManager,
    scene: Option<&mut MapScene>,
    world: &mut WorldState,
    ctx: VarContext,
    assets: Option<&mut (dyn AssetHost + '_)>,
    text_metrics: Option<&mut (dyn TextMetricsProvider + '_)>,
) -> Result<MediaOutcome, VmError> {
    let resolved = cmd.args.clone();
    match cmd.opcode {
        150 => exec_picture_150(cmd, resolved, pictures, world, ctx, assets, text_metrics),
        151 | 290 => exec_picture_151_290(cmd, resolved, pictures, scene, world, ctx, assets),
        160..=162 => exec_picture_160_162(cmd, resolved, pictures, world, ctx, assets),
        _ => Ok(MediaOutcome::Applied),
    }
}

fn exec_picture_150(
    cmd: &RawCommand,
    mut resolved: Vec<i32>,
    pictures: &mut PictureManager,
    world: &mut WorldState,
    ctx: VarContext,
    assets: Option<&mut (dyn AssetHost + '_)>,
    text_metrics: Option<&mut (dyn TextMetricsProvider + '_)>,
) -> Result<MediaOutcome, VmError> {
    let flags = resolved.first().copied().unwrap_or(0) as u32;
    let op = flags & 15;
    let variant = (flags >> 4) & 15;
    for (i, v) in resolved.iter_mut().enumerate().skip(1) {
        // Skip raw string-var selector `args[11]`, extended format word `args[12]`,
        // and range-delete packed RGB padding `args[4]` on `op == 2` (`6579300`).
        if matches!(i, 11 | 12) || (op == 2 && i == 4) {
            continue;
        }
        *v = world.resolve_operand_mut(*v, ctx)?;
    }
    let text = if op == 0 {
        match variant {
            0 | 3 => {
                let raw = cmd.strings.first().map_or("", WolfString::as_str);
                world.expand_text(raw, ctx)?
            }
            2 => {
                let raw = cmd.strings.first().map_or("", WolfString::as_str);
                world.translate_display_text(raw, ctx, None)?
            }
            1 | 4 => {
                let addr_raw = resolved.get(11).copied().unwrap_or(0);
                let raw = world.read_encoded_as_text(addr_raw, ctx)?;
                world.expand_text(&raw, ctx)?
            }
            _ => String::new(),
        }
    } else {
        String::new()
    };
    if op == 0 && world.systems.number(123) != 0 {
        pictures.set_next_picture_sharp(true);
        world.systems.set_number(123, 0);
    }
    if op == 0 && variant == 2 {
        exec_picture_150_text(cmd, &resolved, &text, pictures, world, assets, text_metrics)
    } else {
        exec_picture_150_media(cmd, &resolved, op, variant, &text, pictures, world, assets)
    }
}

fn exec_picture_150_text(
    cmd: &RawCommand,
    resolved: &[i32],
    text: &str,
    pictures: &mut PictureManager,
    world: &WorldState,
    assets: Option<&mut (dyn AssetHost + '_)>,
    text_metrics: Option<&mut (dyn TextMetricsProvider + '_)>,
) -> Result<MediaOutcome, VmError> {
    let rate = world.systems.number(11);
    let instant = rate <= 0 || rate >= 1_000_000;
    let sys8 = world.systems.number(8);
    let viewport_h = u32::try_from(world.systems.number(117))
        .ok()
        .filter(|&h| h > 0)
        .unwrap_or(480);
    let default_font_size = resolve_default_text_font_size(sys8, viewport_h);
    let layout = layout_picture_text(
        text,
        default_font_size,
        !instant,
        pictures,
        world,
        assets,
        text_metrics,
    )?;
    let palette = world.text_color_palette();
    let shadow_offset = world.systems.number(21).clamp(-8, 8);
    let mut reveal =
        TextReveal::from_layout_styled_with_shadow(&layout, rate, &palette, 0, shadow_offset);
    reveal.default_font_size = default_font_size;
    if instant {
        reveal.reveal_all();
    }
    Ok(pictures.execute_text(&cmd.args, resolved, text, reveal)?)
}

pub(crate) struct PictureTextLayoutEnv {
    pub(crate) cursor_scale: i32,
    pub(crate) snap_integer_coords: bool,
    pub(crate) reset_line_height_on_ay: bool,
    pub(crate) skip_leading_newline: bool,
    pub(crate) ruby_font_size: u32,
}

impl PictureTextLayoutEnv {
    pub(crate) fn from_state(pictures: &PictureManager, world: &WorldState) -> Self {
        let eff_ver = world.effective_behavior_version();
        Self {
            cursor_scale: resolve_rich_text_cursor_scale(
                pictures.viewport(),
                pictures.base_screen_scale(),
            ),
            snap_integer_coords: pictures.snap_text_coords(),
            reset_line_height_on_ay: eff_ver == 0 || eff_ver >= 220,
            skip_leading_newline: eff_ver > 0 && eff_ver <= 202,
            ruby_font_size: world.systems.number(23).clamp(0, 999) as u32,
        }
    }
}

pub(crate) fn layout_picture_text(
    text: &str,
    default_font_size: u32,
    progressive: bool,
    pictures: &PictureManager,
    world: &WorldState,
    assets: Option<&mut (dyn AssetHost + '_)>,
    text_metrics: Option<&mut (dyn TextMetricsProvider + '_)>,
) -> Result<crate::rich_text::RichTextLayout, VmError> {
    let env = PictureTextLayoutEnv::from_state(pictures, world);
    layout_picture_text_with_env(
        text,
        default_font_size,
        progressive,
        &env,
        world,
        assets,
        text_metrics,
    )
}

pub(crate) fn layout_picture_text_with_env(
    text: &str,
    default_font_size: u32,
    progressive: bool,
    env: &PictureTextLayoutEnv,
    world: &WorldState,
    assets: Option<&mut (dyn AssetHost + '_)>,
    text_metrics: Option<&mut (dyn TextMetricsProvider + '_)>,
) -> Result<crate::rich_text::RichTextLayout, VmError> {
    let mut metrics = AssetBackedTextMetrics {
        assets,
        text_metrics,
        icon_table: Some(&world.icon_table),
    };
    metrics.sync_font_slot_overrides(world.font_slot_overrides_all());
    Ok(layout_rich_text_lenient(
        text,
        LayoutOptions {
            default_font_size,
            default_line_spacing: world.default_line_spacing,
            spacing_scale: world.spacing_scale,
            progressive,
            reset_line_height_on_ay: env.reset_line_height_on_ay,
            cursor_scale: env.cursor_scale,
            char_spacing_squeeze: world.default_char_spacing_squeeze,
            snap_integer_coords: env.snap_integer_coords,
            ruby_font_size: env.ruby_font_size,
            skip_leading_newline: env.skip_leading_newline,
        },
        &mut metrics,
    )?)
}

fn exec_picture_150_media(
    cmd: &RawCommand,
    resolved: &[i32],
    op: u32,
    variant: u32,
    text: &str,
    pictures: &mut PictureManager,
    world: &WorldState,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
) -> Result<MediaOutcome, VmError> {
    let xy_img = if op == 0 && matches!(variant, 0 | 1) {
        world.build_xy_image_rgba(text)
    } else {
        None
    };
    let has_xy_img = xy_img.is_some();
    if has_xy_img {
        pictures.set_pending_dynamic_rgba(xy_img);
    }
    let viewport = pictures.viewport();
    let mut dims = |path: &str| -> Result<[u32; 2], String> {
        match assets.as_deref_mut() {
            Some(host) => {
                if crate::video_probe::is_video_picture_path(path) {
                    if !host.exists(path) {
                        return Err(format!("asset not found: {path}"));
                    }
                    if let Some(d) = host.video_dimensions(path).map_err(|e| e.to_string())? {
                        return Ok(d);
                    }
                    if let Ok(bytes) = host.read_bytes(path)
                        && let Some(d) = crate::video_probe::probe_video_dimensions(&bytes)
                    {
                        return Ok(d);
                    }
                    return Ok(viewport);
                }
                host.image_dimensions(path).map_err(|e| e.to_string())
            }
            None => Ok([48, 48]),
        }
    };
    let res = pictures.execute(150, &cmd.args, resolved, text, &mut dims);
    if has_xy_img && res.is_err() {
        pictures.set_pending_dynamic_rgba(None);
    }
    Ok(res?)
}

fn exec_picture_151_290(
    cmd: &RawCommand,
    mut resolved: Vec<i32>,
    pictures: &mut PictureManager,
    scene: Option<&mut MapScene>,
    world: &mut WorldState,
    ctx: VarContext,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
) -> Result<MediaOutcome, VmError> {
    let flags = resolved.first().copied().unwrap_or(0);
    let target = flags & 0x0F;
    // IDA `sub_A12A00` (`0xA12A51`, `0xA12FA5`, `0xA13BD3`, `0xA13C75`):
    // bits `4..=11` (`(flags >> 4) & 0xFF`) select mode; bits `12..=31` are ignored in ALL targets.
    let mode = ((flags as u32) >> 4) & 0xFF;
    let is_char_effect = cmd.opcode == 290 && target == 1;
    let is_screen_mask = cmd.opcode == 290 && target == 3;
    let path = if is_char_effect || (is_screen_mask && matches!(mode, 5 | 6)) {
        let raw = cmd.strings.first().map_or("", WolfString::as_str);
        world.expand_text(raw, ctx)?
    } else {
        String::new()
    };
    for (idx, v) in resolved.iter_mut().enumerate().skip(1) {
        // IDA §3.1 RAW literal slots (not passed through `sub_9EB6D0`):
        // - `chara` modes `8, 10..=14, 18`: `args[4]` (`param0`) is RAW
        // - `chara` mode `52` (`0x341`): `args[5]` (`layer_mode`) & `args[6]` (`ignore_zoom`) are RAW
        // - `mask` modes `5, 6`: `args[6]` (`origin`) is RAW
        let is_raw_slot = (is_char_effect && matches!(mode, 8 | 10..=14 | 18) && idx == 4)
            || (is_char_effect && mode == 52 && matches!(idx, 5 | 6))
            || (is_screen_mask && matches!(mode, 5 | 6) && idx == 6);
        if is_raw_slot {
            continue;
        }
        *v = world.resolve_operand_mut(*v, ctx)?;
    }
    if is_char_effect {
        if let Some(map_scene) = scene {
            apply_char_effect_290(
                mode, flags, &resolved, &path, pictures, map_scene, world, ctx,
            );
        }
        return Ok(MediaOutcome::Applied);
    }
    let mut dims = |path: &str| -> Result<[u32; 2], String> {
        match assets.as_deref_mut() {
            Some(host) => host.image_dimensions(path).map_err(|e| e.to_string()),
            None => Ok([48, 48]),
        }
    };
    let mut raw_for_pic;
    let raw_slice: &[i32] = if cmd.opcode == 290 && !cmd.args.is_empty() && (flags & !0x0FFF) != 0 {
        raw_for_pic = cmd.args.clone();
        raw_for_pic[0] = flags & 0x0FFF;
        &raw_for_pic
    } else {
        &cmd.args
    };
    if cmd.opcode == 290 && !resolved.is_empty() {
        resolved[0] = flags & 0x0FFF;
    }
    let outcome = pictures.execute(cmd.opcode, raw_slice, &resolved, &path, &mut dims)?;
    if is_screen_mask && let Some(map_scene) = scene {
        // IDA `sub_A12A00` (`0xA13D09..0xA143C8`, §3.2.2):
        // - `0x03` clears ONLY picture masks & mask buffer (NOT `actor.masked` or `map_masked`)!
        // - `0x73`/`0x83` toggles `actor.masked` with `-1` -> `ctx.event_id` self resolution.
        // - `0x93`/`0xA3` toggles `map_masked` (synced from `pictures.map_masked()`).
        if matches!(mode, 7 | 8) && resolved.len() >= 4 {
            map_scene.set_actors_masked_with_self(
                resolved[2],
                resolved[3],
                mode == 7,
                ctx.event_id,
            );
        }
        map_scene.set_map_masked(pictures.map_masked());
    }
    Ok(outcome)
}

fn apply_char_effect_290(
    mode: u32,
    flags: i32,
    resolved: &[i32],
    path: &str,
    pictures: &mut PictureManager,
    map_scene: &mut MapScene,
    world: &mut WorldState,
    ctx: VarContext,
) {
    if mode == 52 {
        // `290[chara] 0x341`: Attach / detach picture to/from actor (`kalwud_372`
        // `loc_A13B91 -> sub_9EA6E0 / sub_9D75B0 / sub_98D4C0`, §3.4).
        let raw_target = resolved.get(2).copied().unwrap_or(PLAYER_ACTOR_ID);
        let pic_id = resolved.get(4).copied().unwrap_or(0);
        let raw_layer_mode = resolved.get(5).copied().unwrap_or(0);
        let raw_ignore_zoom = resolved.get(6).copied().unwrap_or(0);
        if let Some(actor_id) = map_scene.resolve_actor_id_for_context(raw_target, ctx) {
            pictures.execute_actor_picture_attach_ext(
                actor_id,
                pic_id,
                raw_layer_mode,
                raw_ignore_zoom != 0,
            );
            pictures.sync_attached_actor_positions_ext(|aid, ground| {
                if ground {
                    map_scene.actor_ground_screen_position(aid)
                } else {
                    map_scene.actor_screen_position(aid)
                }
            });
        }
    } else {
        map_scene.execute_character_effect_290(flags & 0x0FFF, resolved, path, ctx);
        map_scene.sync_actor_props_to_world(world);
    }
}

fn exec_picture_160_162(
    cmd: &RawCommand,
    mut resolved: Vec<i32>,
    pictures: &mut PictureManager,
    world: &mut WorldState,
    ctx: VarContext,
    mut assets: Option<&mut (dyn AssetHost + '_)>,
) -> Result<MediaOutcome, VmError> {
    if cmd.opcode == 160 && resolved.len() > 2 {
        resolved[2] = world.resolve_operand_mut(resolved[2], ctx)?;
    }
    let path = if cmd.opcode == 160 && resolved.first().is_some_and(|&k| k >= 0) {
        world
            .databases
            .read_text(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 11,
                row: resolved[0] as usize,
                field: 0,
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let mut dims = |path: &str| -> Result<[u32; 2], String> {
        match assets.as_deref_mut() {
            Some(host) => host.image_dimensions(path).map_err(|e| e.to_string()),
            None => Ok([48, 48]),
        }
    };
    Ok(pictures.execute(cmd.opcode, &cmd.args, &resolved, &path, &mut dims)?)
}
