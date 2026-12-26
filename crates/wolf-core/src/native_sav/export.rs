//! Clean-room MPL-2.0 bidirectional PC native WOLF RPG Editor 2.x/3.x `.sav` encoder
//! ([`DecodedNativeSav`] / [`EngineSnapshot`] -> encrypted PC native `.sav` binary).
//!
//! Verified against `GamePro.exe` serialization routines (`0x9bb0c0`, `0x9ba090`, `0x953c20`,
//! `0xa07bd0`, `0x9613a0`, `0x9f1410`, `0xa025e0`, `0x9af0a0`, `0x950f10`, `0x94c2b0`).

use std::collections::BTreeMap;

use serde::Deserialize;
use wolf_data::TextEncoding;

use super::crypto::encrypt_native_sav;
use super::export_sections::{
    eval_zoom_current, key_assigns_from_world, write_sec1_xy_arrays, write_sec2_map,
    write_sec3_system, write_sec4_vars, write_sec5_hero, write_sec7_cdb, write_sec8_replay,
};
use super::reader::NativeSavPath;
use super::sections_pic::write_sec6_pictures;
use super::types::{
    NativeActorAutoFlash, NativeActorFlash, NativeActorShake, NativeAttachedPicture,
    NativeAudioTrack, NativeChara, NativeHeroState, NativeMapState, NativeMoveRoute,
    NativeReplayStream, NativeRouteCommand, NativeScalarTween, NativeSystemMedia, NativeZoomTween,
};
use super::writer::{SavWriter, compile_picture_text_bytes, encode_text_bytes};
use super::{DecodedNativeSav, SAV_MARKER};
use crate::audio::AudioController;
use crate::render_scene::BlendMode;
use crate::save::{EngineSnapshot, SaveError};
use crate::scene::{ActiveRoute, ActorState, MapScene};

/// Default native save schema version emitted by [`NativeSavExportOptions::default`] (WOLF 3.5+).
pub const DEFAULT_EXPORT_SAVE_VERSION: u16 = 158;
/// Default native encryption mode (`0x03`: LZ4 + MT19937 + 20-byte block swap).
pub const DEFAULT_EXPORT_ENCRYPTION_MODE: u8 = 0x03;

/// Configuration controlling PC native WOLF `.sav` binary export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSavExportOptions {
    /// Target WOLF `.sav` schema version (e.g. `128` for 2.x, `146` for 3.31, `158` for 3.5+,
    /// `160` for 3.7x).
    pub save_version: u16,
    /// Native encryption mode: `0x00` (2.x LCG), `0x01` (MT19937 raw), `0x02` (MT19937+LZ4),
    /// or `0x03` (MT19937+LZ4+20-byte swap).
    pub encryption_mode: u8,
    /// Sets header byte `6` to `0x55` (UTF-8) when `true`, or `0x00` (legacy MBCS) when `false`.
    pub is_utf8: bool,
    /// Legacy string codepage used when `is_utf8 == false` (`Cp932`/`Gbk`/`Big5`/`Cp1252`).
    pub text_encoding: TextEncoding,
    /// Optional override for the `.sav` header title (defaults to `snapshot.header.sav_title`,
    /// then `snapshot.header.game_identity`).
    pub title: Option<String>,
    /// Deterministic 20-byte header seed template (bytes `[4]`, `[6]`, `[7]`, `[8]` are always
    /// populated by [`encrypt_native_sav`]).
    pub header_seed: [u8; 20],
    /// Optional Section 8 WOLF replay stream (`flag == 1`); `None` writes normal `flag == 0`.
    pub replay: Option<NativeReplayStream>,
}

