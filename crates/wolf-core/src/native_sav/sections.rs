//! Native WOLF `.sav` binary section parsers (Sections 1..=5, 7, 8) matching `GamePro.exe`
//! (`sub_99A710` / `0x954140` / `0xa08550` / `0x9644f0` / `0x9f1c80` / `0xa028b0` / `0x950ff0`
//! / `0x94c300`).

use std::collections::BTreeMap;

use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

use super::reader::SavReader;
use super::sections_chara::read_chara;
use super::types::{
    DEFAULT_NATIVE_KEY_ASSIGNS, NativeAudioTrack, NativeBlurTween, NativeHeroState, NativeHsbTween,
    NativeMapState, NativeReplayEntry, NativeReplayStream, NativeScreenFilters, NativeSystemMedia,
    NativeZoomTween, pad_mask_to_sys_code,
};
use super::{CDB_MARKER, CDB_TYPE_SEPARATOR};
use crate::host::InputPolicy;
use crate::picture::ScreenToneFlash;
use crate::world::WorldState;

/// Hard cap on decoded map tiles (`layers * width * height`) to bound untrusted save imports.
const MAX_SAV_TILES: usize = 4_000_000;
/// Hard cap on decoded Section 8 replay entries.
const MAX_REPLAY_ENTRIES: usize = 1_000_000;
/// Bit order of the 7 `(logical, player)` button enable pairs in Section 3 `sver >= 141`
/// (`GamePro.exe` `0x96ad60..0x96ae15`, `0xa29dc0..0xa29e6c`):
/// Decide, Cancel, Sub, Down, Left, Right, Up.
pub(super) const INPUT_POLICY_BUTTON_BITS: [u8; 7] = [0x01, 0x02, 0x04, 0x10, 0x20, 0x40, 0x80];
/// WOLF `SysS[]` slot indices corresponding to `CSystem+0xc48` 5-entry font vector
/// (`GamePro.exe` `SetSysString` `0x9f70a9..0x9f71bc`, `GetSysString` `0x9f7913..0x9f7ad2`).
pub(super) const FONT_SYS_STRING_SLOTS: [i32; 5] = [62, 63, 64, 65, 67];

fn read_sys_i32_if(
    r: &mut SavReader<'_>,
    sver: u16,
    min_ver: u16,
    world: &mut WorldState,
    slot: i32,
) -> Option<()> {
    if sver >= min_ver {
        world.systems.set_number(slot, r.i32()?);
    }
    Some(())
}

fn read_sys_u8_if(
    r: &mut SavReader<'_>,
    sver: u16,
    min_ver: u16,
    world: &mut WorldState,
    slot: i32,
) -> Option<()> {
    if sver >= min_ver {
        world.systems.set_number(slot, i32::from(r.u8()?));
    }
    Some(())
}

fn read_xy_grid(r: &mut SavReader<'_>) -> Option<BTreeMap<u32, BTreeMap<u32, i32>>> {
    let nr = usize::from(r.u16()?);
    let mut grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
    for x in 0..nr {
        let nc = usize::from(r.u16()?);
        let mut col = BTreeMap::new();
        for y in 0..nc {
            let v = r.i32()?;
            if v != 0 {
                col.insert(y as u32, v);
            }
        }
        if !col.is_empty() {
            grid.insert(x as u32, col);
        }
    }
    Some(grid)
}

pub(super) fn read_sec1_xy_arrays(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
) -> Option<()> {
    if sver < 147 {
        return Some(());
    }
    let c1 = r.count_i32()?;
    for _ in 0..c1 {
        let key = r.i32()?;
        let grid = read_xy_grid(r)?;
        if !grid.is_empty() {
            world.xy_arrays_num.insert(key, grid);
        }
    }
    let c2 = r.count_i32()?;
    for _ in 0..c2 {
        let key = r.str_u32()?;
        let grid = read_xy_grid(r)?;
        if !grid.is_empty() && !key.is_empty() {
            world.xy_arrays_str.insert(key, grid);
        }
    }
    Some(())
}

fn read_sec2_tile_flags(r: &mut SavReader<'_>, sver: u16) -> Option<Vec<i32>> {
    let n_tags = r.count_i32()?;
    if n_tags > MAX_SAV_TILES {
        return None;
    }
    let mut tile_flags = Vec::with_capacity(n_tags.min(4096));
    if sver >= 100 {
        let raw_flags = r.take(n_tags.checked_mul(4)?)?;
        for &chunk in raw_flags.as_chunks::<4>().0 {
            tile_flags.push(i32::from_le_bytes(chunk));
        }
    } else {
        let raw_flags = r.take(n_tags)?;
        for &b in raw_flags {
            tile_flags.push(i32::from(b));
        }
    }
    Some(tile_flags)
}

