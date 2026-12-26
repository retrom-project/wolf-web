//! Native WOLF `.sav` character (`Chara::Load` `0x9f9bd0` / `Chara::Save` `0x9f88d0`) and
//! custom move route (`CMoveRoute::Load` `0x575150` / `CMoveRoute::Save` `0x574db0`) binary
//! parsers and serializers.

use super::reader::{NativeSavPath, SavReader};
use super::types::{
    NativeActorAutoFlash, NativeActorFlash, NativeActorShake, NativeAttachedPicture, NativeChara,
    NativeMoveRoute, NativeRouteCommand, NativeScalarTween,
};
use super::writer::SavWriter;
use crate::save::SaveError;

/// Hard cap on route commands per character move route.
const MAX_ROUTE_COMMANDS: usize = 65_536;
/// Hard cap on overlay CharaChip layers (`Chara+0x8/+0xc`).
const MAX_OVERLAY_GRAPHICS: usize = 4_096;
/// Hard cap on attached pictures per actor (`Chara+0x1a4..+0x1bc`).
const MAX_ATTACHED_PICTURES: usize = 4_096;

/// Unpacks native character RGB offsets (`GamePro.exe` `0xa3ee0a`, `0xa3f030`, `0xa3f1d5`):
/// each byte stores `channel + 100` where `channel in -100..=100`.
const fn unpack_chara_signed_rgb(packed: i32) -> [i16; 3] {
    [
        (((packed >> 16) & 0xFF) - 100) as i16,
        (((packed >> 8) & 0xFF) - 100) as i16,
        ((packed & 0xFF) - 100) as i16,
    ]
}

const fn pack_chara_channel(c: i16) -> i32 {
    let clamped = if c < -100 {
        -100
    } else if c > 100 {
        100
    } else {
        c
    };
    (clamped as i32) + 100
}

const fn pack_chara_signed_rgb(channels: [i16; 3]) -> i32 {
    (pack_chara_channel(channels[0]) << 16)
        | (pack_chara_channel(channels[1]) << 8)
        | pack_chara_channel(channels[2])
}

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

struct CharaTail {
    overlay_graphics: Vec<(i32, NativeSavPath)>,
    forced_cell: Option<u32>,
    masked: bool,
    offset_x: i32,
    offset_y: i32,
    force_walk_anim: bool,
    standing_frame: Option<i16>,
    page_base_direction: Option<i16>,
    attached_pictures: Vec<NativeAttachedPicture>,
    route_wait_frames: i32,
    dynamic_clone_override: Option<(i32, [i32; 6])>,
    shadow_graphic: Option<u8>,
    flash: Option<NativeActorFlash>,
    shake: Option<NativeActorShake>,
}

fn read_chara_v147_attached(r: &mut SavReader<'_>) -> Option<Vec<NativeAttachedPicture>> {
    // GamePro.exe `0x9f9500..0x9f9665` / `0xa11700..0xa11930`: 4 layer buckets
    // (`bucket 0..=3` -> `relative_layer = bucket - 1` i.e. `-1, 0, 1, 2`), each containing
    // `(pic_id: i32, ignore_map_zoom: i32)` pairs.
    let mut attached_pictures = Vec::new();
    let n1 = r.count_i32()?;
    for bucket in 0..n1 {
        let n2 = r.count_i32()?;
        if n2 > MAX_ATTACHED_PICTURES {
            return None;
        }
        for _ in 0..n2 {
            let pic_id = r.i32()?;
            let ignore_map_zoom = r.i32()? != 0;
            if bucket < 4 && attached_pictures.len() < MAX_ATTACHED_PICTURES {
                attached_pictures.push(NativeAttachedPicture {
                    pic_id,
                    relative_layer: (bucket as i32) - 1,
                    ignore_map_zoom,
                });
            }
        }
    }
    Some(attached_pictures)
}

