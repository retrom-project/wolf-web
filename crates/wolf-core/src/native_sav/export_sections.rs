//! Clean-room MPL-2.0 PC native WOLF `.sav` binary section serializers (Sections 1..=5, 7, 8)
//! mirroring [`super::sections`] and verified against `GamePro.exe` (`0x953c20`, `0xa07bd0`,
//! `0x9613a0`, `0x9f1410`, `0xa025e0`, `0x950f10`, `0x94c2b0`).

use std::collections::BTreeMap;

use super::reader::NativeSavPath;
use super::sections::{FONT_SYS_STRING_SLOTS, INPUT_POLICY_BUTTON_BITS};
use super::sections_chara::write_chara;
use super::types::{
    DEFAULT_NATIVE_KEY_ASSIGNS, NativeHeroState, NativeMapState, NativeReplayEntry,
    NativeReplayStream, NativeScreenFilters, NativeSystemMedia, NativeZoomTween,
    sys_code_to_pad_mask,
};
use super::writer::SavWriter;
use super::{CDB_MARKER, CDB_TYPE_SEPARATOR};
use crate::host::InputPolicy;
use crate::save::SaveError;
use crate::world::WorldState;

/// Projects `WorldState::systems[52..=57]` into Section 3 `sver >= 101` wire `key_assigns`
/// (`[k_decide, p_decide, k_cancel, p_cancel, k_sub, p_sub]`), falling back per slot to
/// [`DEFAULT_NATIVE_KEY_ASSIGNS`] when unset or out of range.
pub(super) fn key_assigns_from_world(world: &WorldState) -> [i32; 6] {
    let k = |slot: i32, fallback: i32| {
        let v = world.systems.number(slot);
        if (100..=355).contains(&v) {
            v
        } else {
            fallback
        }
    };
    let p = |slot: i32, fallback: i32| sys_code_to_pad_mask(world.systems.number(slot), fallback);
    [
        k(52, DEFAULT_NATIVE_KEY_ASSIGNS[0]),
        p(55, DEFAULT_NATIVE_KEY_ASSIGNS[1]),
        k(53, DEFAULT_NATIVE_KEY_ASSIGNS[2]),
        p(56, DEFAULT_NATIVE_KEY_ASSIGNS[3]),
        k(54, DEFAULT_NATIVE_KEY_ASSIGNS[4]),
        p(57, DEFAULT_NATIVE_KEY_ASSIGNS[5]),
    ]
}

/// Hard safety cap per XY array axis when exporting sparse maps as dense native grids.
const MAX_XY_EXPORT_AXIS: usize = 4096;
/// Hard safety cap per variable bank index on export.
const MAX_EXPORT_BANK_SLOTS: usize = 100_000;

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

fn clamp_i8(v: i32) -> i8 {
    v.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8
}

fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, i32::from(u8::MAX)) as u8
}

fn write_xy_grid(
    w: &mut SavWriter,
    grid: &BTreeMap<u32, BTreeMap<u32, i32>>,
) -> Result<(), SaveError> {
    if grid.is_empty() {
        w.u16(0);
        return Ok(());
    }
    let max_x = grid.keys().next_back().copied().unwrap_or(0) as usize;
    let nr = max_x.saturating_add(1);
    if nr > MAX_XY_EXPORT_AXIS {
        return Err(SaveError::CorruptSnapshot(format!(
            "XY array row count {nr} exceeds export cap {MAX_XY_EXPORT_AXIS}"
        )));
    }
    w.u16(nr as u16);
    for x in 0..nr {
        let Some(col) = grid.get(&(x as u32)) else {
            w.u16(0);
            continue;
        };
        if col.is_empty() {
            w.u16(0);
            continue;
        }
        let max_y = col.keys().next_back().copied().unwrap_or(0) as usize;
        let nc = max_y.saturating_add(1);
        if nc > MAX_XY_EXPORT_AXIS {
            return Err(SaveError::CorruptSnapshot(format!(
                "XY array col count {nc} exceeds export cap {MAX_XY_EXPORT_AXIS}"
            )));
        }
        w.u16(nc as u16);
        for y in 0..nc {
            w.i32(col.get(&(y as u32)).copied().unwrap_or(0));
        }
    }
    Ok(())
}