pub(super) fn read_sec2_map(r: &mut SavReader<'_>, sver: u16) -> Option<NativeMapState> {
    let map_id = r.i32()?;
    let cam_x = r.i32()?;
    let cam_y = r.i32()?;
    let (mut width, mut height, mut layers, mut tiles) = (0usize, 0usize, 3usize, None);
    if sver >= 105 {
        width = usize::try_from(r.i32()?).ok()?;
        height = usize::try_from(r.i32()?).ok()?;
        layers = if sver >= 147 {
            usize::try_from(r.i32()?).ok()?
        } else {
            3
        };
        if r.peek_i32()? == -1 {
            r.skip(4)?;
        } else {
            let tile_count = layers.checked_mul(width)?.checked_mul(height)?;
            if tile_count > MAX_SAV_TILES {
                return None;
            }
            let raw_tiles = r.take(tile_count.checked_mul(4)?)?;
            let mut decoded_tiles = Vec::with_capacity(tile_count);
            for &chunk in raw_tiles.as_chunks::<4>().0 {
                decoded_tiles.push(i32::from_le_bytes(chunk));
            }
            tiles = Some(decoded_tiles);
        }
    }
    let base_tile = r.path_u32()?;
    let n_auto = if sver >= 138 {
        31
    } else if sver >= 115 {
        15
    } else {
        7
    };
    let mut autotiles = Vec::with_capacity(n_auto);
    for _ in 0..n_auto {
        autotiles.push(r.path_u32()?);
    }
    let tile_flags = read_sec2_tile_flags(r, sver)?;
    let n_ev = r.count_i32()?;
    let mut events = Vec::with_capacity(n_ev.min(4096));
    for _ in 0..n_ev {
        let mut ch = read_chara(r, sver)?;
        if sver >= 156 {
            let flag = r.u8()?;
            if flag != 0 {
                ch.event_name_override = Some((flag, r.path_u16()?));
            }
        }
        events.push(ch);
    }
    let mut zoom = None;
    let mut zoom_tween = None;
    let mut extra_words = Vec::new();
    if sver >= 114 {
        let mut z = [0i32; 11];
        for slot in &mut z {
            *slot = r.i32()?;
        }
        // GamePro.exe `0xa0d3d4..0xa0d4b6`:
        // `[to_cx, from_cx, to_cy, from_cy, to_pct, from_pct, dur, rem, cur_cx, cur_cy, cur_pct]`.
        if z[10] > 0 && z[10] != 100 {
            zoom = Some(([z[8], z[9]], z[10]));
        }
        if (z[6] > 0 && z[7] > 0) || (z[4] > 0 && z[4] != 100) {
            zoom_tween = Some(NativeZoomTween {
                from: [z[1], z[3], z[5]],
                to: [z[0], z[2], z[4]],
                duration: z[6],
                remaining: z[7],
            });
        }
        let n_extra = r.count_i32()?;
        extra_words.reserve(n_extra.min(256));
        for _ in 0..n_extra {
            extra_words.push(r.i32()?);
        }
    }
    Some(NativeMapState {
        map_id,
        camera_pos: [cam_x, cam_y],
        width,
        height,
        layers,
        tiles,
        base_tile,
        autotiles,
        tile_flags,
        events,
        zoom,
        zoom_tween,
        extra_words,
    })
}

fn read_sec3_screen_tone(r: &mut SavReader<'_>) -> Option<ScreenToneFlash> {
    // 32-byte screen tone & flash block (`Game.exe` `0x8f4..0x914`, `0x4b0398..0x4b057d`).
    let current_tone = [r.i16()?, r.i16()?, r.i16()?];
    let target_tone = [r.i16()?, r.i16()?, r.i16()?];
    let start_tone = [r.i16()?, r.i16()?, r.i16()?];
    let raw_tone_rem = r.i16()?;
    let raw_tone_dur = r.i16()?;
    let flash_rgb = [r.i16()?, r.i16()?, r.i16()?];
    let raw_flash_rem = r.i16()?;
    let raw_flash_dur = r.i16()?;
    let (tone_remaining, tone_duration) = if raw_tone_rem < 0 || raw_tone_dur <= 0 {
        (-1, if raw_tone_dur > 0 { raw_tone_dur } else { 1 })
    } else {
        (raw_tone_rem, raw_tone_dur)
    };
    let (flash_remaining, flash_duration) = if raw_flash_rem <= 0 || raw_flash_dur <= 0 {
        (0, 1)
    } else {
        (raw_flash_rem, raw_flash_dur)
    };
    Some(ScreenToneFlash {
        current_tone,
        target_tone,
        start_tone,
        tone_remaining,
        tone_duration,
        flash_rgb,
        flash_remaining,
        flash_duration,
    })
}

