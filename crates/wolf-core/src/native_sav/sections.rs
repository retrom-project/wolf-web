//! Native WOLF `.sav` binary section parsers (Sections 1..=8) matching `GamePro.exe`
//! (`sub_99A710` / `0x70aff0` / `0x699d20` / `0x702090` / `0x706d10` / `0x6cb380`).

use std::collections::BTreeMap;

use wolf_data::{Database, DatabaseRow, DatabaseType, Span};

use super::reader::{NativeSavPath, SavReader};
use super::{CDB_MARKER, CDB_TYPE_SEPARATOR};
use crate::world::WorldState;

/// Hard cap on decoded map tiles (`layers * width * height`) to bound untrusted save imports.
const MAX_SAV_TILES: usize = 4_000_000;
/// Hard cap on imported picture entries per save file.
const MAX_SAV_PICTURES: usize = 65_536;

/// Decoded character/event state from `Chara::Load` (`Sec2` map events and `Sec5` hero/followers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeChara {
    pub id: i32,
    /// Position in WOLF half-tile coordinates (`[x2, y2]`).
    pub half_pos: [i32; 2],
    pub height_offset: i32,
    /// Raw `[esi+0xb2]` visibility/suppression byte (used for map events `id >= 0`).
    pub hidden_flag: u8,
    /// Map tile graphic ID (`>= 0`) or `-1` when using `graphic` CharaChip.
    pub tile_id: i32,
    pub graphic: NativeSavPath,
    pub opacity: i16,
    pub blend: i16,
    pub direction: i16,
    pub frame: i16,
    pub step_anim: bool,
    pub through: bool,
    pub move_type: i16,
    pub move_speed: i16,
    pub move_frequency: i16,
    pub anim_speed: i16,
    pub direction_fix: bool,
    pub walk_anim_off: bool,
}

/// Decoded Section 2 active map, camera, tile buffer, tileset overrides, events, and zoom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeMapState {
    /// Active map ID (`-1` on mapless system/global saves such as `System.sav` / `SaveData99.sav`).
    pub map_id: i32,
    /// Top-left camera viewport offset in logical pixels (`[cam_x, cam_y]`).
    pub camera_pos: [i32; 2],
    pub width: usize,
    pub height: usize,
    pub layers: usize,
    /// Optional flat `[layer][x][y]` tile override buffer (exact `.mps` layout).
    pub tiles: Option<Vec<i32>>,
    pub base_tile: NativeSavPath,
    pub autotiles: Vec<NativeSavPath>,
    pub events: Vec<NativeChara>,
    /// Optional scene zoom `[center_x, center_y, percent]` (`sver >= 114`).
    pub zoom: Option<([i32; 2], i32)>,
}

/// Decoded Section 3 active BGM/BGS track state (`sver >= 108`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeAudioTrack {
    pub channel: i32,
    pub path: NativeSavPath,
    pub volume: i32,
    pub pitch: i32,
    pub loop_start_ms: i32,
}

/// Decoded Section 3 media state (active BGM and BGS channels).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NativeSystemMedia {
    pub bgm: Option<NativeAudioTrack>,
    pub bgs: Vec<NativeAudioTrack>,
}

/// Decoded Section 5 hero, party followers, and caterpillar trail history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeHeroState {
    pub hero: NativeChara,
    pub followers: Vec<NativeChara>,
    pub caterpillar_enabled: bool,
    pub party_flag: bool,
    pub trail: Vec<i32>,
    pub pixel_trail: Vec<[i32; 2]>,
}

/// Decoded Section 6 picture slot entry (`Pic::Load`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePicture {
    pub id: i32,
    pub map_relative: bool,
    pub deleted: bool,
    pub anchor: u16,
    /// `0` = image file / procedural shape, `1` = dynamic text, `2` = simple window.
    pub pic_type: u8,
    pub special_flag: u8,
    pub content: NativeSavPath,
    pub position: [i32; 2],
    pub div_x: i32,
    pub div_y: i32,
    pub pattern: i32,
    pub opacity: i32,
    pub blend: i32,
    pub scale_x: i32,
    pub scale_y: i32,
    pub angle: i32,
    pub color_rgb: [i32; 3],
    pub masked: bool,
}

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