pub(super) fn write_sec1_xy_arrays(
    w: &mut SavWriter,
    sver: u16,
    world: &WorldState,
) -> Result<(), SaveError> {
    if sver < 147 {
        return Ok(());
    }
    let c1 = i32::try_from(world.xy_arrays_num.len()).map_err(|_| {
        SaveError::CorruptSnapshot("numeric XY array count exceeds i32::MAX".into())
    })?;
    w.i32(c1);
    for (&key, grid) in &world.xy_arrays_num {
        w.i32(key);
        write_xy_grid(w, grid)?;
    }
    let c2 = i32::try_from(world.xy_arrays_str.len())
        .map_err(|_| SaveError::CorruptSnapshot("string XY array count exceeds i32::MAX".into()))?;
    w.i32(c2);
    for (key, grid) in &world.xy_arrays_str {
        w.str_u32(key)?;
        write_xy_grid(w, grid)?;
    }
    Ok(())
}

pub(super) fn eval_zoom_current(zt: NativeZoomTween) -> [i32; 3] {
    if zt.duration <= 0 || zt.remaining <= 0 {
        return zt.to;
    }
    let d = i64::from(zt.duration.max(1));
    let r = i64::from(zt.remaining.clamp(0, zt.duration));
    std::array::from_fn(|i| {
        let to = i64::from(zt.to[i]);
        let from = i64::from(zt.from[i]);
        (to + (from - to) * r / d) as i32
    })
}

pub(super) fn write_sec2_map(
    w: &mut SavWriter,
    sver: u16,
    map: &NativeMapState,
    skip_tiles: bool,
) -> Result<(), SaveError> {
    w.i32(map.map_id);
    w.i32(map.camera_pos[0]);
    w.i32(map.camera_pos[1]);
    if sver >= 105 {
        let layers = if sver >= 147 { map.layers.max(1) } else { 3 };
        w.i32(map.width as i32);
        w.i32(map.height as i32);
        if sver >= 147 {
            w.i32(layers as i32);
        }
        let expected_tiles = layers.saturating_mul(map.width).saturating_mul(map.height);
        if !skip_tiles
            && let Some(ref tiles) = map.tiles
            && expected_tiles > 0
            && tiles.len() == expected_tiles
            && tiles.first() != Some(&-1)
        {
            for &tile in tiles {
                w.i32(tile);
            }
        } else {
            w.i32(-1);
        }
    }
    w.path_u32(&map.base_tile)?;
    let n_auto = if sver >= 138 {
        31
    } else if sver >= 115 {
        15
    } else {
        7
    };
    let empty_path = NativeSavPath::default();
    for i in 0..n_auto {
        let p = map.autotiles.get(i).unwrap_or(&empty_path);
        w.path_u32(p)?;
    }
    let n_tags = i32::try_from(map.tile_flags.len())
        .map_err(|_| SaveError::CorruptSnapshot("map tile flag count exceeds i32::MAX".into()))?;
    w.i32(n_tags);
    if sver >= 100 {
        for &flag in &map.tile_flags {
            w.i32(flag);
        }
    } else {
        for &flag in &map.tile_flags {
            w.u8(flag as u8);
        }
    }
    let n_ev = i32::try_from(map.events.len())
        .map_err(|_| SaveError::CorruptSnapshot("map event count exceeds i32::MAX".into()))?;
    w.i32(n_ev);
    for ev in &map.events {
        write_chara(w, sver, ev, true)?;
        if sver >= 156 {
            if let Some((flag, ref name)) = ev.event_name_override {
                w.u8(flag);
                w.path_u16(name)?;
            } else {
                w.u8(0);
            }
        }
    }
    if sver >= 114 {
        let zt = map.zoom_tween.or_else(|| {
            map.zoom.map(|(center, pct)| NativeZoomTween {
                from: [center[0], center[1], pct],
                to: [center[0], center[1], pct],
                duration: 0,
                remaining: 0,
            })
        });
        let z_words = match zt {
            Some(z) => {
                let cur = eval_zoom_current(z);
                [
                    z.to[0],
                    z.from[0],
                    z.to[1],
                    z.from[1],
                    z.to[2],
                    z.from[2],
                    z.duration,
                    z.remaining,
                    cur[0],
                    cur[1],
                    cur[2],
                ]
            }
            None => [0, 0, 0, 0, 100, 100, 0, 0, 0, 0, 100],
        };
        for val in z_words {
            w.i32(val);
        }
        let n_extra = i32::try_from(map.extra_words.len())
            .map_err(|_| SaveError::CorruptSnapshot("map extra_words exceeds i32::MAX".into()))?;
        w.i32(n_extra);
        for &val in &map.extra_words {
            w.i32(val);
        }
    }
    Ok(())
}