fn read_sec3_system_base(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
    media: &mut NativeSystemMedia,
) -> Option<()> {
    r.skip(2)?;
    world.systems.set_number(29, r.i32()?);
    r.skip(4)?;
    media.bgm_sdb_index = r.i32()?;
    media.bgs_sdb_indices.clear();
    if sver < 147 {
        media.bgs_sdb_indices.push((0, r.i32()?));
    } else {
        let cnt = r.count_i32()?;
        media.bgs_sdb_indices.reserve(cnt.min(64));
        for _ in 0..cnt {
            media.bgs_sdb_indices.push((r.i32()?, r.i32()?));
        }
    }
    media.game_speed_scale_bits = r.u32()?;
    media.system_extra_word = r.i32()?;
    for idx in [0, 1, 2, 3, 4, 17, 18, 19, 7] {
        world.systems.set_number(idx, r.i32()?);
    }
    media.screen_tone = read_sec3_screen_tone(r)?;
    world.systems.set_number(8, r.i32()?);
    for idx in [66, 67, 68, 61, 62, 63, 64, 65] {
        world.systems.set_number(idx, r.i32()?);
    }
    r.skip(1)?;
    world.systems.set_number(36, i32::from(r.i16()?));
    world.systems.set_number(15, r.i32()?);
    world.systems.set_number(16, r.i32()?);
    world.systems.set_number(5, i32::from(r.i16()?));
    world.systems.set_number(6, i32::from(r.i16()?));
    world.systems.set_number(40, i32::from(r.i16()?));
    world.systems.set_number(41, i32::from(r.i16()?));
    world.systems.set_number(9, r.i32()?);
    world.systems.set_number(11, r.i32()?);
    world.systems.set_number(10, r.i32()?);
    world.systems.set_number(14, i32::from(r.i8()?));
    r.skip_if(sver <= 96, 4)?;
    media.scroll_lock_mask = r.i32()?;
    if sver >= 98 {
        world.systems.set_number(21, r.i32()?);
        world.systems.set_number(73, r.i32()?);
    }
    Some(())
}

fn read_sec3_audio_v108(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
    media: &mut NativeSystemMedia,
) -> Option<()> {
    let bgm_path = r.path_u16()?;
    let bgm_vol = r.i32()?;
    let bgm_pitch = r.i32()?;
    let bgm_loop_start_ms = r.i32()?;
    // GamePro.exe `0x9629f2` / `0x9f4643`: `[CSystem+0xd90]` is `Sys[93]` BGM pan (`-255..=255`).
    let bgm_pan = if sver >= 147 { r.i32()? } else { 0 };
    if sver >= 147 {
        world.systems.set_number(93, bgm_pan.clamp(-255, 255));
    }
    if !bgm_path.is_empty() {
        media.bgm = Some(NativeAudioTrack {
            channel: 0,
            path: bgm_path,
            volume: bgm_vol,
            pitch: bgm_pitch,
            loop_start_ms: bgm_loop_start_ms,
            pan: bgm_pan,
        });
    }
    if sver < 147 {
        let bgs_path = r.path_u16()?;
        let bgs_vol = r.i32()?;
        let bgs_pitch = r.i32()?;
        let bgs_loop_start_ms = r.i32()?;
        if !bgs_path.is_empty() {
            media.bgs.push(NativeAudioTrack {
                channel: 0,
                path: bgs_path,
                volume: bgs_vol,
                pitch: bgs_pitch,
                loop_start_ms: bgs_loop_start_ms,
                pan: 0,
            });
        }
    } else {
        let cnt = r.count_i32()?;
        let mut first_bgs_pan = None;
        for _ in 0..cnt {
            let channel = r.i32()?;
            let bgs_path = r.path_u16()?;
            let bgs_vol = r.i32()?;
            let bgs_pitch = r.i32()?;
            let bgs_loop_start_ms = r.i32()?;
            // GamePro.exe `0x962aaa` / `0x9f46ba`: `[CSystem+0xd94][channel]` is `Sys[94]` BGS pan.
            let bgs_pan = r.i32()?;
            if !bgs_path.is_empty() {
                if first_bgs_pan.is_none() {
                    first_bgs_pan = Some(bgs_pan.clamp(-255, 255));
                }
                media.bgs.push(NativeAudioTrack {
                    channel,
                    path: bgs_path,
                    volume: bgs_vol,
                    pitch: bgs_pitch,
                    loop_start_ms: bgs_loop_start_ms,
                    pan: bgs_pan,
                });
            }
        }
        if let Some(pan) = first_bgs_pan {
            world.systems.set_number(94, pan);
        }
    }
    Some(())
}