fn read_chara_v157_flash_shake(
    r: &mut SavReader<'_>,
) -> Option<(Option<NativeActorFlash>, Option<NativeActorShake>)> {
    if r.u8()? == 0 {
        return Some((None, None));
    }
    // GamePro.exe `0x9f99e4..0x9f9ba0` / `0xa3ee0a..0xa3eeb8`:
    // `[+0xd8..+0xe0]` flash `(packed_rgb, rem, dur)`,
    // `[+0xe4..+0xf4]` shake `(x, y, count, leg, rem)`.
    let fl_rgb = unpack_chara_signed_rgb(r.i32()?);
    let fl_rem = r.i32()?;
    let fl_dur = r.i32()?;
    let flash = (fl_dur > 0 && fl_rem > 0).then_some(NativeActorFlash {
        channels: fl_rgb,
        duration: fl_dur,
        remaining: fl_rem,
    });
    let sh_x = r.i32()?;
    let sh_y = r.i32()?;
    let sh_cnt = r.i32()?;
    let sh_leg = r.i32()?;
    let sh_rem = r.i32()?;
    let shake = (sh_cnt > 0 && sh_leg > 0).then_some(NativeActorShake {
        x: sh_x,
        y: sh_y,
        count: sh_cnt,
        leg: sh_leg,
        remaining: sh_rem,
    });
    Some((flash, shake))
}

fn read_chara_tail(r: &mut SavReader<'_>, sver: u16) -> Option<CharaTail> {
    let mut overlay_graphics = Vec::new();
    let mut forced_cell = None;
    let mut masked = false;
    let mut offset_x = 0;
    let mut offset_y = 0;
    if sver >= 138 {
        // GamePro.exe `0x9fa790..0x9fab65`: overlay CharaChip map (`Chara+0x8/+0xc`),
        // `forced_cell` (`+0x144`), `masked` (`+0x150`), `offset_x` (`+0x158`), `offset_y` (`+0x15c`).
        let n_ov = usize::try_from(r.i16()?).ok()?;
        if n_ov > MAX_OVERLAY_GRAPHICS {
            return None;
        }
        overlay_graphics.reserve(n_ov.min(64));
        for idx in 0..n_ov {
            let layer = if sver >= 147 {
                r.i32()?
            } else {
                (idx + 1) as i32
            };
            overlay_graphics.push((layer, r.path_u16()?));
        }
        let raw_fc = r.i32()?;
        forced_cell = (raw_fc > 0).then_some(raw_fc as u32);
        masked = r.u8()? != 0;
        offset_x = r.i32()?;
        offset_y = r.i32()?;
    }
    // GamePro.exe `0xa3f2eb`: `[Chara+0x148]` = `290 0x81` continuous walk animation override.
    let force_walk_anim = if sver >= 139 { r.i32()? != 0 } else { false };
    // GamePro.exe `0x9f94d6` / `0x9fabee` / `0xa05915..0xa0598d`: 4 bytes at `[Chara+0x50]`
    // encode two `i16` values: `standing_frame` (`+0x50`) and `page_base_direction` (`+0x52`).
    let (standing_frame, page_base_direction) = if sver >= 140 {
        let sf = r.i16()?;
        let base_dir = r.i16()?;
        (Some(sf), Some(base_dir))
    } else {
        (None, None)
    };
    let attached_pictures = if sver >= 147 {
        read_chara_v147_attached(r)?
    } else {
        Vec::new()
    };
    let route_wait_frames = if sver >= 148 { r.i32()? } else { 0 };
    let dynamic_clone_override = if sver >= 150 {
        // `Chara+0x1ec..+0x208`: dynamically cloned map-event page override record (`0x9fb090`).
        let tag = r.i32()?;
        if tag != 0 {
            Some((
                tag,
                [r.i32()?, r.i32()?, r.i32()?, r.i32()?, r.i32()?, r.i32()?],
            ))
        } else {
            None
        }
    } else {
        None
    };
    // GamePro.exe `0x9fb159` / `0xa04e6e`: `[Chara+0x11c][0]` shadow graphic index (`0..=255`).
    let shadow_graphic = if sver >= 152 {
        Some((r.i32()? & 0xFF) as u8)
    } else {
        None
    };
    let (flash, shake) = if sver >= 157 {
        read_chara_v157_flash_shake(r)?
    } else {
        (None, None)
    };
    Some(CharaTail {
        overlay_graphics,
        forced_cell,
        masked,
        offset_x,
        offset_y,
        force_walk_anim,
        standing_frame,
        page_base_direction,
        attached_pictures,
        route_wait_frames,
        dynamic_clone_override,
        shadow_graphic,
        flash,
        shake,
    })
}