fn write_sec3_audio_v108(
    w: &mut SavWriter,
    sver: u16,
    media: &NativeSystemMedia,
) -> Result<(), SaveError> {
    if let Some(ref bgm) = media.bgm {
        w.path_u16(&bgm.path)?;
        w.i32(bgm.volume);
        w.i32(bgm.pitch);
        w.i32(bgm.loop_start_ms);
        if sver >= 147 {
            w.i32(bgm.pan.clamp(-255, 255));
        }
    } else {
        w.str_u16("")?;
        w.i32(0);
        w.i32(100);
        w.i32(0);
        if sver >= 147 {
            w.i32(0);
        }
    }
    if sver < 147 {
        if let Some(bgs) = media.bgs.first() {
            w.path_u16(&bgs.path)?;
            w.i32(bgs.volume);
            w.i32(bgs.pitch);
            w.i32(bgs.loop_start_ms);
        } else {
            w.str_u16("")?;
            w.i32(0);
            w.i32(100);
            w.i32(0);
        }
    } else {
        let cnt = i32::try_from(media.bgs.len())
            .map_err(|_| SaveError::CorruptSnapshot("BGS track count exceeds i32::MAX".into()))?;
        w.i32(cnt);
        for bgs in &media.bgs {
            w.i32(bgs.channel);
            w.path_u16(&bgs.path)?;
            w.i32(bgs.volume);
            w.i32(bgs.pitch);
            w.i32(bgs.loop_start_ms);
            w.i32(bgs.pan.clamp(-255, 255));
        }
    }
    Ok(())
}

pub(super) fn write_sec3_system(
    w: &mut SavWriter,
    sver: u16,
    world: &WorldState,
    media: &NativeSystemMedia,
) -> Result<(), SaveError> {
    let sys = |slot: i32| world.systems.number(slot);
    let sys_or =
        |slot: i32, default: i32| world.systems.numbers.get(&slot).copied().unwrap_or(default);
    w.zeros(2);
    w.i32(sys(29));
    w.zeros(4);
    w.i32(media.bgm_sdb_index);
    if sver < 147 {
        w.i32(media.bgs_sdb_indices.first().map_or(-1, |&(_, v)| v));
    } else {
        let cnt = i32::try_from(media.bgs_sdb_indices.len())
            .map_err(|_| SaveError::CorruptSnapshot("BGS SDB count exceeds i32::MAX".into()))?;
        w.i32(cnt);
        for &(ch, idx) in &media.bgs_sdb_indices {
            w.i32(ch);
            w.i32(idx);
        }
    }
    w.u32(media.game_speed_scale_bits);
    w.i32(media.system_extra_word);
    for idx in [0, 1, 2, 3, 4, 17, 18, 19, 7] {
        w.i32(sys(idx));
    }
    // 32-byte screen tone & flash block (`Game.exe` `0x8f4..0x914`, `0x4cc0ae..0x4cc146`):
    // idle sentinel for `tone_remaining` (`+18`) and `flash_remaining` (`+28`) MUST be `-1`
    // (never `0` with `duration == 0`, which causes `idiv 0` at `Game.exe 0x004CC11A`).
    let st = media.screen_tone;
    for v in st.current_tone {
        w.i16(v);
    }
    for v in st.target_tone {
        w.i16(v);
    }
    for v in st.start_tone {
        w.i16(v);
    }
    if st.tone_remaining < 0 {
        w.i16(-1);
        w.i16(if st.tone_duration > 1 {
            st.tone_duration
        } else {
            -1
        });
    } else {
        w.i16(st.tone_remaining);
        w.i16(st.tone_duration.max(1));
    }
    for v in st.flash_rgb {
        w.i16(v);
    }
    if st.flash_remaining <= 0 {
        w.i16(-1);
        w.i16(-1);
    } else {
        w.i16(st.flash_remaining);
        w.i16(st.flash_duration.max(1));
    }
    w.i32(sys(8));
    for idx in [66, 67, 68, 61, 62, 63, 64, 65] {
        w.i32(sys(idx));
    }
    w.zeros(1);
    w.i16(clamp_i16(sys(36)));
    w.i32(sys(15));
    w.i32(sys(16));
    w.i16(clamp_i16(sys(5)));
    w.i16(clamp_i16(sys(6)));
    w.i16(clamp_i16(sys(40)));
    w.i16(clamp_i16(sys(41)));
    w.i32(sys(9));
    w.i32(sys(11));
    w.i32(sys(10));
    w.i8(clamp_i8(sys(14)));
    if sver <= 96 {
        w.zeros(4);
    }
    w.i32(media.scroll_lock_mask);
    if sver >= 98 {
        w.i32(sys_or(21, 1));
        w.i32(sys(73));
    }
    if sver >= 100 {
        w.i32(media.system_graphic_override.0);
        w.i32(media.system_graphic_override.1);
        w.u8(media.system_graphic_override.2);
        w.i32(0); // n_s
        w.i32(5); // n_i = Sys[87..=91]
        for slot in 87..=91 {
            w.i32(sys(slot));
        }
        w.i32(sys_or(22, 0));
        w.zeros(8);
        w.i32(sys(59));
        w.i32(sys(60));
    }
    if sver >= 101 {
        let keys = if media.key_assigns == [0; 6] || media.key_assigns == DEFAULT_NATIVE_KEY_ASSIGNS
        {
            key_assigns_from_world(world)
        } else {
            media.key_assigns
        };
        for k in keys {
            w.i32(k);
        }
    }
    if sver >= 102 {
        w.i16(clamp_i16(sys(37)));
    }
    if sver >= 103 {
        w.str_u16(world.systems.string(26))?;
        w.str_u16(world.systems.string(27))?;
    }
    if sver >= 104 {
        w.i32(sys(28));
    }
    if sver >= 106 {
        for slot in [100, 101, 102] {
            w.i32(sys(slot));
        }
    }
    if sver >= 108 {
        write_sec3_audio_v108(w, sver, media)?;
    }
    if sver >= 109 {
        w.str_u16(world.systems.string(30))?;
        w.str_u16(world.systems.string(31))?;
        w.u8(u8::from(sys(74) != 0));
    }
    if sver >= 110 {
        w.u8(u8::from(media.map_draw_enabled));
    }
    if sver >= 119 {
        for _ in 0..3 {
            w.str_u16("")?;
        }
    }
    write_sec3_system_tail(w, sver, world, media)
}