fn skip_move_route(r: &mut SavReader<'_>) -> Option<()> {
    r.skip(6)?;
    let cnt = r.count_i32()?;
    for _ in 0..cnt {
        let _cmd = r.u8()?;
        let na = usize::from(r.u8()?);
        r.skip(na.checked_mul(4)?)?;
        let ns = usize::from(r.u8()?);
        r.skip(ns)?;
    }
    Some(())
}

fn skip_chara_tail(r: &mut SavReader<'_>, sver: u16) -> Option<()> {
    if sver >= 138 {
        let raw_route = r.i16()?;
        let n_route = usize::try_from(raw_route).ok()?;
        for _ in 0..n_route {
            r.skip_if(sver >= 147, 4)?;
            let _ = r.str_u16()?;
        }
        r.skip(4 + 1 + 4 + 4)?;
    }
    r.skip_if(sver >= 139, 4)?;
    r.skip_if(sver >= 140, 4)?;
    if sver >= 147 {
        let n1 = r.count_i32()?;
        for _ in 0..n1 {
            let n2 = r.count_i32()?;
            r.skip(n2.checked_mul(8)?)?;
        }
    }
    r.skip_if(sver >= 148, 4)?;
    if sver >= 150 && r.i32()? != 0 {
        r.skip(24)?;
    }
    r.skip_if(sver >= 152, 4)?;
    if sver >= 157 && r.u8()? != 0 {
        r.skip(32)?;
    }
    Some(())
}