pub(super) fn read_chara(r: &mut SavReader<'_>, sver: u16) -> Option<NativeChara> {
    let id = r.i32()?;
    let half_x = r.i32()?;
    let half_y = r.i32()?;
    let height_offset = r.i32()?;
    let hidden_flag = r.u8()?;
    // `CMapEvent+0x36c/+0x370` (`0x9f8a0d`, `0xa05322`, `0xa063b2`): erase-fade `[rem, dur]`.
    let erase_fade = if sver >= 158 {
        Some([r.i32()?, r.i32()?])
    } else {
        None
    };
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
    // `[Chara+0xc4/+0xc8]`: transient A* pathfinding step scratch queue (`0xa01820`).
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
    // Verified against GamePro.exe `0x9f904e..0x9f9110` / `0xa3f010..0xa3f202`:
    // `sver >= 115` persists `[Chara+0x100..+0x10c]` periodic auto-blink/auto-flash (`290 0x21`/`0x31`).
    let auto_flash = if sver >= 115 {
        let channels = unpack_chara_signed_rgb(r.i32()?);
        let period = r.i32()?;
        let phase = r.i32()?;
        let sawtooth = r.i32()? != 0;
        (period > 0).then_some(NativeActorAutoFlash {
            channels,
            period,
            phase,
            sawtooth,
        })
    } else {
        None
    };
    let step_width = if sver >= 120 { Some(r.i32()?) } else { None };
    // Verified against GamePro.exe `0x9f9184..0x9f9205` / `0xa3f236..0xa3f27f`:
    // `sver >= 133` persists `[Chara+0x134]` (to), `[+0x140]` (dur), `[+0x13c]` (rem) (`290 0x41`).
    let (opacity_offset, opacity_offset_tween) = if sver >= 133 {
        let to = r.i32()?;
        let duration = r.i32()?;
        let remaining = r.i32()?;
        let tween = (duration > 0 && remaining > 0).then_some(NativeScalarTween {
            from: 0,
            to,
            duration,
            remaining: remaining.min(duration),
        });
        (to, tween)
    } else {
        (0, None)
    };
    let tail = read_chara_tail(r, sver)?;
    Some(NativeChara {
        id,
        half_pos: [half_x, half_y],
        height_offset,
        hidden_flag,
        erase_fade,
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
        auto_flash,
        step_width,
        opacity_offset,
        opacity_offset_tween,
        overlay_graphics: tail.overlay_graphics,
        forced_cell: tail.forced_cell,
        masked: tail.masked,
        offset_x: tail.offset_x,
        offset_y: tail.offset_y,
        force_walk_anim: tail.force_walk_anim,
        standing_frame: tail.standing_frame,
        page_base_direction: tail.page_base_direction,
        attached_pictures: tail.attached_pictures,
        route_wait_frames: tail.route_wait_frames,
        dynamic_clone_override: tail.dynamic_clone_override,
        shadow_graphic: tail.shadow_graphic,
        event_name_override: None,
        flash: tail.flash,
        shake: tail.shake,
    })
}

pub(super) fn write_move_route(
    w: &mut SavWriter,
    route: &NativeMoveRoute,
) -> Result<(), SaveError> {
    w.bytes(&route.header);
    let cnt = i32::try_from(route.commands.len()).map_err(|_| {
        SaveError::CorruptSnapshot("move route command count exceeds i32::MAX".into())
    })?;
    w.i32(cnt);
    for cmd in &route.commands {
        let na = u8::try_from(cmd.args.len()).map_err(|_| {
            SaveError::CorruptSnapshot("move route command arg count exceeds u8::MAX".into())
        })?;
        let ns = u8::try_from(cmd.raw_tail.len()).map_err(|_| {
            SaveError::CorruptSnapshot("move route command raw tail exceeds u8::MAX".into())
        })?;
        w.u8(cmd.opcode);
        w.u8(na);
        for &arg in &cmd.args {
            w.i32(arg);
        }
        w.u8(ns);
        w.bytes(&cmd.raw_tail);
    }
    Ok(())
}