fn write_sec3_filters_v137(w: &mut SavWriter, sys_139: i32, f: NativeScreenFilters) {
    // Exact `GamePro.exe` `0x963418..0x9637f8` layout (28 × i32 = 112 bytes).
    w.i32(sys_139.clamp(0, 1));
    w.i32(i32::from(f.enabled));
    w.i32(i32::from(f.map_hsb.hue_lock));
    w.i32(i32::from(f.screen_hsb.hue_lock));

    // Block 0: `to` + `remaining`.
    for v in f.map_hsb.to {
        w.i32(v);
    }
    w.i32(f.map_blur.to);
    w.i32(f.map_hsb.remaining);
    w.i32(f.map_blur.remaining);
    for v in f.screen_hsb.to {
        w.i32(v);
    }
    w.i32(f.screen_blur.to);
    w.i32(f.screen_hsb.remaining);
    w.i32(f.screen_blur.remaining);

    // Block 1: `from` + `duration`.
    for v in f.map_hsb.from {
        w.i32(v);
    }
    w.i32(f.map_blur.from);
    w.i32(f.map_hsb.duration);
    w.i32(f.map_blur.duration);
    for v in f.screen_hsb.from {
        w.i32(v);
    }
    w.i32(f.screen_blur.from);
    w.i32(f.screen_hsb.duration);
    w.i32(f.screen_blur.duration);
}

fn write_sec3_input_policy_v141(w: &mut SavWriter, policy: InputPolicy) {
    // Exact `GamePro.exe` `0x96ad60..0x96ae4f` layout (272 bytes; `1` = enabled, `0` = disabled).
    for &bit in &INPUT_POLICY_BUTTON_BITS {
        w.u8(u8::from((policy.logical_mask & bit) != 0));
        w.u8(u8::from((policy.player_mask & bit) != 0));
    }
    for k in 0..256usize {
        let enabled = ((policy.keys_enabled[k / 64] >> (k % 64)) & 1) != 0;
        w.u8(u8::from(enabled));
    }
    w.u8(u8::from(policy.mouse_enabled));
    w.u8(u8::from(policy.pad_enabled));
}

