//! One-way PC native WOLF `.sav` -> deterministic [`EngineSnapshot`] importer.
//!
//! Hydrates Section 1..8 state (WorldState, MapScene + tiles/tileset/events + Hero/followers/trail,
//! PictureManager image & text slots + scene zoom, and AudioController BGM/BGS voices) so
//! pre-bundled or user-imported PC `.sav` files load cleanly via `op=220` and host slot load.

use super::{
    DecodedNativeSav, NativeAudioTrack, NativeChara, NativeMoveRoute, NativePicture, NativeSavPath,
    decode_native_sav_with_encoding,
};
use crate::audio::{AudioController, AudioSpec};
use crate::engine::{EngineError, resolve_map_path};
use crate::host::{AssetHost, AudioBus};
use crate::picture::{
    NativeGeneratedPicRestore, NativeImagePicRestore, NativePicCommon, NativePicEffectsRestore,
    NativeTextPicRestore, NativeVideoPicRestore, PictureManager, PictureSource, clamp_cut_rect,
    parse_cut_prefix, parse_generated_window_spec,
};
use crate::render_scene::{BlendMode, NineSliceSpec};
use crate::rich_text::TextReveal;
use crate::save::{EngineSnapshot, SAVE_FORMAT_VERSION, SaveHeader, SaveOrigin};
use crate::scene::{
    ActiveRoute, ActorState, MapParallaxState, MapScene, resolve_fog_image_dimensions,
};
use crate::video_probe::is_video_picture_path;
use crate::vm::picture_cmd::layout_picture_text;
use crate::vm::{Vm, VmConfig, resolve_default_text_font_size};
use crate::world::{DatabaseBank, WorldState};
use std::collections::VecDeque;
use wolf_data::{
    GameConfig, ParseOptions, RouteCommand, Span, TextEncoding, TileSetData, WolfString, parse_map,
};
use wolf_vfs::unprotect_map_data;

/// Borrowed engine context needed to construct a full [`EngineSnapshot`] from a native `.sav`.
pub(crate) struct NativeSavImportCtx<'a> {
    pub game_identity: &'a str,
    pub parse_opts: &'a ParseOptions,
    pub game_config: &'a GameConfig,
    pub tilesets: &'a TileSetData,
    pub viewport: [u32; 2],
    pub base_screen_scale: u32,
    pub boot_static_databases: &'a DatabaseBank,
    pub vm_config: VmConfig,
    pub text_encoding: TextEncoding,
}

/// Outcome of attempting to import raw bytes as a playable PC native WOLF `.sav`.
pub(crate) enum NativeSavImportOutcome {
    /// Successfully imported into a complete playable [`EngineSnapshot`].
    Imported(Box<EngineSnapshot>),
    /// Valid native `.sav` file, but mapless (`map_id < 0`, e.g. `System.sav` / `SaveData99.sav`).
    /// Must NOT replace live `self.scene`.
    VariableOnly(String),
    /// Bytes are not a valid native `.sav` (missing/corrupt/checksum mismatch).
    NotNativeOrInvalid,
}

/// Decodes and imports a PC native WOLF `.sav` into a full [`EngineSnapshot`].
pub(crate) fn import_native_sav_to_snapshot(
    raw: &[u8],
    ctx: &NativeSavImportCtx<'_>,
    assets: &mut dyn AssetHost,
) -> Result<NativeSavImportOutcome, EngineError> {
    let Some(decoded) =
        decode_native_sav_with_encoding(raw, ctx.boot_static_databases, ctx.text_encoding)
    else {
        return Ok(NativeSavImportOutcome::NotNativeOrInvalid);
    };
    if !decoded.has_playable_map() {
        return Ok(NativeSavImportOutcome::VariableOnly(decoded.title));
    }
    let snapshot = import_decoded_native_sav_to_snapshot(&decoded, ctx, assets)?;
    Ok(NativeSavImportOutcome::Imported(Box::new(snapshot)))
}