fn write_chara_tail(w: &mut SavWriter, sver: u16, ch: &NativeChara) -> Result<(), SaveError> {
    if sver >= 138 {
        let n_ov = ch.overlay_graphics.len().min(i16::MAX as usize);
        w.i16(n_ov as i16);
        for (layer, path) in &ch.overlay_graphics[..n_ov] {
            if sver >= 147 {
                w.i32(*layer);
            }
            w.path_u16(path)?;
        }
        w.i32(ch.forced_cell.map_or(0, |c| c as i32));
        w.u8(u8::from(ch.masked));
        w.i32(ch.offset_x);
        w.i32(ch.offset_y);
    }
    if sver >= 139 {
        w.i32(i32::from(ch.force_walk_anim));
    }
    if sver >= 140 {
        w.i16(ch.standing_frame.unwrap_or(1));
        w.i16(ch.page_base_direction.unwrap_or(ch.direction));
    }
    if sver >= 147 {
        let mut buckets: [Vec<(i32, bool)>; 4] = Default::default();
        for ap in &ch.attached_pictures {
            let idx = (ap.relative_layer.clamp(-1, 2) + 1) as usize;
            buckets[idx].push((ap.pic_id, ap.ignore_map_zoom));
        }
        w.i32(4);
        for bucket in &buckets {
            w.i32(bucket.len() as i32);
            for &(pic_id, ignore_zoom) in bucket {
                w.i32(pic_id);
                w.i32(i32::from(ignore_zoom));
            }
        }
    }
    if sver >= 148 {
        w.i32(ch.route_wait_frames);
    }
    if sver >= 150 {
        if let Some((tag, vals)) = ch.dynamic_clone_override {
            w.i32(tag);
            for v in vals {
                w.i32(v);
            }
        } else {
            w.i32(0);
        }
    }
    if sver >= 152 {
        w.i32(i32::from(ch.shadow_graphic.unwrap_or(0)));
    }
    if sver >= 157 {
        if ch.flash.is_some() || ch.shake.is_some() {
            w.u8(1);
            if let Some(fl) = ch.flash {
                w.i32(pack_chara_signed_rgb(fl.channels));
                w.i32(fl.remaining);
                w.i32(fl.duration);
            } else {
                w.zeros(3 * 4);
            }
            if let Some(sh) = ch.shake {
                w.i32(sh.x);
                w.i32(sh.y);
                w.i32(sh.count);
                w.i32(sh.leg);
                w.i32(sh.remaining);
            } else {
                w.zeros(5 * 4);
            }
        } else {
            w.u8(0);
        }
    }
    Ok(())
}

pub(super) fn write_chara(
    w: &mut SavWriter,
    sver: u16,
    ch: &NativeChara,
    is_map_event: bool,
) -> Result<(), SaveError> {
    w.i32(ch.id);
    w.i32(ch.half_pos[0]);
    w.i32(ch.half_pos[1]);
    w.i32(ch.height_offset);
    w.u8(ch.hidden_flag);
    if sver >= 158 {
        let [rem, dur] = ch
            .erase_fade
            .unwrap_or(if is_map_event { [-1, -1] } else { [0, 0] });
        w.i32(rem);
        w.i32(dur);
    }
    w.i32(ch.tile_id);
    w.path_u16(&ch.graphic)?;
    w.i16(ch.opacity);
    w.i16(ch.blend);
    w.i16(ch.direction);
    w.i16(ch.frame);
    w.u8(u8::from(ch.forced_route_active));
    w.u8(u8::from(ch.through));
    write_move_route(w, &ch.active_route)?;
    write_move_route(w, &ch.saved_page_route)?;
    w.i16(ch.move_type);
    w.i16(ch.move_speed);
    w.i16(ch.move_frequency);
    w.i16(ch.anim_speed);
    w.i16(ch.active_route_cursor);
    w.i16(ch.saved_page_route_cursor);
    w.u8(u8::from(ch.direction_fix));
    w.u8(u8::from(ch.above_player));
    w.u8(u8::from(ch.walk_anim_off));
    w.i32(0); // n_move
    if sver >= 112 {
        let walk_anim = ch.walk_anim_flag.unwrap_or(!ch.walk_anim_off);
        w.u8(u8::from(walk_anim));
        w.u8(u8::from(ch.step_anim));
    }
    if sver >= 115 {
        if let Some(af) = ch.auto_flash {
            w.i32(pack_chara_signed_rgb(af.channels));
            w.i32(af.period);
            w.i32(af.phase);
            w.i32(i32::from(af.sawtooth));
        } else {
            w.zeros(16);
        }
    }
    if sver >= 120 {
        w.i32(ch.step_width.unwrap_or(2));
    }
    if sver >= 133 {
        if let Some(tw) = ch.opacity_offset_tween {
            w.i32(tw.to);
            w.i32(tw.duration);
            w.i32(tw.remaining);
        } else {
            w.i32(ch.opacity_offset);
            w.i32(0);
            w.i32(0);
        }
    }
    write_chara_tail(w, sver, ch)
}