fn write_sec3_system_tail(
    w: &mut SavWriter,
    sver: u16,
    world: &WorldState,
    media: &NativeSystemMedia,
) -> Result<(), SaveError> {
    let sys = |slot: i32| world.systems.number(slot);
    let sys_or =
        |slot: i32, default: i32| world.systems.numbers.get(&slot).copied().unwrap_or(default);
    if sver >= 121 {
        w.i32(sys(34));
    }
    if sver >= 122 {
        w.i32(sys(42));
    }
    if sver >= 124 {
        w.i32(sys(49));
    }
    if sver >= 126 {
        w.i32(sys_or(23, 5));
    }
    if sver >= 128 {
        w.i32(sys(121));
    }
    if sver >= 129 {
        w.i32(sys(123));
        w.i32(sys(125));
    }
    if sver >= 130 {
        w.i32(sys(122));
    }
    if sver >= 131 {
        w.i32(sys(127));
    }
    if sver >= 132 {
        for slot in 129..=132 {
            w.i32(sys(slot));
        }
    }
    if sver >= 134 {
        w.u8(clamp_u8(sys(134)));
    }
    if sver >= 136 {
        w.u8(clamp_u8(sys(135)));
    }
    if sver >= 137 {
        write_sec3_filters_v137(w, sys(139), media.screen_filters);
    }
    if sver >= 138 {
        w.i32(0);
        w.i32(sys(26));
        w.i32(sys(27));
        w.i32(sys_or(138, -1));
        w.str_u32(world.systems.string(60))?;
        w.i32(FONT_SYS_STRING_SLOTS.len() as i32);
        for slot in FONT_SYS_STRING_SLOTS {
            w.str_u32(world.systems.string(slot))?;
        }
    }
    if sver >= 141 {
        write_sec3_input_policy_v141(w, media.input_policy.unwrap_or_default());
    }
    if sver >= 142 {
        w.i32(sys(146).clamp(0, 1));
    }
    if sver >= 146 {
        w.i32(0); // c1
    }
    if sver >= 147 {
        w.i32(0); // c3
        w.i32(sys(99).max(0));
    }
    if sver >= 151 {
        w.i32(sys(140));
    }
    if sver >= 153 {
        w.i32(sys(38));
    }
    if sver >= 159 {
        w.i32(sys(163));
    }
    if sver >= 147 {
        w.i32(1);
        w.i32(sys(150));
    }
    Ok(())
}

fn write_sec4_map_events(
    w: &mut SavWriter,
    saved_map_id: Option<u32>,
    world: &WorldState,
) -> Result<(), SaveError> {
    let mut grouped: BTreeMap<u32, BTreeMap<u32, BTreeMap<usize, i32>>> = BTreeMap::new();
    for (&(mid, eid), slots) in &world.map_events {
        for (&slot, &val) in &slots.numbers {
            if val != 0 && (0..255).contains(&slot) {
                grouped
                    .entry(mid)
                    .or_default()
                    .entry(eid)
                    .or_default()
                    .insert(slot as usize, val);
            }
        }
    }
    if let Some(mid) = saved_map_id {
        for (&eid, slots) in &world.events {
            for (&slot, &val) in &slots.numbers {
                if !(0..255).contains(&slot) {
                    continue;
                }
                let slot_idx = slot as usize;
                if val != 0 {
                    grouped
                        .entry(mid)
                        .or_default()
                        .entry(eid)
                        .or_default()
                        .insert(slot_idx, val);
                } else if let Some(evs) = grouped.get_mut(&mid) {
                    if let Some(ev_slots) = evs.get_mut(&eid) {
                        ev_slots.remove(&slot_idx);
                        if ev_slots.is_empty() {
                            evs.remove(&eid);
                        }
                    }
                    if evs.is_empty() {
                        grouped.remove(&mid);
                    }
                }
            }
        }
    }
    let Some(&max_map) = grouped.keys().next_back() else {
        w.i32(0);
        return Ok(());
    };
    let n_maps = (max_map as usize).saturating_add(1);
    if n_maps > 100_000 {
        return Err(SaveError::CorruptSnapshot(format!(
            "map event bank count {n_maps} exceeds export cap"
        )));
    }
    w.i32(n_maps as i32);
    for mid in 0..n_maps as u32 {
        let Some(evs) = grouped.get(&mid) else {
            w.i32(0);
            continue;
        };
        let max_ev = evs.keys().next_back().copied().unwrap_or(0) as usize;
        let n_evs = max_ev.saturating_add(1);
        w.i32(n_evs as i32);
        for eid in 0..n_evs as u32 {
            let Some(slots) = evs.get(&eid) else {
                w.u8(0);
                continue;
            };
            let cnt = slots.keys().next_back().copied().unwrap_or(0) + 1;
            w.u8(cnt as u8);
            for s in 0..cnt {
                w.i32(slots.get(&s).copied().unwrap_or(0));
            }
        }
    }
    Ok(())
}

