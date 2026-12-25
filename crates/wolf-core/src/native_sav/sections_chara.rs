//! Native WOLF `.sav` character (`Chara::Load` `0x9f9bd0`) and custom move route
//! (`CMoveRoute::Load` `0x575150`) binary parsers.

use super::reader::SavReader;
use super::types::{NativeChara, NativeMoveRoute, NativeRouteCommand};

/// Hard cap on route commands per character move route.
const MAX_ROUTE_COMMANDS: usize = 65_536;

pub(super) fn read_move_route(r: &mut SavReader<'_>) -> Option<NativeMoveRoute> {
    let raw_hdr = r.take(6)?;
    let header = [
        raw_hdr[0], raw_hdr[1], raw_hdr[2], raw_hdr[3], raw_hdr[4], raw_hdr[5],
    ];
    let cnt = r.count_i32()?;
    if cnt > MAX_ROUTE_COMMANDS {
        return None;
    }
    let mut commands = Vec::with_capacity(cnt.min(256));
    for _ in 0..cnt {
        let opcode = r.u8()?;
        let na = usize::from(r.u8()?);
        let mut args = Vec::with_capacity(na);
        for _ in 0..na {
            args.push(r.i32()?);
        }
        let ns = usize::from(r.u8()?);
        let raw_tail = r.take(ns)?.to_vec();
        commands.push(NativeRouteCommand {
            opcode,
            args,
            raw_tail,
        });
    }
    Some(NativeMoveRoute { header, commands })
}

fn read_chara_tail(r: &mut SavReader<'_>, sver: u16) -> Option<(Option<i16>, i32)> {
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
    let standing_frame = if sver >= 140 {
        let raw = r.i32()?;
        (0..=4).contains(&raw).then_some(raw as i16)
    } else {
        None
    };
    if sver >= 147 {
        let n1 = r.count_i32()?;
        for _ in 0..n1 {
            let n2 = r.count_i32()?;
            r.skip(n2.checked_mul(8)?)?;
        }
    }
    let route_wait_frames = if sver >= 148 { r.i32()? } else { 0 };
    if sver >= 150 && r.i32()? != 0 {
        r.skip(24)?;
    }
    r.skip_if(sver >= 152, 4)?;
    if sver >= 157 && r.u8()? != 0 {
        r.skip(32)?;
    }
    Some((standing_frame, route_wait_frames))
}

pub(super) fn read_chara(r: &mut SavReader<'_>, sver: u16) -> Option<NativeChara> {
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
    // Verified against GamePro.exe `0x9fb586` / `0xa104d8` / `0xa11450`:
    // `[Chara+0x56]` = forced `op=201` route active, `[Chara+0x57]` = through.
    let forced_route_active = r.u8()? != 0;
    let through = r.u8()? != 0;
    let active_route = read_move_route(r)?;
    let saved_page_route = read_move_route(r)?;
    let move_type = r.i16()?;
    let move_speed = r.i16()?;
    let move_frequency = r.i16()?;
    let anim_speed = r.i16()?;
    let active_route_cursor = r.i16()?;
    let saved_page_route_cursor = r.i16()?;
    let direction_fix = r.u8()? != 0;
    let above_player = r.u8()? != 0;
    let walk_anim_off = r.u8()? != 0;
    let n_move = r.count_i32()?;
    r.skip(n_move.checked_mul(4)?)?;
    // Verified against GamePro.exe `0x9fa490` / `0xa10490` / `0xa104a8`:
    // `sver >= 112` persists `[Chara+0xa8]` (`walk_anim`) and `[Chara+0xa9]` (`step_anim`).
    let (walk_anim_flag, step_anim) = if sver >= 112 {
        let w = r.u8()? != 0;
        let s = r.u8()? != 0;
        (Some(w), s)
    } else {
        (None, false)
    };
    r.skip_if(sver >= 115, 16)?;
    let step_width = if sver >= 120 { Some(r.i32()?) } else { None };
    r.skip_if(sver >= 133, 12)?;
    let (standing_frame, route_wait_frames) = read_chara_tail(r, sver)?;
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
        forced_route_active,
        through,
        active_route,
        saved_page_route,
        move_type,
        move_speed,
        move_frequency,
        anim_speed,
        active_route_cursor,
        saved_page_route_cursor,
        direction_fix,
        above_player,
        walk_anim_off,
        walk_anim_flag,
        step_anim,
        step_width,
        standing_frame,
        route_wait_frames,
    })
}