/// Imports an already-decoded playable [`DecodedNativeSav`] (`has_playable_map() == true`)
/// into a complete [`EngineSnapshot`].
pub(crate) fn import_decoded_native_sav_to_snapshot(
    decoded: &DecodedNativeSav,
    ctx: &NativeSavImportCtx<'_>,
    assets: &mut dyn AssetHost,
) -> Result<EngineSnapshot, EngineError> {
    let map_id = decoded.map_id;
    let hero_tile = decoded.hero_tile();
    let tick_count = u64::from(decoded.world.systems.number(29).max(0) as u32).saturating_mul(60);

    let mut world = decoded.world.clone();
    world
        .databases
        .hydrate_from_boot_static(ctx.boot_static_databases);
    world.active_map_id = Some(map_id);
    world.text_encoding = ctx.text_encoding;

    let scene = build_scene_from_native(decoded, &mut world, ctx, assets)?;
    let pictures = build_pictures_from_native(decoded, &world, ctx, assets)?;
    let audio = build_audio_from_native(decoded, &mut world, ctx, assets);
    let mut vm = Vm::new(ctx.vm_config);
    if let Some(policy) = decoded.media.input_policy {
        vm.input_policy = policy;
    }

    Ok(EngineSnapshot {
        header: SaveHeader {
            format_version: SAVE_FORMAT_VERSION,
            game_identity: ctx.game_identity.to_owned(),
            origin: SaveOrigin::NativeSav,
            sav_title: Some(decoded.title.clone()),
            map_id,
            tick_count,
            player_tile: hero_tile,
            variable_patch_only: false,
        },
        world,
        vm,
        scene: Some(scene),
        pictures,
        audio,
    })
}

fn decode_blend(raw: i32) -> BlendMode {
    match raw {
        1 => BlendMode::Add,
        2 => BlendMode::Sub,
        3 => BlendMode::Multiply,
        _ => BlendMode::Normal,
    }
}

fn make_wolf_path(resolved: String) -> WolfString {
    let mut raw = resolved.as_bytes().to_vec();
    raw.push(0);
    WolfString {
        raw,
        text: resolved,
        encoding: TextEncoding::Utf8,
        span: Span::new(0, 0),
    }
}

fn build_active_route(
    route: &NativeMoveRoute,
    cursor: i16,
    wait_frames: i32,
    forced: bool,
) -> Option<ActiveRoute> {
    if route.commands.is_empty() {
        return None;
    }
    let repeat = route.repeat();
    let skip_blocked = route.skip_blocked();
    let cursor_usize = usize::try_from(cursor).unwrap_or(0);
    if !repeat && cursor_usize >= route.commands.len() && wait_frames <= 0 {
        return None;
    }
    let cursor = if repeat && cursor_usize >= route.commands.len() {
        0
    } else {
        cursor_usize.min(route.commands.len())
    };
    let commands = route
        .commands
        .iter()
        .map(|cmd| RouteCommand {
            span: Span::new(0, 0),
            opcode: cmd.opcode,
            args: cmd.args.clone(),
        })
        .collect();
    Some(ActiveRoute {
        commands,
        cursor,
        repeat,
        skip_blocked,
        wait_frames: wait_frames.max(0),
        path_goal: None,
        path_nodes: VecDeque::new(),
        forced,
        path_avoid_events: true,
        path_allow_diagonal: false,
    })
}