fn read_sec3_key_assigns_v101(
    r: &mut SavReader<'_>,
    world: &mut WorldState,
    media: &mut NativeSystemMedia,
) -> Option<()> {
    let keys = [r.i32()?, r.i32()?, r.i32()?, r.i32()?, r.i32()?, r.i32()?];
    let eff = if keys == [0; 6] {
        DEFAULT_NATIVE_KEY_ASSIGNS
    } else {
        keys
    };
    media.key_assigns = eff;
    // GamePro.exe `0x9624b0..0x9625eb`: interleaved `(kbd, pad_mask)` pairs for Decide/Cancel/Sub
    // map to `Sys[52..=54]` (100+DIK) and `Sys[55..=57]` (`301..=320`) + `SysS[1..=6]` labels.
    for (sys_idx, raw_key) in [(52, eff[0]), (53, eff[2]), (54, eff[4])] {
        if (100..=355).contains(&raw_key) {
            world.systems.set_number(sys_idx, raw_key);
            world.sync_binding_label(sys_idx, raw_key);
        }
    }
    for (sys_idx, raw_mask) in [(55, eff[1]), (56, eff[3]), (57, eff[5])] {
        if let Some(code) = pad_mask_to_sys_code(raw_mask) {
            world.systems.set_number(sys_idx, code);
            world.sync_binding_label(sys_idx, code);
        }
    }
    Some(())
}

fn read_sec3_system_v100_to_v119(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
    media: &mut NativeSystemMedia,
) -> Option<()> {
    if sver >= 100 {
        media.system_graphic_override = (r.i32()?, r.i32()?, r.u8()?);
        let n_s = r.count_i32()?;
        for _ in 0..n_s {
            let _ = r.str_u32()?;
        }
        let n_i = r.count_i32()?;
        for i in 0..n_i {
            let val = r.i32()?;
            if i < 5 {
                world.systems.set_number(87 + i as i32, val);
            }
        }
        world.systems.set_number(22, r.i32()?);
        r.skip(8)?;
        world.systems.set_number(59, r.i32()?);
        world.systems.set_number(60, r.i32()?);
    }
    if sver >= 101 {
        read_sec3_key_assigns_v101(r, world, media)?;
    }
    if sver >= 102 {
        world.systems.set_number(37, i32::from(r.i16()?));
    }
    if sver >= 103 {
        // GamePro.exe `GetSysString` `0x9f754d`/`0x9f755e`: `CSystem+0xa04` = `SysS[26]` (text
        // prefix), `CSystem+0xa1c` = `SysS[27]` (text suffix).
        for slot in [26, 27] {
            let s = r.str_u16()?;
            if !s.is_empty() {
                let _ = world.systems.set_string(slot, s);
            }
        }
    }
    read_sys_i32_if(r, sver, 104, world, 28)?;
    if sver >= 106 {
        for slot in [100, 101, 102] {
            world.systems.set_number(slot, r.i32()?);
        }
    }
    if sver >= 108 {
        read_sec3_audio_v108(r, sver, world, media)?;
    }
    if sver >= 109 {
        // GamePro.exe `GetSysString` `0x9f756f`/`0x9f7580`: `CSystem+0xa84` = `SysS[30]` (map
        // parallax image path), `CSystem+0xa9c` = `SysS[31]` (map fog image path).
        for slot in [30, 31] {
            let s = r.str_u16()?;
            if !s.is_empty() {
                let _ = world.systems.set_string(slot, s);
            }
        }
        world.systems.set_number(74, i32::from(r.u8()? != 0));
    }
    if sver >= 110 {
        media.map_draw_enabled = r.u8()? != 0;
    }
    if sver >= 119 {
        // `CSystem+0xab4/+0xae4/+0xacc`: legacy custom window/skin path slots unused by modern runtime.
        for _ in 0..3 {
            let _ = r.str_u16()?;
        }
    }
    Some(())
}

