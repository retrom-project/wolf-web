//! Native WOLF `.sav` binary section parsers (Sections 1..=5, 7, 8) matching `GamePro.exe`
//! (`sub_99A710` / `0x954140` / `0xa08550` / `0x9644f0` / `0x9f1c80` / `0xa028b0` / `0x950ff0`
//! / `0x94c300`).

use std::collections::BTreeMap;

use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

use super::reader::SavReader;
use super::sections_chara::read_chara;
use super::types::{
    DEFAULT_NATIVE_KEY_ASSIGNS, NativeAudioTrack, NativeHeroState, NativeMapState,
    NativeReplayEntry, NativeReplayStream, NativeSystemMedia, NativeZoomTween,
};
use super::{CDB_MARKER, CDB_TYPE_SEPARATOR};
use crate::picture::ScreenToneFlash;
use crate::world::WorldState;

/// Hard cap on decoded map tiles (`layers * width * height`) to bound untrusted save imports.
const MAX_SAV_TILES: usize = 4_000_000;
/// Hard cap on decoded Section 8 replay entries.
const MAX_REPLAY_ENTRIES: usize = 1_000_000;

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
        let ch = read_chara(r, sver)?;
        if sver >= 156 && r.u8()? != 0 {
            let _ = r.str_u16()?;
        }
        events.push(ch);
    }
    let mut zoom = None;
    let mut zoom_tween = None;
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
        r.skip(n_extra.checked_mul(4)?)?;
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
    r.skip(8)?;
    if sver < 147 {
        r.skip(4)?;
    } else {
        let cnt = r.count_i32()?;
        r.skip(cnt.checked_mul(8)?)?;
    }
    r.skip(8)?;
    for idx in [0, 1, 2, 3, 4, 17, 18, 19, 7] {
        world.systems.set_number(idx, r.i32()?);
    }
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
    media.screen_tone = ScreenToneFlash {
        current_tone,
        target_tone,
        start_tone,
        tone_remaining,
        tone_duration,
        flash_rgb,
        flash_remaining,
        flash_duration,
    };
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
    r.skip(4)?;
    if sver >= 98 {
        r.skip(4)?;
        world.systems.set_number(73, r.i32()?);
    }
    Some(())
}

fn read_sec3_audio_v108(
    r: &mut SavReader<'_>,
    sver: u16,
    media: &mut NativeSystemMedia,
) -> Option<()> {
    let bgm_path = r.path_u16()?;
    let bgm_vol = r.i32()?;
    let bgm_pitch = r.i32()?;
    let bgm_loop_start_ms = r.i32()?;
    r.skip_if(sver >= 147, 4)?;
    if !bgm_path.is_empty() {
        media.bgm = Some(NativeAudioTrack {
            channel: 0,
            path: bgm_path,
            volume: bgm_vol,
            pitch: bgm_pitch,
            loop_start_ms: bgm_loop_start_ms,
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
            });
        }
    } else {
        let cnt = r.count_i32()?;
        for _ in 0..cnt {
            let channel = r.i32()?;
            let bgs_path = r.path_u16()?;
            let bgs_vol = r.i32()?;
            let bgs_pitch = r.i32()?;
            let bgs_loop_start_ms = r.i32()?;
            r.skip(4)?;
            if !bgs_path.is_empty() {
                media.bgs.push(NativeAudioTrack {
                    channel,
                    path: bgs_path,
                    volume: bgs_vol,
                    pitch: bgs_pitch,
                    loop_start_ms: bgs_loop_start_ms,
                });
            }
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
        r.skip(4 + 4 + 1)?;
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
        r.skip(12)?;
        world.systems.set_number(59, r.i32()?);
        world.systems.set_number(60, r.i32()?);
    }
    if sver >= 101 {
        let keys = [r.i32()?, r.i32()?, r.i32()?, r.i32()?, r.i32()?, r.i32()?];
        media.key_assigns = if keys == [0; 6] {
            DEFAULT_NATIVE_KEY_ASSIGNS
        } else {
            keys
        };
    }
    if sver >= 102 {
        world.systems.set_number(37, i32::from(r.i16()?));
    }
    if sver >= 103 {
        let _ = r.str_u16()?;
        let _ = r.str_u16()?;
    }
    read_sys_i32_if(r, sver, 104, world, 28)?;
    if sver >= 106 {
        for slot in [100, 101, 102] {
            world.systems.set_number(slot, r.i32()?);
        }
    }
    if sver >= 108 {
        read_sec3_audio_v108(r, sver, media)?;
    }
    if sver >= 109 {
        let _ = r.str_u16()?;
        let _ = r.str_u16()?;
        world.systems.set_number(74, i32::from(r.u8()? != 0));
    }
    r.skip_if(sver >= 110, 1)?;
    if sver >= 119 {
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
    r.skip_if(sver >= 126, 4)?;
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

fn read_sec3_system_v137_plus(
    r: &mut SavReader<'_>,
    sver: u16,
    world: &mut WorldState,
) -> Option<()> {
    r.skip_if(sver >= 137, 4 * 4 + 4 * 12 * 2)?;
    if sver >= 138 {
        r.skip(4)?;
        world.systems.set_number(26, r.i32()?);
        world.systems.set_number(27, r.i32()?);
        r.skip(4)?;
        let _ = r.str_u32()?;
        let n_s2 = r.count_i32()?;
        for _ in 0..n_s2 {
            let _ = r.str_u32()?;
        }
    }
    r.skip_if(sver >= 141, 14 + 256 + 2)?;
    r.skip_if(sver >= 142, 4)?;
    if sver >= 146 {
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
        let c3 = r.count_i32()?;
        for _ in 0..c3 {
            let _ = r.str_u32()?;
            let _ = r.str_u32()?;
        }
        r.skip(4)?;
    }
    read_sys_i32_if(r, sver, 151, world, 140)?;
    read_sys_i32_if(r, sver, 153, world, 38)?;
    read_sys_i32_if(r, sver, 159, world, 163)?;
    if sver >= 147 {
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
    read_sec3_system_v137_plus(r, sver, world)?;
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

pub(super) fn read_sec7_cdb(r: &mut SavReader<'_>) -> Option<Database> {
    if r.u8()? != CDB_MARKER {
        return None;
    }
    let n_types = r.count_i32()?;
    let mut types = Vec::with_capacity(n_types.min(1024));
    for _ in 0..n_types {
        let start = r.pos;
        if r.take(4)? != CDB_TYPE_SEPARATOR {
            return None;
        }
        let tag = r.u32()?;
        let fc = r.count_u32()?;
        // In `.sav` Sec 7 CDB, native `byte_EFD68C == 1`, so `extra` string is NEVER present.
        let mut fields = Vec::with_capacity(fc.min(1024));
        for _ in 0..fc {
            fields.push(r.u32()?);
        }
        let n_int = fields
            .iter()
            .filter(|&&f| (1000..2000).contains(&f))
            .count();
        let n_str = fields
            .iter()
            .filter(|&&f| (2000..3000).contains(&f))
            .count();
        let n_rows = r.count_u32()?;
        let mut rows = Vec::with_capacity(n_rows.min(1024));
        for _ in 0..n_rows {
            let row_start = r.pos;
            let mut integers = Vec::with_capacity(n_int.min(256));
            for _ in 0..n_int {
                integers.push(r.i32()?);
            }
            let mut strings = Vec::with_capacity(n_str.min(256));
            for _ in 0..n_str {
                strings.push(r.wolf_str_u32()?);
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
    Some(Database {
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