fn write_sec4_globals(w: &mut SavWriter, sver: u16, world: &WorldState) -> Result<(), SaveError> {
    let mut banks: BTreeMap<usize, BTreeMap<usize, i32>> = BTreeMap::new();
    for (&flat, &val) in &world.globals.numbers {
        if val != 0 && flat >= 0 {
            let bank = (flat / 100_000) as usize;
            let idx = (flat % 100_000) as usize;
            banks.entry(bank).or_default().insert(idx, val);
        }
    }
    if let Some(&max_bank) = banks.keys().next_back() {
        let n_banks = max_bank.saturating_add(1);
        if n_banks > 100 {
            return Err(SaveError::CorruptSnapshot(format!(
                "global variable bank count {n_banks} exceeds export cap"
            )));
        }
        w.i32(n_banks as i32);
        for bank in 0..n_banks {
            let Some(entries) = banks.get(&bank) else {
                w.i32(0);
                continue;
            };
            let max_idx = entries.keys().next_back().copied().unwrap_or(0);
            let nv = max_idx.saturating_add(1).min(MAX_EXPORT_BANK_SLOTS);
            w.i32(nv as i32);
            for idx in 0..nv {
                w.i32(entries.get(&idx).copied().unwrap_or(0));
            }
        }
    } else {
        w.i32(0);
    }

    let max_str = world
        .globals
        .strings
        .iter()
        .filter(|&(&k, v)| k >= 0 && !v.is_empty())
        .map(|(&k, _)| k as usize)
        .max();
    if let Some(max_idx) = max_str {
        let n_strs = max_idx.saturating_add(1);
        if n_strs > MAX_EXPORT_BANK_SLOTS {
            return Err(SaveError::CorruptSnapshot(format!(
                "global string count {n_strs} exceeds export cap"
            )));
        }
        w.i32(n_strs as i32);
        for idx in 0..n_strs {
            w.str_versioned(sver, world.globals.string(idx as i32))?;
        }
    } else {
        w.i32(0);
    }
    Ok(())
}

fn write_sec4_common_events(
    w: &mut SavWriter,
    sver: u16,
    world: &WorldState,
) -> Result<(), SaveError> {
    let mut ce_ints: BTreeMap<usize, BTreeMap<usize, i32>> = BTreeMap::new();
    for (&flat, &val) in &world.commons.numbers {
        if val != 0 && flat >= 0 {
            let ce = (flat / 100) as usize;
            let slot = (flat % 100) as usize;
            if slot < 100 {
                ce_ints.entry(ce).or_default().insert(slot, val);
            }
        }
    }
    if let Some(&max_ce) = ce_ints.keys().next_back() {
        let n_ce = max_ce.saturating_add(1);
        w.i32(n_ce as i32);
        for ce in 0..n_ce {
            let Some(slots) = ce_ints.get(&ce) else {
                w.u8(0);
                continue;
            };
            let cnt = slots.keys().next_back().copied().unwrap_or(0) + 1;
            w.u8(cnt as u8);
            for s in 0..cnt {
                w.i32(slots.get(&s).copied().unwrap_or(0));
            }
        }
    } else {
        w.i32(0);
    }

    let mut ce_strs: BTreeMap<usize, BTreeMap<usize, &str>> = BTreeMap::new();
    for (&flat, val) in &world.commons.strings {
        if !val.is_empty() && flat >= 0 {
            let ce = (flat / 100) as usize;
            let slot = (flat % 100) as usize;
            if (5..10).contains(&slot) {
                ce_strs
                    .entry(ce)
                    .or_default()
                    .insert(slot - 5, val.as_str());
            }
        }
    }
    if let Some(&max_ce) = ce_strs.keys().next_back() {
        let n_ce = max_ce.saturating_add(1);
        w.i32(n_ce as i32);
        for ce in 0..n_ce {
            let Some(slots) = ce_strs.get(&ce) else {
                w.u8(0);
                continue;
            };
            let cnt = slots.keys().next_back().copied().unwrap_or(0) + 1;
            w.u8(cnt as u8);
            for s in 0..cnt {
                w.str_versioned(sver, slots.get(&s).copied().unwrap_or(""))?;
            }
        }
    } else {
        w.i32(0);
    }
    Ok(())
}