fn read_sec3_system_v120_to_v136(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
) -> Option<()> {
    read_sys_i32_if(r, sver, 121, world, 34)?;
    read_sys_i32_if(r, sver, 122, world, 42)?;
    read_sys_i32_if(r, sver, 124, world, 49)?;
    read_sys_i32_if(r, sver, 126, world, 23)?;
    read_sys_i32_if(r, sver, 128, world, 121)?;
    if sver >= 129 {
        world.systems.set_number(123, r.i32()?);
        world.systems.set_number(125, r.i32()?);
    }
    read_sys_i32_if(r, sver, 130, world, 122)?;
    read_sys_i32_if(r, sver, 131, world, 127)?;
    if sver >= 132 {
        for slot in 129..=132 {
            world.systems.set_number(slot, r.i32()?);
        }
    }
    read_sys_u8_if(r, sver, 134, world, 134)?;
    read_sys_u8_if(r, sver, 136, world, 135)?;
    Some(())
}

fn read_sec3_filters_v137(
    r: &mut SavReader<'_>,
    world: &mut WorldState,
) -> Option<NativeScreenFilters> {
    // Exact `GamePro.exe` `0x963418..0x9637f8` layout (28 × i32 = 112 bytes):
    // `[sys139, enabled, map_hue_lock, screen_hue_lock]`, then block 0 (`to`/`remaining`),
    // then block 1 (`from`/`duration`).
    let sys_139 = r.i32()?;
    world.systems.set_number(139, sys_139.clamp(0, 1));
    let enabled = r.i32()? != 0;
    let map_hue_lock = r.i32()? != 0;
    let screen_hue_lock = r.i32()? != 0;

    let map_hsb_to = [r.i32()?, r.i32()?, r.i32()?];
    let map_blur_to = r.i32()?;
    let map_hsb_rem = r.i32()?;
    let map_blur_rem = r.i32()?;
    let scr_hsb_to = [r.i32()?, r.i32()?, r.i32()?];
    let scr_blur_to = r.i32()?;
    let scr_hsb_rem = r.i32()?;
    let scr_blur_rem = r.i32()?;

    let map_hsb_from = [r.i32()?, r.i32()?, r.i32()?];
    let map_blur_from = r.i32()?;
    let map_hsb_dur = r.i32()?;
    let map_blur_dur = r.i32()?;
    let scr_hsb_from = [r.i32()?, r.i32()?, r.i32()?];
    let scr_blur_from = r.i32()?;
    let scr_hsb_dur = r.i32()?;
    let scr_blur_dur = r.i32()?;

    Some(NativeScreenFilters {
        enabled,
        map_hsb: NativeHsbTween {
            from: map_hsb_from,
            to: map_hsb_to,
            duration: map_hsb_dur,
            remaining: map_hsb_rem,
            hue_lock: map_hue_lock,
        },
        map_blur: NativeBlurTween {
            from: map_blur_from,
            to: map_blur_to,
            duration: map_blur_dur,
            remaining: map_blur_rem,
        },
        screen_hsb: NativeHsbTween {
            from: scr_hsb_from,
            to: scr_hsb_to,
            duration: scr_hsb_dur,
            remaining: scr_hsb_rem,
            hue_lock: screen_hue_lock,
        },
        screen_blur: NativeBlurTween {
            from: scr_blur_from,
            to: scr_blur_to,
            duration: scr_blur_dur,
            remaining: scr_blur_rem,
        },
    })
}

fn read_sec3_input_policy_v141(r: &mut SavReader<'_>) -> Option<InputPolicy> {
    // Exact `GamePro.exe` `0x96ad60..0x96ae4f` / `0xa29ca0..0xa29e6f` layout (272 bytes):
    // 7 interleaved `(logical_enabled, player_enabled)` byte pairs, 256 raw key enable bytes,
    // `mouse_enabled`, `pad_enabled` (`1` = enabled, `0` = disabled).
    let raw_buttons = r.take(14)?;
    let raw_keys = r.take(256)?;
    let mouse_enabled = r.u8()? != 0;
    let pad_enabled = r.u8()? != 0;

    let mut logical_mask = 0u8;
    let mut player_mask = 0u8;
    for (idx, &bit) in INPUT_POLICY_BUTTON_BITS.iter().enumerate() {
        if raw_buttons[idx * 2] != 0 {
            logical_mask |= bit;
        }
        if raw_buttons[idx * 2 + 1] != 0 {
            player_mask |= bit;
        }
    }
    let mut keys_enabled = [0u64; 4];
    for (k, &en) in raw_keys.iter().enumerate() {
        if en != 0 {
            keys_enabled[k / 64] |= 1u64 << (k % 64);
        }
    }
    Some(InputPolicy {
        logical_mask,
        player_mask,
        keys_enabled,
        mouse_enabled,
        pad_enabled,
        ..InputPolicy::default()
    })
}