fn apply_native_chara_to_actor(
    actor: &mut ActorState,
    chara: &NativeChara,
    tile_px: u32,
    text_encoding: TextEncoding,
    assets: &dyn AssetHost,
    is_map_event: bool,
) {
    actor.position = chara.half_pos;
    let q_scale = (tile_px as i32) * 2;
    actor.render_quarters = [
        chara.half_pos[0].saturating_mul(q_scale),
        chara.half_pos[1].saturating_mul(q_scale),
    ];
    actor.height_offset = chara.height_offset;
    if (1..=9).contains(&chara.direction) && chara.direction != 5 {
        actor.direction = chara.direction;
    }
    if (0..=4).contains(&chara.frame) {
        actor.frame = chara.frame;
    }
    if let Some(sf) = chara.standing_frame
        && (0..=4).contains(&sf)
    {
        actor.standing_frame = sf;
    }
    actor.opacity = chara.opacity.clamp(0, 255) as u8;
    actor.blend = decode_blend(i32::from(chara.blend));
    actor.step_anim = chara.step_anim;
    actor.through = chara.through;
    actor.direction_fix = chara.direction_fix;
    actor.above_player = chara.above_player;
    actor.walk_anim = chara.walk_anim_flag.unwrap_or(!chara.walk_anim_off);
    if let Some(sw) = chara.step_width
        && matches!(sw, 1 | 2)
    {
        actor.step_width = sw;
    }
    if (0..=6).contains(&chara.move_speed) {
        actor.move_speed = chara.move_speed as u8;
    }
    if (0..=6).contains(&chara.move_frequency) {
        actor.move_frequency = chara.move_frequency as u8;
    }
    if (0..=6).contains(&chara.anim_speed) {
        actor.anim_speed = chara.anim_speed as u8;
    }
    if (0..=4).contains(&chara.move_type) {
        actor.move_type = chara.move_type as u8;
    }
    actor.step = None;
    actor.jump = None;

    // Native `GamePro.exe` (`0xa052f2`, `0xa0550c`, `0xa06468`): `[Chara+0xba]` (`hidden_flag`)
    // is the `op=173` (`EraseEvent`) flag. Only erased map events set it to `1`; active
    // graphicless logic/trigger events always keep `hidden_flag == 0`.
    if is_map_event && chara.hidden_flag != 0 {
        actor.erased = true;
        actor.active_page = None;
        actor.tile_id = -1;
        actor.graphic.clear();
        actor.route = None;
        actor.page_route = None;
        actor.overlay_graphics.clear();
        return;
    }
    actor.erased = false;

    actor.tile_id = chara.tile_id;
    let resolved_graphic = chara.graphic.resolve_asset(text_encoding, Some(assets));
    if chara.tile_id >= 0 {
        actor.graphic.clear();
    } else if !resolved_graphic.is_empty() {
        actor.graphic = resolved_graphic;
    }

    // Restore active forced (`op=201`) and autonomous page custom move routes (`[Chara+0x7c]` /
    // `[Chara+0x90]`, verified against `GamePro.exe` `0x9fb520` / `0xa11450`).
    if chara.forced_route_active {
        if !chara.saved_page_route.is_empty() {
            actor.page_route = build_active_route(
                &chara.saved_page_route,
                chara.saved_page_route_cursor,
                0,
                false,
            );
        }
        actor.route = build_active_route(
            &chara.active_route,
            chara.active_route_cursor,
            chara.route_wait_frames,
            true,
        )
        .or_else(|| actor.page_route.clone());
    } else if !chara.active_route.is_empty() {
        let restored = build_active_route(
            &chara.active_route,
            chara.active_route_cursor,
            chara.route_wait_frames,
            false,
        );
        actor.route = restored.clone();
        if is_map_event && chara.move_type == 1 {
            actor.page_route = restored;
        }
    } else if actor.move_type != 1 {
        actor.route = None;
    }
}

fn direction_reverse_delta(dir: i32, step: i32) -> [i32; 2] {
    let s = step.max(1);
    match dir {
        1 => [s, -s],
        2 => [0, -s],
        3 => [-s, -s],
        4 => [s, 0],
        6 => [-s, 0],
        7 => [s, s],
        8 => [0, s],
        9 => [-s, s],
        _ => [0, 0],
    }
}