fn read_chara(r: &mut SavReader<'_>, sver: u16) -> Option<NativeChara> {
    let id = r.i32()?;
    let half_x = r.i32()?;
    let half_y = r.i32()?;
    let height_offset = r.i32()?;
    let hidden_flag = r.u8()?;
    r.skip_if(sver >= 158, 8)?;
    let tile_id = r.i32()?;
    let graphic = r.path_u16()?;
    let opacity = r.i16()?;
    let blend = r.i16()?;
    let direction = r.i16()?;
    let frame = r.i16()?;
    let step_anim = r.u8()? != 0;
    let through = r.u8()? != 0;
    skip_move_route(r)?;
    skip_move_route(r)?;
    let move_type = r.i16()?;
    let move_speed = r.i16()?;
    let move_frequency = r.i16()?;
    let anim_speed = r.i16()?;
    let _reserved1 = r.i16()?;
    let _reserved2 = r.i16()?;
    let direction_fix = r.u8()? != 0;
    let _flag_a3 = r.u8()?;
    let walk_anim_off = r.u8()? != 0;
    let n_move = r.count_i32()?;
    r.skip(n_move.checked_mul(4)?)?;
    r.skip_if(sver >= 112, 2)?;
    r.skip_if(sver >= 115, 16)?;
    r.skip_if(sver >= 120, 4)?;
    r.skip_if(sver >= 133, 12)?;
    skip_chara_tail(r, sver)?;
    Some(NativeChara {
        id,
        half_pos: [half_x, half_y],
        height_offset,
        hidden_flag,
        tile_id,
        graphic,
        opacity,
        blend,
        direction,
        frame,
        step_anim,
        through,
        move_type,
        move_speed,
        move_frequency,
        anim_speed,
        direction_fix,
        walk_anim_off,
    })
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
            for chunk in raw_tiles.chunks_exact(4) {
                decoded_tiles.push(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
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
    let n_tags = r.count_i32()?;
    let tag_stride = if sver >= 100 { 4usize } else { 1usize };
    r.skip(n_tags.checked_mul(tag_stride)?)?;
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
    if sver >= 114 {
        let mut z = [0i32; 11];
        for slot in &mut z {
            *slot = r.i32()?;
        }
        if z[10] > 0 && z[10] != 100 {
            zoom = Some(([z[8], z[9]], z[10]));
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
        events,
        zoom,
    })
}

fn read_sec3_system_base(r: &mut SavReader<'_>, sver: u16, world: &mut WorldState) -> Option<()> {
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
    r.skip(18 + 2 + 2 + 6 + 2 + 2)?;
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
    r.skip_if(sver >= 101, 24)?;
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
    read_sec3_system_base(r, sver, world)?;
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

fn read_pic(r: &mut SavReader<'_>, sver: u16) -> Option<NativePicture> {
    let id = r.i32()?;
    let map_relative = r.u8()? != 0;
    let deleted = r.u8()? != 0;
    let anchor = r.u16()?;
    let pic_type = r.u8()?;
    let special_flag = r.u8()?;
    let content = r.path_u16()?;
    let x = r.i32()?;
    let y = r.i32()?;
    r.skip_if(sver >= 154, 8)?;
    let div_x = r.i32()?;
    let div_y = r.i32()?;
    let pattern = r.i32()?;
    let opacity = r.i32()?;
    r.skip_if(sver >= 155, 4)?;
    let blend = r.i32()?;
    let _delay_link = r.i32()?;
    let _pattern_step = r.i32()?;
    let scale_x = r.i32()?;
    let scale_y = r.i32()?;
    r.skip_if(sver >= 155, 8)?;
    let angle = r.i32()?;
    r.skip_if(sver >= 155, 4)?;
    r.skip(6 * 4)?;
    let color_rgb = if sver >= 105 {
        let packed = r.i32()?;
        r.skip(17 * 4)?;
        [(packed >> 16) & 0xFF, (packed >> 8) & 0xFF, packed & 0xFF]
    } else {
        [100, 100, 100]
    };
    let masked = if sver >= 107 { r.u8()? != 0 } else { false };
    if sver >= 114 {
        r.skip(2 + 4 * 4 + 4 * 4)?;
        r.skip_if(sver >= 154, 4 * 4 + 4 * 4)?;
    }
    r.skip_if(sver >= 115, 4 * 4)?;
    r.skip_if(sver >= 116, 5 * 4)?;
    r.skip_if(sver >= 117, 12 * 4)?;
    r.skip_if(sver >= 118, 3 * 4)?;
    r.skip_if(sver >= 129, 21 * 4)?;
    r.skip_if(sver >= 135, 5 * 4)?;
    if sver >= 137 {
        let n1 = r.count_i32()?;
        for _ in 0..n1 {
            let n2 = r.count_i32()?;
            r.skip(n2.checked_mul(4)?)?;
        }
        r.skip(7 * 4)?;
    }
    r.skip_if(sver >= 143, 4)?;
    r.skip_if(sver >= 145, 4)?;
    if sver >= 157 && r.u8()? != 0 {
        r.skip(13 * 4)?;
    }
    Some(NativePicture {
        id,
        map_relative,
        deleted,
        anchor,
        pic_type,
        special_flag,
        content,
        position: [x, y],
        div_x,
        div_y,
        pattern,
        opacity,
        blend,
        scale_x,
        scale_y,
        angle,
        color_rgb,
        masked,
    })
}

pub(super) fn read_sec6_pictures(r: &mut SavReader<'_>, sver: u16) -> Option<Vec<NativePicture>> {
    let raw_pics = r.i16()?;
    let n_pics = usize::try_from(raw_pics).ok()?;
    if n_pics > MAX_SAV_PICTURES {
        return None;
    }
    let mut pictures = Vec::with_capacity(n_pics.min(256));
    for _ in 0..n_pics {
        pictures.push(read_pic(r, sver)?);
    }
    if sver >= 147 {
        let n = r.count_i32()?;
        for _ in 0..n {
            let _ = r.str_u32()?;
            r.skip(12)?;
        }
    }
    Some(pictures)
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

pub(super) fn read_sec8_trail(r: &mut SavReader<'_>) -> Option<Vec<u8>> {
    let flag = r.u8()?;
    let mut trail = Vec::new();
    if flag == 1 {
        let cnt = r.count_u32()?;
        for _ in 0..cnt {
            let k = r.u8()?;
            if k < 0xFA {
                let b = r.u8()?;
                if trail.len() < 256 {
                    trail.push(b);
                }
            } else {
                r.skip(4)?;
            }
        }
    }
    Some(trail)
}