fn read_sec3_system_v137_plus(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
    media: &mut NativeSystemMedia,
) -> Option<()> {
    if sver >= 137 {
        media.screen_filters = read_sec3_filters_v137(r, world)?;
    }
    if sver >= 138 {
        r.skip(4)?; // `CSystem+0xc24`: transient message-frame cache
        world.systems.set_number(26, r.i32()?);
        world.systems.set_number(27, r.i32()?);
        world.systems.set_number(138, r.i32()?);
        // GamePro.exe `GetSysString` `0x9f7902`: `CSystem+0xc30` = `SysS[60]` (window title).
        let s60 = r.str_u32()?;
        if !s60.is_empty() {
            let _ = world.systems.set_string(60, s60);
        }
        // GamePro.exe `SetSysString` `0x9f70a9..0x9f71bc`: `CSystem+0xc48` 5-slot font table
        // maps to `SysS[62]`, `SysS[63]`, `SysS[64]`, `SysS[65]`, `SysS[67]`.
        let n_s2 = r.count_i32()?;
        for i in 0..n_s2 {
            let font = r.str_u32()?;
            if let Some(&slot) = FONT_SYS_STRING_SLOTS.get(i)
                && !font.is_empty()
            {
                let _ = world.systems.set_string(slot, font);
            }
        }
    }
    if sver >= 141 {
        media.input_policy = Some(read_sec3_input_policy_v141(r)?);
    }
    if sver >= 142 {
        // GamePro.exe `GetSysVar` `0x9f62b9` / `SetSysVar` `0x9f5341`: `CSystem+0xd8c` = `Sys[146]`.
        world.systems.set_number(146, r.i32()?.clamp(0, 1));
    }
    if sver >= 146 {
        // `CSystem+0x9bc`: per-channel sound-preload string registry (not modeled in wolf-core).
        let c1 = r.count_i32()?;
        for _ in 0..c1 {
            let c2 = r.count_i32()?;
            for _ in 0..c2 {
                r.skip_if(sver >= 147, 4)?;
                let _ = r.str_u32()?;
            }
        }
    }
    if sver >= 147 {
        // `CSystem+0xd9c` (`0x15aeb2c`): BGS alias string-map & `Sys[99]` active BGS channel
        // (`GamePro.exe` `SetSysVar` `0x9f4936..0x9f494a`).
        let c3 = r.count_i32()?;
        for _ in 0..c3 {
            let _ = r.str_u32()?;
            let _ = r.str_u32()?;
        }
        world.systems.set_number(99, r.i32()?.max(0));
    }
    read_sys_i32_if(r, sver, 151, world, 140)?;
    read_sys_i32_if(r, sver, 153, world, 38)?;
    read_sys_i32_if(r, sver, 159, world, 163)?;
    if sver >= 147 {
        // GamePro.exe `0x968a2e..0x968a89`: `[CSystem+0xda0]` holds a 1-element vector `[Sys[150]]`.
        let cnt = r.count_i32()?;
        if cnt > 0 {
            world.systems.set_number(150, r.i32()?);
            r.skip((cnt - 1).checked_mul(4)?)?;
        }
    }
    Some(())
}

pub(super) fn read_sec3_system(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
) -> Option<NativeSystemMedia> {
    let mut media = NativeSystemMedia::default();
    read_sec3_system_base(r, sver, world, &mut media)?;
    read_sec3_system_v100_to_v119(r, sver, world, &mut media)?;
    read_sec3_system_v120_to_v136(r, sver, world)?;
    read_sec3_system_v137_plus(r, sver, world, &mut media)?;
    Some(media)
}

fn read_sec4_map_events(
    r: &mut SavReader<'_>,
    saved_map_id: Option<u32>,
    world: &mut WorldState,
) -> Option<()> {
    let n_maps = r.count_i32()?;
    for map_idx in 0..n_maps {
        let n_evs = r.count_i32()?;
        for ev_idx in 0..n_evs {
            let cnt = usize::from(r.u8()?);
            for slot in 0..cnt {
                let val = r.i32()?;
                if val == 0 {
                    continue;
                }
                world
                    .map_events
                    .entry((map_idx as u32, ev_idx as u32))
                    .or_default()
                    .set_number(slot as i32, val);
                if saved_map_id == Some(map_idx as u32) {
                    world
                        .events
                        .entry(ev_idx as u32)
                        .or_default()
                        .set_number(slot as i32, val);
                }
            }
        }
    }
    Some(())
}