pub(super) fn write_sec4_vars(
    w: &mut SavWriter,
    sver: u16,
    saved_map_id: Option<u32>,
    world: &WorldState,
) -> Result<(), SaveError> {
    w.i32(world.rng.state() as i32);
    write_sec4_map_events(w, saved_map_id, world)?;
    write_sec4_globals(w, sver, world)?;
    write_sec4_common_events(w, sver, world)?;
    if sver >= 149 {
        w.i32(0); // nf footer entries
    }
    Ok(())
}

pub(super) fn write_sec5_hero(
    w: &mut SavWriter,
    sver: u16,
    hero: &NativeHeroState,
) -> Result<(), SaveError> {
    write_chara(w, sver, &hero.hero, false)?;
    let n_fol = i32::try_from(hero.followers.len())
        .map_err(|_| SaveError::CorruptSnapshot("follower count exceeds i32::MAX".into()))?;
    w.i32(n_fol);
    for fol in &hero.followers {
        write_chara(w, sver, fol, false)?;
    }
    w.u8(u8::from(hero.caterpillar_enabled));
    w.u8(u8::from(hero.party_flag));
    let n1 = i32::try_from(hero.trail.len())
        .map_err(|_| SaveError::CorruptSnapshot("hero trail length exceeds i32::MAX".into()))?;
    w.i32(n1);
    for &dir in &hero.trail {
        w.i32(dir);
    }
    if sver >= 138 {
        let n2 = i32::try_from(hero.pixel_trail.len()).map_err(|_| {
            SaveError::CorruptSnapshot("hero pixel trail length exceeds i32::MAX".into())
        })?;
        w.i32(n2);
        for &[dx, dy] in &hero.pixel_trail {
            w.i32(dx);
            w.i32(dy);
        }
    }
    Ok(())
}

pub(super) fn write_sec7_cdb(w: &mut SavWriter, world: &WorldState) -> Result<(), SaveError> {
    w.u8(CDB_MARKER);
    let tables = world.databases.export_mutable_native_tables();
    let n_types = i32::try_from(tables.len())
        .map_err(|_| SaveError::CorruptSnapshot("CDB type count exceeds i32::MAX".into()))?;
    w.i32(n_types);
    for table in tables {
        w.bytes(&CDB_TYPE_SEPARATOR);
        w.u32(table.tag);
        w.u32(table.fields.len() as u32);
        for code in table.fields {
            w.u32(code);
        }
        w.u32(table.rows.len() as u32);
        for (ints, strs) in table.rows {
            for v in ints {
                w.i32(v);
            }
            for s in strs {
                w.str_u32(&s)?;
            }
        }
    }
    Ok(())
}

pub(super) fn write_sec8_replay(
    w: &mut SavWriter,
    replay: &NativeReplayStream,
) -> Result<(), SaveError> {
    if !replay.enabled {
        w.u8(0);
        return Ok(());
    }
    w.u8(1);
    let cnt = u32::try_from(replay.entries.len())
        .map_err(|_| SaveError::CorruptSnapshot("replay entry count exceeds u32::MAX".into()))?;
    w.u32(cnt);
    for entry in &replay.entries {
        match *entry {
            NativeReplayEntry::Input { kind, buttons } => {
                w.u8(kind.min(0xF9));
                w.u8(buttons);
            }
            NativeReplayEntry::SeedLoad(v) => {
                w.u8(0xFA);
                w.i32(v);
            }
            NativeReplayEntry::SeedCheck(v) => {
                w.u8(0xFB);
                w.i32(v);
            }
            NativeReplayEntry::Extended { tag, value } => {
                w.u8(tag.max(0xFC));
                w.i32(value);
            }
        }
    }
    Ok(())
}