impl Default for NativeSavExportOptions {
    fn default() -> Self {
        Self {
            save_version: DEFAULT_EXPORT_SAVE_VERSION,
            encryption_mode: DEFAULT_EXPORT_ENCRYPTION_MODE,
            is_utf8: true,
            text_encoding: TextEncoding::Auto,
            title: None,
            header_seed: [
                0x12, 0x34, 0x00, 0x09, 0x00, 0x56, 0x00, 0x00, 0x00, 0x65, 0x00, 0x07, 0x00, 0x00,
                0x0D, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
            replay: None,
        }
    }
}

/// Encodes a [`DecodedNativeSav`] into a valid encrypted PC native WOLF `.sav` binary.
pub fn encode_native_sav(
    decoded: &DecodedNativeSav,
    opts: &NativeSavExportOptions,
) -> Result<Vec<u8>, SaveError> {
    if opts.encryption_mode > 0x03 {
        return Err(SaveError::CorruptSnapshot(format!(
            "unsupported native sav encryption mode {:#04x}",
            opts.encryption_mode
        )));
    }
    let sver = opts.save_version;
    let title = opts.title.as_deref().unwrap_or(decoded.title.as_str());
    let mut w = SavWriter::new(opts.is_utf8, opts.text_encoding);

    w.u8(SAV_MARKER);
    w.str_u16(title)?;
    w.u16(sver);

    let saved_map_id = u32::try_from(decoded.map.map_id).ok();
    let skip_tiles = decoded.world.systems.number(127) != 0;
    write_sec1_xy_arrays(&mut w, sver, &decoded.world)?;
    write_sec2_map(&mut w, sver, &decoded.map, skip_tiles)?;
    write_sec3_system(&mut w, sver, &decoded.world, &decoded.media)?;
    write_sec4_vars(&mut w, sver, saved_map_id, &decoded.world)?;
    write_sec5_hero(&mut w, sver, &decoded.hero)?;
    write_sec6_pictures(&mut w, sver, &decoded.pictures, &decoded.screen_mask_ops)?;
    write_sec7_cdb(&mut w, &decoded.world)?;
    let replay = opts.replay.as_ref().unwrap_or(&decoded.replay);
    write_sec8_replay(&mut w, replay)?;
    w.u8(SAV_MARKER);

    let payload = w.into_bytes();
    encrypt_native_sav(
        &payload,
        opts.encryption_mode,
        opts.is_utf8,
        opts.header_seed,
    )
    .ok_or_else(|| SaveError::CorruptSnapshot("failed to encrypt native sav payload".into()))
}

const fn blend_to_native_i16(blend: BlendMode) -> i16 {
    match blend {
        BlendMode::Normal => 0,
        BlendMode::Add => 1,
        BlendMode::Sub => 2,
        BlendMode::Multiply => 3,
    }
}

fn active_route_to_native(route: &ActiveRoute) -> (NativeMoveRoute, i16) {
    let mut flags = 0u8;
    if route.repeat {
        flags |= 0x01;
    }
    if route.skip_blocked {
        flags |= 0x02;
    }
    let commands = route
        .commands
        .iter()
        .map(|cmd| NativeRouteCommand {
            opcode: cmd.opcode,
            args: cmd.args.clone(),
            raw_tail: vec![0u8],
        })
        .collect();
    let cursor = route.cursor.min(i16::MAX as usize) as i16;
    (
        NativeMoveRoute {
            header: [0, 0, 0, 0, 0, flags],
            commands,
        },
        cursor,
    )
}

fn actor_to_native_chara(
    actor: &ActorState,
    id: i32,
    is_map_event: bool,
    attached_pictures: Vec<NativeAttachedPicture>,
    is_utf8: bool,
    text_encoding: TextEncoding,
) -> NativeChara {
    let forced_route_active = actor.route.as_ref().is_some_and(|r| r.forced);
    let (active_route, active_route_cursor, route_wait_frames) = match &actor.route {
        Some(r) => {
            let (nr, cur) = active_route_to_native(r);
            (nr, cur, r.wait_frames)
        }
        None => match &actor.page_route {
            Some(pr) => {
                let (nr, cur) = active_route_to_native(pr);
                (nr, cur, pr.wait_frames)
            }
            None => (NativeMoveRoute::default(), 0, 0),
        },
    };
    let (saved_page_route, saved_page_route_cursor) = match &actor.page_route {
        Some(pr) if forced_route_active => active_route_to_native(pr),
        _ => (NativeMoveRoute::default(), 0),
    };
    let overlay_graphics = actor
        .overlay_graphics
        .iter()
        .map(|(&layer, path)| {
            (
                layer,
                NativeSavPath {
                    raw: encode_text_bytes(path, is_utf8, text_encoding),
                    is_utf8,
                },
            )
        })
        .collect();
    // `[Chara+0xba]` is strictly the `op=173` EraseEvent flag (`0xa06468`), never set for
    // active graphicless logic/trigger events or party actors.
    let hidden_flag = u8::from(actor.erased);
    let erase_fade = Some(if is_map_event { [-1, -1] } else { [0, 0] });
    NativeChara {
        id,
        half_pos: actor.position,
        height_offset: actor.height_offset,
        hidden_flag,
        erase_fade,
        tile_id: actor.tile_id,
        graphic: NativeSavPath {
            raw: encode_text_bytes(&actor.graphic, is_utf8, text_encoding),
            is_utf8,
        },
        opacity: i16::from(actor.opacity),
        blend: blend_to_native_i16(actor.blend),
        direction: actor.direction,
        frame: actor.frame,
        forced_route_active,
        through: actor.through,
        active_route,
        saved_page_route,
        move_type: i16::from(actor.move_type),
        move_speed: i16::from(actor.move_speed),
        move_frequency: i16::from(actor.move_frequency),
        anim_speed: i16::from(actor.anim_speed),
        active_route_cursor,
        saved_page_route_cursor,
        direction_fix: actor.direction_fix,
        above_player: actor.above_player,
        walk_anim_off: !actor.walk_anim,
        walk_anim_flag: Some(actor.walk_anim),
        step_anim: actor.step_anim,
        auto_flash: actor.auto_flash.map(|af| NativeActorAutoFlash {
            channels: af.channels,
            period: af.period,
            phase: af.phase,
            sawtooth: af.sawtooth,
        }),
        step_width: Some(actor.step_width),
        opacity_offset: actor.opacity_offset,
        opacity_offset_tween: actor.opacity_offset_tween.map(|tw| NativeScalarTween {
            from: tw.from,
            to: tw.to,
            duration: tw.duration,
            remaining: tw.remaining,
        }),
        overlay_graphics,
        forced_cell: actor.forced_cell,
        masked: actor.masked,
        offset_x: actor.offset_x,
        offset_y: actor.offset_y,
        force_walk_anim: actor.force_walk_anim,
        standing_frame: Some(actor.standing_frame),
        page_base_direction: Some(actor.direction),
        attached_pictures,
        route_wait_frames,
        dynamic_clone_override: None,
        shadow_graphic: Some(actor.shadow_graphic),
        event_name_override: None,
        flash: actor.flash.map(|fl| NativeActorFlash {
            channels: fl.channels,
            duration: fl.duration,
            remaining: fl.remaining,
        }),
        shake: actor.shake.map(|sh| NativeActorShake {
            x: sh.x,
            y: sh.y,
            count: sh.count,
            leg: sh.leg,
            remaining: sh.remaining,
        }),
    }
}

#[derive(Deserialize)]
struct AudioExportView {
    bgm: AudioSlotView,
    #[serde(default)]
    bgs: BTreeMap<i32, AudioSlotView>,
}

#[derive(Deserialize)]
struct AudioSlotView {
    active: Option<AudioVoiceView>,
}

#[derive(Deserialize)]
struct AudioVoiceView {
    spec: crate::audio::AudioSpec,
}

fn export_audio_media(
    audio: &AudioController,
    is_utf8: bool,
    text_encoding: TextEncoding,
) -> NativeSystemMedia {
    let Ok(val) = serde_json::to_value(audio) else {
        return NativeSystemMedia::default();
    };
    let Ok(view) = serde_json::from_value::<AudioExportView>(val) else {
        return NativeSystemMedia::default();
    };
    let make_track = |channel: i32, spec: crate::audio::AudioSpec| -> Option<NativeAudioTrack> {
        let path = spec.path?;
        if path.is_empty() {
            return None;
        }
        Some(NativeAudioTrack {
            channel,
            path: NativeSavPath {
                raw: encode_text_bytes(&path, is_utf8, text_encoding),
                is_utf8,
            },
            volume: spec.volume,
            pitch: spec.pitch as i32,
            loop_start_ms: spec.loop_start_ms as i32,
            pan: i32::from(spec.pan),
        })
    };
    let bgm = view.bgm.active.and_then(|v| make_track(0, v.spec));
    let mut bgs = Vec::new();
    for (channel, slot) in view.bgs {
        if let Some(voice) = slot.active
            && let Some(track) = make_track(channel, voice.spec)
        {
            bgs.push(track);
        }
    }
    let bgm_sdb_index = if bgm.is_some() { -3 } else { -1 };
    let bgs_sdb_indices = if bgs.is_empty() {
        vec![(0, -1)]
    } else {
        bgs.iter().map(|t| (t.channel, -3)).collect()
    };
    NativeSystemMedia {
        bgm,
        bgs,
        bgm_sdb_index,
        bgs_sdb_indices,
        ..NativeSystemMedia::default()
    }
}

fn export_scene_and_hero(
    scene: Option<&MapScene>,
    zoom_tween: Option<NativeZoomTween>,
    mut attached_by_actor: BTreeMap<i32, Vec<NativeAttachedPicture>>,
    is_utf8: bool,
    text_encoding: TextEncoding,
) -> (NativeMapState, NativeHeroState) {
    let Some(sc) = scene else {
        return (
            NativeMapState {
                map_id: -1,
                camera_pos: [0, 0],
                width: 0,
                height: 0,
                layers: 3,
                tiles: None,
                base_tile: NativeSavPath::default(),
                autotiles: Vec::new(),
                tile_flags: Vec::new(),
                events: Vec::new(),
                zoom: None,
                zoom_tween: None,
                extra_words: Vec::new(),
            },
            NativeHeroState {
                hero: NativeChara {
                    id: -2,
                    erase_fade: Some([0, 0]),
                    ..NativeChara::default()
                },
                followers: Vec::new(),
                caterpillar_enabled: false,
                party_flag: true,
                trail: Vec::new(),
                pixel_trail: Vec::new(),
            },
        );
    };

    let make_path = |s: &str| NativeSavPath {
        raw: encode_text_bytes(s, is_utf8, text_encoding),
        is_utf8,
    };
    let base_tile = sc
        .tileset
        .base_image()
        .map_or_else(NativeSavPath::default, |ws| make_path(ws.as_str()));
    let autotiles = sc
        .tileset
        .images
        .iter()
        .skip(1)
        .map(|ws| make_path(ws.as_str()))
        .collect();
    let events = sc
        .events
        .iter()
        .map(|(&ev_id, rt)| {
            let aid = ev_id as i32;
            let attached = attached_by_actor.remove(&aid).unwrap_or_default();
            actor_to_native_chara(&rt.actor, aid, true, attached, is_utf8, text_encoding)
        })
        .collect();
    let zoom = zoom_tween.map(|zt| {
        let cur = eval_zoom_current(zt);
        ([cur[0], cur[1]], cur[2])
    });
    let map = NativeMapState {
        map_id: sc.map_id as i32,
        // Native `GamePro.exe` (`[CMap+0x1ae4/+0x1ae8]`, `0xa0b650`, `0xa54a96`): camera wire
        // coordinates are stored in quarter logical pixels (`logical_px * 4`).
        camera_pos: [
            sc.camera.position[0].saturating_mul(4),
            sc.camera.position[1].saturating_mul(4),
        ],
        width: sc.width as usize,
        height: sc.height as usize,
        layers: sc.layers as usize,
        tiles: sc.tiles.clone(),
        base_tile,
        autotiles,
        tile_flags: sc.tileset.flags.clone(),
        events,
        zoom,
        zoom_tween,
        extra_words: Vec::new(),
    };

    let hero_attached = attached_by_actor.remove(&-2).unwrap_or_default();
    let hero_chara =
        actor_to_native_chara(&sc.player, -2, false, hero_attached, is_utf8, text_encoding);
    let mut followers = Vec::new();
    for idx in 0..5i32 {
        let fid = -3 - idx;
        if let Some(f) = sc.party_followers.get(&fid) {
            let fol_attached = attached_by_actor.remove(&fid).unwrap_or_default();
            followers.push(actor_to_native_chara(
                f,
                fid,
                false,
                fol_attached,
                is_utf8,
                text_encoding,
            ));
        }
    }
    let trail = sc
        .player_trail
        .iter()
        .map(|&(_, dir)| i32::from(dir))
        .take(128)
        .collect();
    let pixel_trail = sc.player_pixel_trail.iter().copied().take(256).collect();
    let hero = NativeHeroState {
        hero: hero_chara,
        followers,
        caterpillar_enabled: sc.caterpillar_enabled,
        party_flag: sc.party_flag,
        trail,
        pixel_trail,
    };
    (map, hero)
}

/// Projects an [`EngineSnapshot`] into a structured [`DecodedNativeSav`] ready for inspection
/// or binary encoding via [`encode_native_sav`].
pub fn snapshot_to_decoded_native_sav(
    snapshot: &EngineSnapshot,
    opts: &NativeSavExportOptions,
) -> DecodedNativeSav {
    let encode_str = |s: &str| encode_text_bytes(s, opts.is_utf8, opts.text_encoding);
    let encode_pic_text = |s: &str| compile_picture_text_bytes(s, opts.is_utf8, opts.text_encoding);
    let zoom_tween = snapshot.pictures.export_native_scene_zoom();
    let attached_by_actor = snapshot.pictures.export_native_attached_pictures();
    let (map, hero) = export_scene_and_hero(
        snapshot.scene.as_ref(),
        zoom_tween,
        attached_by_actor,
        opts.is_utf8,
        opts.text_encoding,
    );
    let pictures =
        snapshot
            .pictures
            .export_native_pictures(&encode_str, &encode_pic_text, opts.is_utf8);
    let screen_mask_ops = snapshot
        .pictures
        .export_native_screen_mask_ops(&encode_str, opts.is_utf8);
    let mut media = export_audio_media(&snapshot.audio, opts.is_utf8, opts.text_encoding);
    media.screen_tone = snapshot.pictures.export_native_screen_tone();
    media.screen_filters = snapshot.pictures.export_native_screen_filters();
    media.key_assigns = key_assigns_from_world(&snapshot.world);
    media.input_policy = Some(snapshot.vm.input_policy);
    media.scroll_lock_mask = snapshot
        .scene
        .as_ref()
        .map_or(0, |sc| i32::from(sc.camera.lock_mask & 0x03));

    let mut world = snapshot.world.clone();
    if world.systems.number(29) == 0 && snapshot.header.tick_count > 0 {
        let secs = (snapshot.header.tick_count / 60).min(i32::MAX as u64) as i32;
        world.systems.set_number(29, secs);
    }
    let title = opts
        .title
        .clone()
        .or_else(|| snapshot.header.sav_title.clone())
        .unwrap_or_else(|| snapshot.header.game_identity.clone());
    let replay = opts.replay.clone().unwrap_or_default();
    let sec8_trail = replay.legacy_input_bytes();
    let map_id = u32::try_from(map.map_id).unwrap_or(0);

    DecodedNativeSav {
        title,
        save_version: opts.save_version,
        is_utf8: opts.is_utf8,
        map_id,
        map,
        media,
        hero,
        pictures,
        screen_mask_ops,
        sec8_trail,
        replay,
        world,
    }
}

/// Result of exporting an [`EngineSnapshot`] to an encrypted PC native WOLF `.sav` binary,
/// carrying fidelity metadata for host/frontend warning banners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSavExportResult {
    /// Encrypted PC native WOLF `.sav` binary bytes.
    pub bytes: Vec<u8>,
    /// `true` when the source [`EngineSnapshot`] was captured mid-event with an active VM call
    /// stack or blocking mid-event wait (`EngineSnapshot::has_active_mid_event_stack`). PC
    /// `Game.exe` does not persist VM stacks in `.sav` files, so callers should advise saving via
    /// the in-game native save menu (`op=220`) for complete event state.
    pub mid_event_lossy_warning: bool,
}

/// Converts a deterministic [`EngineSnapshot`] into an encrypted PC native WOLF `.sav` binary
/// together with export fidelity metadata (`mid_event_lossy_warning`).
pub fn export_snapshot_to_native_sav_with_metadata(
    snapshot: &EngineSnapshot,
    opts: &NativeSavExportOptions,
) -> Result<NativeSavExportResult, SaveError> {
    let mid_event_lossy_warning = snapshot.has_active_mid_event_stack();
    let decoded = snapshot_to_decoded_native_sav(snapshot, opts);
    let bytes = encode_native_sav(&decoded, opts)?;
    Ok(NativeSavExportResult {
        bytes,
        mid_event_lossy_warning,
    })
}

/// Converts a deterministic [`EngineSnapshot`] into an encrypted PC native WOLF `.sav` binary.
pub fn export_snapshot_to_native_sav(
    snapshot: &EngineSnapshot,
    opts: &NativeSavExportOptions,
) -> Result<Vec<u8>, SaveError> {
    export_snapshot_to_native_sav_with_metadata(snapshot, opts).map(|res| res.bytes)
}