fn read_sec4_globals(r: &mut SavReader<'_>, sver: u16, world: &mut WorldState) -> Option<()> {
    let n_vbanks = r.count_i32()?;
    for bank in 0..n_vbanks {
        let nv = r.count_i32()?;
        for idx in 0..nv {
            let val = r.i32()?;
            if val != 0 {
                let flat = (bank as i32)
                    .checked_mul(100_000)
                    .and_then(|b| b.checked_add(idx as i32))?;
                world.globals.set_number(flat, val);
            }
        }
    }

    let n_strs = r.count_i32()?;
    for idx in 0..n_strs {
        let s = r.str_versioned(sver)?;
        if !s.is_empty() {
            let _ = world.globals.set_string(idx as i32, s);
        }
    }
    Some(())
}

fn read_sec4_common_events(r: &mut SavReader<'_>, sver: u16, world: &mut WorldState) -> Option<()> {
    let n_ce_i = r.count_i32()?;
    for ce_idx in 0..n_ce_i {
        let cnt = usize::from(r.u8()?);
        for slot in 0..cnt {
            let val = r.i32()?;
            if val != 0 && slot < 100 {
                let flat = (ce_idx as i32)
                    .checked_mul(100)
                    .and_then(|b| b.checked_add(slot as i32))?;
                world.commons.set_number(flat, val);
            }
        }
    }

    let n_ce_s = r.count_i32()?;
    for ce_idx in 0..n_ce_s {
        let cnt = usize::from(r.u8()?);
        for i in 0..cnt {
            let s = r.str_versioned(sver)?;
            if !s.is_empty() && i < 5 {
                let flat = (ce_idx as i32)
                    .checked_mul(100)
                    .and_then(|b| b.checked_add(5 + i as i32))?;
                let _ = world.commons.set_string(flat, s);
            }
        }
    }
    Some(())
}

pub(super) fn read_sec4_vars(
    r: &mut SavReader<'_>,
    sver: u16,
    saved_map_id: Option<u32>,
    world: &mut WorldState,
) -> Option<()> {
    let seed_val = r.i32()?;
    let seed = (seed_val as u32) % 2_147_483_647;
    world.rng.set_state(if seed == 0 { 1 } else { seed });

    read_sec4_map_events(r, saved_map_id, world)?;
    read_sec4_globals(r, sver, world)?;
    read_sec4_common_events(r, sver, world)?;

    if sver >= 149 {
        let nf = r.count_i32()?;
        r.skip(nf.checked_mul(5)?)?;
    }
    Some(())
}

pub(super) fn read_sec5_hero(r: &mut SavReader<'_>, sver: u16) -> Option<NativeHeroState> {
    let hero = read_chara(r, sver)?;
    let n_fol = r.count_i32()?;
    let mut followers = Vec::with_capacity(n_fol.min(16));
    for _ in 0..n_fol {
        followers.push(read_chara(r, sver)?);
    }
    let caterpillar_enabled = r.u8()? != 0;
    let party_flag = r.u8()? != 0;
    let n1 = r.count_i32()?;
    let mut trail = Vec::with_capacity(n1.min(128));
    for _ in 0..n1 {
        let dir = r.i32()?;
        if trail.len() < 128 {
            trail.push(dir);
        }
    }
    let mut pixel_trail = Vec::new();
    if sver >= 138 {
        let n2 = r.count_i32()?;
        pixel_trail.reserve(n2.min(256));
        for _ in 0..n2 {
            let dx = r.i32()?;
            let dy = r.i32()?;
            if pixel_trail.len() < 256 {
                pixel_trail.push([dx, dy]);
            }
        }
    }
    Some(NativeHeroState {
        hero,
        followers,
        caterpillar_enabled,
        party_flag,
        trail,
        pixel_trail,
    })
}