fn build_scene_from_native(
    decoded: &DecodedNativeSav,
    world: &mut WorldState,
    ctx: &NativeSavImportCtx<'_>,
    assets: &mut dyn AssetHost,
) -> Result<MapScene, EngineError> {
    let map_id = decoded.map_id;
    let map_path = resolve_map_path(world, map_id)?;
    let raw_map_bytes = assets.read_bytes(&map_path)?;
    let map_bytes = unprotect_map_data(&raw_map_bytes);
    let parsed = parse_map(&map_bytes, ctx.parse_opts).map_err(|source| EngineError::Data {
        path: map_path,
        source,
    })?;
    let map = parsed.value;
    let mut tileset = ctx
        .tilesets
        .tilesets
        .get(map.tileset as usize)
        .cloned()
        .ok_or_else(|| {
            EngineError::Boot(format!(
                "native sav map {map_id} references missing tileset {}",
                map.tileset
            ))
        })?;

    // Apply Section 2 base tile & autotile graphic overrides if present.
    if !decoded.map.base_tile.is_empty()
        && let Some(slot0) = tileset.images.first_mut()
    {
        let resolved = decoded
            .map
            .base_tile
            .resolve_asset(ctx.text_encoding, Some(assets));
        if !resolved.is_empty() {
            *slot0 = make_wolf_path(resolved);
        }
    }
    for (idx, auto_raw) in decoded.map.autotiles.iter().enumerate() {
        if !auto_raw.is_empty()
            && let Some(slot) = tileset.images.get_mut(idx + 1)
        {
            let resolved = auto_raw.resolve_asset(ctx.text_encoding, Some(assets));
            if !resolved.is_empty() {
                *slot = make_wolf_path(resolved);
            }
        }
    }
    if !decoded.map.tile_flags.is_empty() && decoded.map.tile_flags.len() == tileset.flags.len() {
        tileset.flags.clone_from(&decoded.map.tile_flags);
    }

    let hero_tile = decoded.hero_tile();
    let mut scene = MapScene::load(
        map_id,
        &map,
        tileset,
        Some(ctx.game_config),
        hero_tile,
        world,
    )?;

    // Apply Section 2 tile overrides when dimensions match the parsed `.mps` buffer.
    let expected_tiles = (scene.layers as usize)
        .saturating_mul(scene.width as usize)
        .saturating_mul(scene.height as usize);
    if let Some(ref sav_tiles) = decoded.map.tiles
        && sav_tiles.len() == expected_tiles
    {
        scene.tiles = Some(sav_tiles.clone());
    }

    // Select event pages from restored WorldState first so active_page already aligns on tick 1
    // and subsequent `reselect_all_pages_mut` preserves restored positions/graphics.
    scene.reselect_all_pages_mut(world, false)?;

    // Apply Section 2 per-event character state overrides.
    let tile_px = scene.tile_px;
    for ev_chara in &decoded.map.events {
        if let Ok(ev_id) = u32::try_from(ev_chara.id)
            && let Some(rt) = scene.events.get_mut(&ev_id)
        {
            apply_native_chara_to_actor(
                &mut rt.actor,
                ev_chara,
                tile_px,
                ctx.text_encoding,
                assets,
                true,
            );
        }
    }

    apply_native_party_and_camera(&mut scene, decoded, world, ctx, assets);
    Ok(scene)
}