pub(super) fn read_sec7_cdb(r: &mut SavReader<'_>) -> Result<Database, String> {
    let Some(marker) = r.u8() else {
        return Err("truncated before Sec 7 CDB marker".to_owned());
    };
    if marker != CDB_MARKER {
        return Err(format!(
            "invalid Sec 7 CDB marker 0x{marker:02X} (expected 0x{CDB_MARKER:02X})"
        ));
    }
    let Some(n_types) = r.count_i32() else {
        return Err("invalid or truncated Sec 7 CDB type count".to_owned());
    };
    let mut types = Vec::with_capacity(n_types.min(1024));
    for type_idx in 0..n_types {
        let start = r.pos;
        let Some(sep) = r.take(4) else {
            return Err(format!(
                "truncated Sec 7 CDB type separator at type {type_idx}"
            ));
        };
        if sep != CDB_TYPE_SEPARATOR {
            return Err(format!(
                "invalid Sec 7 CDB type separator {sep:02X?} at type {type_idx}"
            ));
        }
        let Some(tag) = r.u32() else {
            return Err(format!("truncated Sec 7 CDB tag at type {type_idx}"));
        };
        let Some(fc) = r.count_u32() else {
            return Err(format!(
                "invalid or truncated Sec 7 CDB field count at type {type_idx}"
            ));
        };
        // In `.sav` Sec 7 CDB, native `byte_EFD68C == 1`, so `extra` string is NEVER present.
        let mut fields = Vec::with_capacity(fc.min(1024));
        for field_idx in 0..fc {
            let Some(field) = r.u32() else {
                return Err(format!(
                    "truncated Sec 7 CDB field {field_idx} at type {type_idx}"
                ));
            };
            fields.push(field);
        }
        let n_int = fields
            .iter()
            .filter(|&&f| (1000..2000).contains(&f))
            .count();
        let n_str = fields
            .iter()
            .filter(|&&f| (2000..3000).contains(&f))
            .count();
        let Some(n_rows) = r.count_u32() else {
            return Err(format!(
                "invalid or truncated Sec 7 CDB row count at type {type_idx}"
            ));
        };
        let mut rows = Vec::with_capacity(n_rows.min(1024));
        for row_idx in 0..n_rows {
            let row_start = r.pos;
            let mut integers = Vec::with_capacity(n_int.min(256));
            for _ in 0..n_int {
                let Some(val) = r.i32() else {
                    return Err(format!(
                        "truncated Sec 7 CDB integer cell at type {type_idx} row {row_idx}"
                    ));
                };
                integers.push(val);
            }
            let mut strings = Vec::with_capacity(n_str.min(256));
            for _ in 0..n_str {
                let Some(val) = r.wolf_str_u32() else {
                    return Err(format!(
                        "truncated Sec 7 CDB string cell at type {type_idx} row {row_idx}"
                    ));
                };
                strings.push(val);
            }
            rows.push(DatabaseRow {
                span: Span::new(row_start, r.pos),
                integers,
                strings,
            });
        }
        types.push(DatabaseType {
            span: Span::new(start, r.pos),
            tag,
            extra: None,
            fields,
            rows,
        });
    }
    Ok(Database {
        version: 0xC4,
        is_utf8: r.is_utf8(),
        compressed: false,
        had_guidelines_notice: false,
        types,
        terminator: 0xC4,
    })
}

/// Parses Section 8 WOLF replay stream (`CReplay::Load`, `GamePro.exe` `0x94c300`).
///
/// - `flag == 0`: no replay data attached (normal gameplay save).
/// - `flag == 1`: `cnt: u32` entries of `(kind: u8, buttons: u8)` for `kind < 0xFA` or
///   `(kind: u8, value: i32)` for `kind >= 0xFA` (`0xFA` = `SeedLoad`, `0xFB` = `SeedCheck`).
pub(super) fn read_sec8_replay(r: &mut SavReader<'_>) -> Option<NativeReplayStream> {
    let flag = r.u8()?;
    if flag != 1 {
        return Some(NativeReplayStream {
            enabled: false,
            entries: Vec::new(),
        });
    }
    let cnt = r.count_u32()?;
    if cnt > MAX_REPLAY_ENTRIES {
        return None;
    }
    let mut entries = Vec::with_capacity(cnt.min(4096));
    for _ in 0..cnt {
        let kind = r.u8()?;
        let entry = if kind < 0xFA {
            NativeReplayEntry::Input {
                kind,
                buttons: r.u8()?,
            }
        } else {
            let value = r.i32()?;
            match kind {
                0xFA => NativeReplayEntry::SeedLoad(value),
                0xFB => NativeReplayEntry::SeedCheck(value),
                tag => NativeReplayEntry::Extended { tag, value },
            }
        };
        entries.push(entry);
    }
    Some(NativeReplayStream {
        enabled: true,
        entries,
    })
}