fn apply_native_party_and_camera(
    scene: &mut MapScene,
    decoded: &DecodedNativeSav,
    world: &mut WorldState,
    ctx: &NativeSavImportCtx<'_>,
    assets: &mut dyn AssetHost,
) {
    let tile_px = scene.tile_px;
    // Apply Section 5 hero, party followers, and caterpillar trail history.
    apply_native_chara_to_actor(
        &mut scene.player,
        &decoded.hero.hero,
        tile_px,
        ctx.text_encoding,
        assets,
        false,
    );
    scene
        .party_characters
        .insert(1, (scene.player.graphic.clone(), String::new()));

    for (idx, fol_chara) in decoded.hero.followers.iter().take(5).enumerate() {
        let follower_id = -3 - idx as i32;
        let party_slot = 2 + idx as i32;
        if let Some(follower) = scene.party_followers.get_mut(&follower_id) {
            apply_native_chara_to_actor(
                follower,
                fol_chara,
                tile_px,
                ctx.text_encoding,
                assets,
                false,
            );
            scene
                .party_characters
                .insert(party_slot, (follower.graphic.clone(), String::new()));
        }
    }
    scene.caterpillar_enabled = decoded.hero.caterpillar_enabled;
    scene.party_flag = decoded.hero.party_flag;

    let mut cursor = scene.player.position;
    let step_w = scene.player.step_width.max(1);
    for &dir in &decoded.hero.trail {
        if (1..=9).contains(&dir) && dir != 5 {
            let delta = direction_reverse_delta(dir, step_w);
            cursor = [
                cursor[0].saturating_add(delta[0]),
                cursor[1].saturating_add(delta[1]),
            ];
            scene.player_trail.push_back((cursor, dir as i16));
        }
    }
    for &delta in &decoded.hero.pixel_trail {
        scene.player_pixel_trail.push_back(delta);
    }

    // Hydrate parallax, fog, shadows, and camera position while preserving Section 3 overrides
    // (`Sys[66..=68]` / `SysS[30]` parallax and `Sys[61..=65]` / `SysS[31]` fog).
    let saved_parallax_id = world.systems.number(66);
    let saved_parallax_sx = world.systems.number(67);
    let saved_parallax_sy = world.systems.number(68);
    let saved_parallax_path = world.systems.string(30).to_owned();
    let mut parallax = MapParallaxState::load_for_map(decoded.map_id, world, None);
    if !saved_parallax_path.is_empty() {
        let normalized = saved_parallax_path.trim().replace('\\', "/");
        parallax.path = normalized.clone();
        parallax.parallax_id = saved_parallax_id;
        parallax.scroll_x = saved_parallax_sx;
        parallax.scroll_y = saved_parallax_sy;
        parallax.last_sys_str30 = normalized;
        parallax.sync_to_world(world);
    } else if saved_parallax_id == -1 {
        parallax = MapParallaxState::default();
        parallax.sync_to_world(world);
    } else {
        if saved_parallax_id >= 0 && saved_parallax_id != parallax.parallax_id {
            parallax.sync_from_world(world);
        } else {
            parallax.sync_to_world(world);
        }
        if saved_parallax_sx != 0 || saved_parallax_sy != 0 {
            parallax.scroll_x = saved_parallax_sx;
            parallax.scroll_y = saved_parallax_sy;
            world.systems.set_number(67, saved_parallax_sx);
            world.systems.set_number(68, saved_parallax_sy);
        }
    }
    if !parallax.path.is_empty()
        && let Ok(dims) = assets.image_dimensions(&parallax.path)
    {
        parallax.image_size = dims;
    }
    scene.parallax = parallax;

    scene.fog.sync_from_world(world);
    if !scene.fog.path.is_empty()
        && scene.fog.image_size == [0, 0]
        && let Some((_, dims)) = resolve_fog_image_dimensions(&scene.fog.path, &mut |p| {
            assets.image_dimensions(p).map_err(|e| e.to_string())
        })
    {
        scene.fog.image_size = dims;
    }
    scene.sync_autotile_dimensions(|p| assets.image_dimensions(p).map_err(|e| e.to_string()));
    scene.sync_shadows_from_world(world);
    scene.sync_camera_center_offset(world);

    let max_cam_x =
        (scene.width.saturating_mul(scene.tile_px)).saturating_sub(ctx.viewport[0]) as i32;
    let max_cam_y =
        (scene.height.saturating_mul(scene.tile_px)).saturating_sub(ctx.viewport[1]) as i32;
    scene.camera.position = [
        decoded.map.camera_pos[0].clamp(0, max_cam_x.max(0)),
        decoded.map.camera_pos[1].clamp(0, max_cam_y.max(0)),
    ];
    scene.last_viewport = ctx.viewport;
    if let Some((center, percent)) = decoded.map.zoom {
        scene.set_scene_zoom(Some(crate::render_scene::SceneZoom {
            center: [center[0] as f32, center[1] as f32],
            scale_percent: percent as f32,
        }));
    }
    scene.sync_actor_props_to_world(world);
    world.systems.set_number(104, scene.camera.position[0]);
    world.systems.set_number(105, scene.camera.position[1]);
}

fn build_pictures_from_native(
    decoded: &DecodedNativeSav,
    world: &WorldState,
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
        import_single_native_picture(pic, &mut pictures, &env, assets);
    }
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

fn import_single_native_picture(
    pic: &NativePicture,
    pictures: &mut PictureManager,
    env: &PictureRestoreEnv<'_>,
    assets: &mut dyn AssetHost,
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
        // Generated window (`NineSlice` skin or procedural `<SQUARE>`/`<GRADATION>` shape):
        // in native `.sav` Section 6, `div_x` and `div_y` store pixel `[width, height]`.
        let raw_trimmed = pic.content.raw_bytes().trim_ascii();
        if raw_trimmed.starts_with(b"<") {
            let spec_text = pic.content.decode_picture_text(env.text_encoding);
            let trimmed = spec_text.trim();
            if let Ok(mut source) = parse_generated_window_spec(trimmed, pic.div_x, pic.div_y) {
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
            return;
        }
        let path = pic.content.resolve_asset(env.text_encoding, Some(assets));
        if path.is_empty() {
            return;
        }
        let Ok(skin_size) = assets.image_dimensions(&path) else {
            return;
        };
        let Ok(nine_slice) = NineSliceSpec::new(&path, skin_size, pic.div_x, pic.div_y) else {
            return;
        };
        pictures.restore_native_generated_picture(NativeGeneratedPicRestore {
            id: pic.id,
            path,
            source: PictureSource::NineSlice(nine_slice),
            common,
        });
        pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
        return;
    }

    match pic.pic_type {
        0 => {
            let (cut_rect, effective_path) = split_native_cut_prefix(&pic.content);
            let path = effective_path.resolve_asset(env.text_encoding, Some(assets));
            if path.is_empty() || path.starts_with('<') {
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
            let Ok(sheet_size) = assets.image_dimensions(&path) else {
                return;
            };
            let effective_cut =
                cut_rect.or_else(|| pic.crop_rect.map(|[cx, cy, cw, ch]| [cx, cw, cy, ch]));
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
        1 => {
            let text = pic.content.decode_picture_text(env.text_encoding);
            if text.is_empty() {
                return;
            }
            let Ok(layout) = layout_picture_text(
                &text,
                env.default_font_size,
                false,
                pictures,
                env.world,
                Some(assets),
                None,
            ) else {
                return;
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
                source_text: text,
                reveal,
                common,
            });
            pictures.apply_native_picture_effects(pic.id, effects_restore_from_native(pic));
        }
        _ => {}
    }
}

fn clamp_native_audio_track(
    bus: AudioBus,
    track: &NativeAudioTrack,
    text_encoding: TextEncoding,
    assets: &dyn AssetHost,
) -> Option<AudioSpec> {
    let path = track.path.resolve_asset(text_encoding, Some(assets));
    if path.is_empty() {
        return None;
    }
    // Uninitialized MSVC debug fields (0xCCCCCCCC = -858993460) clamp cleanly to defaults.
    let volume = if (0..=100).contains(&track.volume) {
        track.volume
    } else {
        100
    };
    let pitch = if (10..=400).contains(&track.pitch) {
        track.pitch as u32
    } else {
        100
    };
    let loop_start_ms = u32::try_from(track.loop_start_ms).unwrap_or(0);
    let pan = track.pan.clamp(-255, 255) as i16;
    Some(AudioSpec {
        bus,
        row: -2,
        path: Some(path),
        volume,
        duration: 0,
        group: track.channel.max(0),
        action: 0,
        seek_ms: 0,
        pan,
        pitch,
        loop_start_ms,
    })
}

fn build_audio_from_native(
    decoded: &DecodedNativeSav,
    world: &mut WorldState,
    ctx: &NativeSavImportCtx<'_>,
    assets: &dyn AssetHost,
) -> AudioController {
    let mut audio =
        AudioController::with_zero_is_default(ctx.game_config.audio_zero_volume_is_default());
    let _ = audio.sync_master_volumes(world);
    if let Some(ref bgm) = decoded.media.bgm
        && let Some(spec) = clamp_native_audio_track(AudioBus::Bgm, bgm, ctx.text_encoding, assets)
    {
        let _ = audio.apply_spec(spec, false);
    }
    for bgs in &decoded.media.bgs {
        if let Some(spec) = clamp_native_audio_track(AudioBus::Bgs, bgs, ctx.text_encoding, assets)
        {
            let _ = audio.apply_spec(spec, false);
        }
    }
    audio.sync_to_world(world);
    audio.clear_pending_commands();
    audio
}
