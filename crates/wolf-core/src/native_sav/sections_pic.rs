//! Native WOLF `.sav` Section 6 picture (`Pic::Load` `0x98a040` / `Pic::Save` `0x987e80`) and
//! ScreenMask history (`0x9877d0` / `0x9875c0`) binary parsers and serializers covering in-flight
//! `op=150`/`op=290` tweens, free deformation, conversion filters, video playback, and `sver >= 160`
//! string length upgrades.

use super::reader::SavReader;
use super::types::{
    NativeAxisTween, NativeColorEffect, NativeColorFlash, NativeColorTransition, NativeFreeDeform,
    NativePatternAnim, NativePicture, NativeScalarTween, NativeScalePulse, NativeScreenMaskEntry,
    NativeSwing, NativeVideoState, NativeZoomTween,
};
use super::writer::SavWriter;
use crate::save::SaveError;

/// Hard cap on imported picture entries per save file.
const MAX_SAV_PICTURES: usize = 65_536;
/// Hard cap on persisted conversion filters per picture (`Pic+0x50c`).
const MAX_PIC_FILTERS: usize = 256;

const fn unpack_rgb(packed: i32) -> [i32; 3] {
    [(packed >> 16) & 0xFF, (packed >> 8) & 0xFF, packed & 0xFF]
}

const fn pack_rgb(rgb: [i32; 3]) -> i32 {
    let r = if rgb[0] < 0 {
        0
    } else if rgb[0] > 255 {
        255
    } else {
        rgb[0]
    };
    let g = if rgb[1] < 0 {
        0
    } else if rgb[1] > 255 {
        255
    } else {
        rgb[1]
    };
    let b = if rgb[2] < 0 {
        0
    } else if rgb[2] > 255 {
        255
    } else {
        rgb[2]
    };
    (r << 16) | (g << 8) | b
}

fn read_pic_v105_effects(
    r: &mut SavReader<'_>,
) -> Option<(NativeColorTransition, NativeAxisTween, NativeZoomTween)> {
    let to_packed = r.i32()?;
    let from_packed = r.i32()?;
    let tone_rem = r.i32()?;
    let tone_dur = r.i32()?;
    let color_transition = NativeColorTransition {
        from_rgb: unpack_rgb(from_packed),
        to_rgb: unpack_rgb(to_packed),
        duration: tone_dur,
        remaining: tone_rem,
    };

    let off_to_x = r.i32()?;
    let off_to_y = r.i32()?;
    let off_from_x = r.i32()?;
    let off_from_y = r.i32()?;
    let off_rem = r.i32()?;
    let off_dur = r.i32()?;
    let offset_effect = NativeAxisTween {
        from: [off_from_x, off_from_y],
        to: [off_to_x, off_to_y],
        duration: off_dur,
        remaining: off_rem,
    };

    let z_to_x = r.i32()?;
    let z_from_x = r.i32()?;
    let z_to_y = r.i32()?;
    let z_from_y = r.i32()?;
    let z_rem = r.i32()?;
    let z_dur = r.i32()?;
    let z_to_pct = r.i32()?;
    let z_from_pct = r.i32()?;
    let zoom = NativeZoomTween {
        from: [z_from_x, z_from_y, z_from_pct],
        to: [z_to_x, z_to_y, z_to_pct],
        duration: z_dur,
        remaining: z_rem,
    };
    Some((color_transition, offset_effect, zoom))
}

/// Permutation between WOLF native free-deform Z-order `[TL, TR, BL, BR]` (`GamePro.exe`
/// `0x99a432..0x99a47f`) and `wolf-core` clockwise `[TL, TR, BR, BL]` (self-inverse).
const FREE_DEFORM_WIRE_TO_CW: [usize; 4] = [0, 1, 3, 2];

fn read_pic_v114_free_deform(r: &mut SavReader<'_>, sver: u16) -> Option<(bool, NativeFreeDeform)> {
    let mode_307 = r.u8()? != 0;
    let active = r.u8()? != 0;
    let mut to_x = [0i32; 4];
    let mut to_y = [0i32; 4];
    for slot in &mut to_x {
        *slot = r.i32()?;
    }
    for slot in &mut to_y {
        *slot = r.i32()?;
    }
    let to_corners = std::array::from_fn(|cw| {
        let w = FREE_DEFORM_WIRE_TO_CW[cw];
        [to_x[w], to_y[w]]
    });
    let from_corners = if sver >= 154 {
        let mut from_x = [0i32; 4];
        let mut from_y = [0i32; 4];
        for slot in &mut from_x {
            *slot = r.i32()?;
        }
        for slot in &mut from_y {
            *slot = r.i32()?;
        }
        Some(std::array::from_fn(|cw| {
            let w = FREE_DEFORM_WIRE_TO_CW[cw];
            [from_x[w], from_y[w]]
        }))
    } else {
        None
    };
    Some((
        mode_307,
        NativeFreeDeform {
            active,
            to_corners,
            from_corners,
        },
    ))
}

struct PicV129Effects {
    rot_scale_offset: NativeAxisTween,
    scale_effect: NativeAxisTween,
    rotation_effect: NativeScalarTween,
    sharp: bool,
    opacity_effect: NativeScalarTween,
}

fn read_pic_v129_effects(r: &mut SavReader<'_>) -> Option<PicV129Effects> {
    let rso = NativeAxisTween {
        to: [r.i32()?, 0],
        from: [r.i32()?, 0],
        duration: 0,
        remaining: 0,
    };
    let rso_to_y = r.i32()?;
    let rso_from_y = r.i32()?;
    let rso_dur = r.i32()?;
    let rso_rem = r.i32()?;
    let rot_scale_offset = NativeAxisTween {
        from: [rso.from[0], rso_from_y],
        to: [rso.to[0], rso_to_y],
        duration: rso_dur,
        remaining: rso_rem,
    };

    let sc_to_x = r.i32()?;
    let sc_from_x = r.i32()?;
    let sc_to_y = r.i32()?;
    let sc_from_y = r.i32()?;
    let sc_dur = r.i32()?;
    let sc_rem = r.i32()?;
    let scale_effect = NativeAxisTween {
        from: [sc_from_x, sc_from_y],
        to: [sc_to_x, sc_to_y],
        duration: sc_dur,
        remaining: sc_rem,
    };

    let rot_to = r.i32()?;
    let rot_from = r.i32()?;
    let rot_dur = r.i32()?;
    let rot_rem = r.i32()?;
    let rotation_effect = NativeScalarTween {
        from: rot_from,
        to: rot_to,
        duration: rot_dur,
        remaining: rot_rem,
    };

    // GamePro.exe `0x9a82e7`: `[Pic+0x4ec] == 1` enables `DX_DRAWMODE_NEAREST` (`Sys[123]`).
    let sharp = r.i32()? == 1;

    let op_to = r.i32()?;
    let op_from = r.i32()?;
    let op_dur = r.i32()?;
    let op_rem = r.i32()?;
    let opacity_effect = NativeScalarTween {
        from: op_from,
        to: op_to,
        duration: op_dur,
        remaining: op_rem,
    };
    Some(PicV129Effects {
        rot_scale_offset,
        scale_effect,
        rotation_effect,
        sharp,
        opacity_effect,
    })
}

struct PicFiltersAndCrop {
    filters: Vec<Vec<i32>>,
    masked: bool,
    special_source_kind: i32,
    crop_rect: Option<[i32; 4]>,
}

fn read_pic_v137_filters_and_crop(r: &mut SavReader<'_>) -> Option<PicFiltersAndCrop> {
    let n1 = r.count_i32()?;
    let mut filters = Vec::with_capacity(n1.min(MAX_PIC_FILTERS));
    for _ in 0..n1 {
        let n2 = r.count_i32()?;
        let mut params = Vec::with_capacity(n2.min(16));
        for _ in 0..n2 {
            let v = r.i32()?;
            if params.len() < 16 {
                params.push(v);
            }
        }
        if filters.len() < MAX_PIC_FILTERS {
            filters.push(params);
        }
    }
    // GamePro.exe `0x987590` / `0x9a82cf`: `[Pic+0x558] == 1` enables ScreenMask (`0` or `-1` disables).
    let masked = r.i32()? == 1;
    // GamePro.exe `0x98c8d5..0x98c8ef`: `[Pic+0x55c]` = 1 `<SCREENSHOT>`, 2 `<MAP_SCREENSHOT>`, 3 `<XY_IMAGE>`.
    let special_source_kind = r.i32()?;
    let has_crop = r.i32()?;
    let crop_x = r.i32()?;
    let crop_w = r.i32()?;
    let crop_y = r.i32()?;
    let crop_h = r.i32()?;
    let crop_rect =
        (has_crop != 0 && crop_w > 0 && crop_h > 0).then_some([crop_x, crop_y, crop_w, crop_h]);
    Some(PicFiltersAndCrop {
        filters,
        masked,
        special_source_kind,
        crop_rect,
    })
}

fn read_pic_v157_transients(
    r: &mut SavReader<'_>,
) -> Option<(
    Option<NativeColorFlash>,
    Option<NativeColorFlash>,
    Option<NativeSwing>,
)> {
    if r.u8()? == 0 {
        return Some((None, None, None));
    }
    let ov_rgb = unpack_rgb(r.i32()?);
    let ov_dur = r.i32()?;
    let ov_rem = r.i32()?;
    let color_overlay = (ov_dur > 0 && ov_rem > 0).then_some(NativeColorFlash {
        rgb: ov_rgb,
        duration: ov_dur,
        remaining: ov_rem,
    });

    let fl_rgb = unpack_rgb(r.i32()?);
    let fl_dur = r.i32()?;
    let fl_rem = r.i32()?;
    let color_flash = (fl_dur > 0 && fl_rem > 0).then_some(NativeColorFlash {
        rgb: fl_rgb,
        duration: fl_dur,
        remaining: fl_rem,
    });

    let sx = r.i32()?;
    let sy = r.i32()?;
    let cur_x = r.i32()?;
    let cur_y = r.i32()?;
    let count = r.i32()?;
    let leg = r.i32()?;
    let rem = r.i32()?;
    let swing = (count > 0 && leg > 0).then_some(NativeSwing {
        x: sx,
        y: sy,
        cur_x,
        cur_y,
        count,
        leg,
        remaining: rem,
    });
    Some((color_overlay, color_flash, swing))
}

struct PicVersionedTail {
    color_effect: Option<NativeColorEffect>,
    scale_pulse: Option<NativeScalePulse>,
    pattern_anim: Option<NativePatternAnim>,
    shape_meta: [i32; 3],
    rot_scale_offset: NativeAxisTween,
    scale_effect: NativeAxisTween,
    rotation_effect: NativeScalarTween,
    sharp: bool,
    opacity_effect: NativeScalarTween,
    video: Option<NativeVideoState>,
    conversion_filters: Vec<Vec<i32>>,
    masked: bool,
    special_source_kind: i32,
    crop_rect: Option<[i32; 4]>,
    draw_priority: i32,
    line_thickness: i32,
    color_overlay: Option<NativeColorFlash>,
    color_flash: Option<NativeColorFlash>,
    swing: Option<NativeSwing>,
}

fn read_pic_versioned_tail(r: &mut SavReader<'_>, sver: u16) -> Option<PicVersionedTail> {
    let color_effect = if sver >= 115 {
        let rgb = unpack_rgb(r.i32()?);
        let duration = r.i32()?;
        let phase = r.i32()?;
        let sawtooth = r.i32()? != 0;
        (duration > 0).then_some(NativeColorEffect {
            rgb,
            duration,
            phase,
            sawtooth,
        })
    } else {
        None
    };

    let scale_pulse = if sver >= 116 {
        let ax = r.i32()?;
        let ay = r.i32()?;
        let remaining = r.i32()?;
        let duration = r.i32()?;
        let pause = r.i32()?;
        (duration > 0).then_some(NativeScalePulse {
            amount: [ax, ay],
            duration,
            remaining,
            pause,
        })
    } else {
        None
    };

    let pattern_anim = if sver >= 117 {
        let first = r.i32()?;
        let last = r.i32()?;
        let duration = r.i32()?;
        let remaining = r.i32()?;
        let mode = r.i32()?;
        let current = r.i32()?;
        // Skip 6 editor-debugger creator metadata ints (`Pic+0x490..+0x4a8`).
        r.skip(6 * 4)?;
        (duration > 0 || (first > 0 && last > 0 && current > 0)).then_some(NativePatternAnim {
            first,
            last,
            duration,
            remaining,
            mode,
            current,
        })
    } else {
        None
    };

    // GamePro.exe `0x9891f9..0x989277` / `0x993a26..0x993c71`: `[Pic+0x4e0..+0x4e8]` procedural
    // shape descriptor `[shape_type, tri_dir, filled]` (default `[-1, -1, 1]`).
    let shape_meta = if sver >= 118 {
        [r.i32()?, r.i32()?, r.i32()?]
    } else {
        [-1, -1, 1]
    };

    let v129 = if sver >= 129 {
        read_pic_v129_effects(r)?
    } else {
        PicV129Effects {
            rot_scale_offset: NativeAxisTween::zero(),
            scale_effect: NativeAxisTween::constant([100, 100]),
            rotation_effect: NativeScalarTween::default(),
            sharp: false,
            opacity_effect: NativeScalarTween::default(),
        }
    };

    let video = if sver >= 135 {
        // Exact `GamePro.exe` `Pic+0x4f0..+0x500` layout (`0x9a011b..0x9a0219`).
        let position_ms = r.i32()?;
        let playing = r.i32()?;
        let looping = r.i32()?;
        let volume_pct = r.i32()?;
        let speed_pct = r.i32()?;
        Some(NativeVideoState {
            position_ms,
            playing,
            looping,
            volume_pct,
            speed_pct,
        })
    } else {
        None
    };

    let fc = if sver >= 137 {
        read_pic_v137_filters_and_crop(r)?
    } else {
        PicFiltersAndCrop {
            filters: Vec::new(),
            masked: false,
            special_source_kind: 0,
            crop_rect: None,
        }
    };
    let (conversion_filters, masked, special_source_kind, crop_rect) =
        (fc.filters, fc.masked, fc.special_source_kind, fc.crop_rect);

    let draw_priority = if sver >= 143 { r.i32()? } else { 0 };
    let line_thickness = if sver >= 145 { r.i32()? } else { 1 };
    let (color_overlay, color_flash, swing) = if sver >= 157 {
        read_pic_v157_transients(r)?
    } else {
        (None, None, None)
    };

    Some(PicVersionedTail {
        color_effect,
        scale_pulse,
        pattern_anim,
        shape_meta,
        rot_scale_offset: v129.rot_scale_offset,
        scale_effect: v129.scale_effect,
        rotation_effect: v129.rotation_effect,
        sharp: v129.sharp,
        opacity_effect: v129.opacity_effect,
        video,
        conversion_filters,
        masked,
        special_source_kind,
        crop_rect,
        draw_priority,
        line_thickness,
        color_overlay,
        color_flash,
        swing,
    })
}

fn read_pic(r: &mut SavReader<'_>, sver: u16) -> Option<NativePicture> {
    let id = r.i32()?;
    // GamePro.exe `0x98a0e1`/`0x98a116`: `[Pic+0x318]` = deleting (fade-out), `[Pic+0x319]` = deleted.
    let deleting = r.u8()? != 0;
    let deleted = r.u8()? != 0;
    let anchor = r.u16()?;
    let pic_type = r.u8()?;
    let special_flag = r.u8()?;
    // GamePro.exe `0x98a208`: `sver >= 160` (`0xa0`) uses u32 length prefix for picture content.
    let content = if sver >= 160 {
        r.path_u32()?
    } else {
        r.path_u16()?
    };
    let x = r.i32()?;
    let y = r.i32()?;
    let from_position = if sver >= 154 {
        Some([r.i32()?, r.i32()?])
    } else {
        None
    };
    let div_x = r.i32()?;
    let div_y = r.i32()?;
    let pattern = r.i32()?;
    let opacity = r.i32()?;
    let from_opacity = if sver >= 155 { Some(r.i32()?) } else { None };
    let blend = r.i32()?;
    // GamePro.exe `0x988390`/`0x9883cf` + `Pic::Tick`: `+0x208` = remaining, `+0x20c` = duration.
    let remaining = r.i32()?;
    let duration = r.i32()?;
    let scale_x = r.i32()?;
    let scale_y = r.i32()?;
    let from_scale = if sver >= 155 {
        Some([r.i32()?, r.i32()?])
    } else {
        None
    };
    let angle = r.i32()?;
    let from_angle = if sver >= 155 { Some(r.i32()?) } else { None };
    let base_color_to = [r.i32()?, r.i32()?, r.i32()?];
    let base_color_from = [r.i32()?, r.i32()?, r.i32()?];

    let (color_transition, offset_effect, zoom) = if sver >= 105 {
        read_pic_v105_effects(r)?
    } else {
        (
            NativeColorTransition::default(),
            NativeAxisTween::zero(),
            NativeZoomTween::default(),
        )
    };
    // GamePro.exe `0x98b40c` / `0x993923`: `[Pic+0x306]` = map_relative (`op=150` bit `0x0200_0000`).
    let map_relative = if sver >= 107 { r.u8()? != 0 } else { false };
    let (mode_307, free_deform) = if sver >= 114 {
        let (m, fd) = read_pic_v114_free_deform(r, sver)?;
        (m, Some(fd))
    } else {
        (false, None)
    };
    let tail = read_pic_versioned_tail(r, sver)?;

    Some(NativePicture {
        id,
        deleting,
        deleted,
        anchor,
        pic_type,
        special_flag,
        content,
        position: [x, y],
        from_position,
        div_x,
        div_y,
        pattern,
        opacity,
        from_opacity,
        blend,
        remaining,
        duration,
        scale_x,
        scale_y,
        from_scale,
        angle,
        from_angle,
        base_color_to,
        base_color_from,
        color_rgb: color_transition.to_rgb,
        color_transition,
        offset_effect,
        zoom,
        map_relative,
        mode_307,
        masked: tail.masked,
        sharp: tail.sharp,
        free_deform,
        color_effect: tail.color_effect,
        scale_pulse: tail.scale_pulse,
        pattern_anim: tail.pattern_anim,
        shape_meta: tail.shape_meta,
        rot_scale_offset: tail.rot_scale_offset,
        scale_effect: tail.scale_effect,
        rotation_effect: tail.rotation_effect,
        opacity_effect: tail.opacity_effect,
        video: tail.video,
        conversion_filters: tail.conversion_filters,
        special_source_kind: tail.special_source_kind,
        crop_rect: tail.crop_rect,
        draw_priority: tail.draw_priority,
        line_thickness: tail.line_thickness,
        color_overlay: tail.color_overlay,
        color_flash: tail.color_flash,
        swing: tail.swing,
    })
}

pub(super) fn read_sec6_pictures(
    r: &mut SavReader<'_>,
    sver: u16,
) -> Option<(Vec<NativePicture>, Vec<NativeScreenMaskEntry>)> {
    let raw_pics = r.i16()?;
    let n_pics = usize::try_from(raw_pics).ok()?;
    if n_pics > MAX_SAV_PICTURES {
        return None;
    }
    let mut pictures = Vec::with_capacity(n_pics.min(256));
    for _ in 0..n_pics {
        pictures.push(read_pic(r, sver)?);
    }
    let mut mask_entries = Vec::new();
    if sver >= 147 {
        let n = r.count_i32()?;
        mask_entries.reserve(n.min(64));
        for _ in 0..n {
            let path = r.path_u32()?;
            let x = r.i32()?;
            let y = r.i32()?;
            let mode = r.i32()?;
            mask_entries.push(NativeScreenMaskEntry { path, x, y, mode });
        }
    }
    Some((pictures, mask_entries))
}

fn write_pic_v105_effects(w: &mut SavWriter, pic: &NativePicture) {
    let ct = pic.color_transition;
    w.i32(pack_rgb(ct.to_rgb));
    w.i32(pack_rgb(ct.from_rgb));
    w.i32(ct.remaining);
    w.i32(ct.duration);

    let off = pic.offset_effect;
    w.i32(off.to[0]);
    w.i32(off.to[1]);
    w.i32(off.from[0]);
    w.i32(off.from[1]);
    w.i32(off.remaining);
    w.i32(off.duration);

    let zm = pic.zoom;
    w.i32(zm.to[0]);
    w.i32(zm.from[0]);
    w.i32(zm.to[1]);
    w.i32(zm.from[1]);
    w.i32(zm.remaining);
    w.i32(zm.duration);
    w.i32(zm.to[2]);
    w.i32(zm.from[2]);
}

fn write_pic_v114_free_deform(w: &mut SavWriter, sver: u16, pic: &NativePicture) {
    w.u8(u8::from(pic.mode_307));
    if let Some(fd) = pic.free_deform {
        w.u8(u8::from(fd.active));
        // Convert clockwise `[TL, TR, BR, BL]` back to native wire Z-order `[TL, TR, BL, BR]`.
        for &cw in &FREE_DEFORM_WIRE_TO_CW {
            w.i32(fd.to_corners[cw][0]);
        }
        for &cw in &FREE_DEFORM_WIRE_TO_CW {
            w.i32(fd.to_corners[cw][1]);
        }
        if sver >= 154 {
            let from = fd.from_corners.unwrap_or(fd.to_corners);
            for &cw in &FREE_DEFORM_WIRE_TO_CW {
                w.i32(from[cw][0]);
            }
            for &cw in &FREE_DEFORM_WIRE_TO_CW {
                w.i32(from[cw][1]);
            }
        }
    } else {
        w.u8(0);
        w.zeros(8 * 4);
        if sver >= 154 {
            w.zeros(8 * 4);
        }
    }
}

fn write_pic_v129_effects(w: &mut SavWriter, pic: &NativePicture) {
    let rso = pic.rot_scale_offset;
    w.i32(rso.to[0]);
    w.i32(rso.from[0]);
    w.i32(rso.to[1]);
    w.i32(rso.from[1]);
    w.i32(rso.duration);
    w.i32(rso.remaining);

    let sc = pic.scale_effect;
    w.i32(sc.to[0]);
    w.i32(sc.from[0]);
    w.i32(sc.to[1]);
    w.i32(sc.from[1]);
    w.i32(sc.duration);
    w.i32(sc.remaining);

    let rot = pic.rotation_effect;
    w.i32(rot.to);
    w.i32(rot.from);
    w.i32(rot.duration);
    w.i32(rot.remaining);

    // `[Pic+0x4ec]`: nearest-neighbor sharp scaling (`Sys[123]`, `0x9a82e7`).
    w.i32(i32::from(pic.sharp));

    let op = pic.opacity_effect;
    w.i32(op.to);
    w.i32(op.from);
    w.i32(op.duration);
    w.i32(op.remaining);
}

fn write_pic_versioned_tail(w: &mut SavWriter, sver: u16, pic: &NativePicture) {
    if sver >= 115 {
        if let Some(ce) = pic.color_effect {
            w.i32(pack_rgb(ce.rgb));
            w.i32(ce.duration);
            w.i32(ce.phase);
            w.i32(i32::from(ce.sawtooth));
        } else {
            w.zeros(4 * 4);
        }
    }
    if sver >= 116 {
        if let Some(sp) = pic.scale_pulse {
            w.i32(sp.amount[0]);
            w.i32(sp.amount[1]);
            w.i32(sp.remaining);
            w.i32(sp.duration);
            w.i32(sp.pause);
        } else {
            w.zeros(5 * 4);
        }
    }
    if sver >= 117 {
        if let Some(pa) = pic.pattern_anim {
            w.i32(pa.first);
            w.i32(pa.last);
            w.i32(pa.duration);
            w.i32(pa.remaining);
            w.i32(pa.mode);
            w.i32(pa.current);
        } else {
            w.zeros(6 * 4);
        }
        for _ in 0..6 {
            w.i32(-1);
        }
    }
    if sver >= 118 {
        for v in pic.shape_meta {
            w.i32(v);
        }
    }
    if sver >= 129 {
        write_pic_v129_effects(w, pic);
    }
    if sver >= 135 {
        if let Some(v) = pic.video {
            w.i32(v.position_ms);
            w.i32(v.playing);
            w.i32(v.looping);
            w.i32(v.volume_pct);
            w.i32(v.speed_pct);
        } else if pic.pic_type == 0 {
            // Native `Pic::Show` (`0x98f315..0x98f340`) defaults for non-video `pic_type == 0`.
            w.i32(0);
            w.i32(1);
            w.i32(0);
            w.i32(100);
            w.i32(100);
        } else {
            // Native `Pic::Reset` (`0x98d453`) defaults for text/non-image slots.
            w.i32(-1);
            w.i32(-1);
            w.i32(0);
            w.i32(100);
            w.i32(100);
        }
    }
    if sver >= 137 {
        let filters = &pic.conversion_filters[..pic.conversion_filters.len().min(MAX_PIC_FILTERS)];
        w.i32(filters.len() as i32);
        for item in filters {
            let params = &item[..item.len().min(16)];
            w.i32(params.len() as i32);
            for &v in params {
                w.i32(v);
            }
        }
        // `[Pic+0x558]`: ScreenMask participation (`0x987590` / `0x9a82cf`).
        w.i32(i32::from(pic.masked));
        // `[Pic+0x55c]`: special source marker (`0` normal, `1/2` screenshot, `3` `<XY_IMAGE>`).
        w.i32(pic.special_source_kind);
        if let Some([cx, cy, cw, ch]) = pic.crop_rect {
            w.i32(1);
            w.i32(cx);
            w.i32(cw);
            w.i32(cy);
            w.i32(ch);
        } else {
            w.zeros(5 * 4);
        }
    }
    if sver >= 143 {
        w.i32(pic.draw_priority);
    }
    if sver >= 145 {
        w.i32(pic.line_thickness.max(1));
    }
    if sver >= 157 {
        let has_transients =
            pic.color_overlay.is_some() || pic.color_flash.is_some() || pic.swing.is_some();
        if has_transients {
            w.u8(1);
            if let Some(ov) = pic.color_overlay {
                w.i32(pack_rgb(ov.rgb));
                w.i32(ov.duration);
                w.i32(ov.remaining);
            } else {
                w.zeros(3 * 4);
            }
            if let Some(fl) = pic.color_flash {
                w.i32(pack_rgb(fl.rgb));
                w.i32(fl.duration);
                w.i32(fl.remaining);
            } else {
                w.zeros(3 * 4);
            }
            if let Some(sw) = pic.swing {
                w.i32(sw.x);
                w.i32(sw.y);
                w.i32(sw.cur_x);
                w.i32(sw.cur_y);
                w.i32(sw.count);
                w.i32(sw.leg);
                w.i32(sw.remaining);
            } else {
                w.zeros(7 * 4);
            }
        } else {
            w.u8(0);
        }
    }
}

fn write_pic(w: &mut SavWriter, sver: u16, pic: &NativePicture) -> Result<(), SaveError> {
    w.i32(pic.id);
    w.u8(u8::from(pic.deleting));
    w.u8(u8::from(pic.deleted));
    w.u16(pic.anchor);
    w.u8(pic.pic_type);
    w.u8(pic.special_flag);
    w.pic_content(sver, pic.pic_type, &pic.content)?;
    w.i32(pic.position[0]);
    w.i32(pic.position[1]);
    if sver >= 154 {
        let from = pic.from_position.unwrap_or(pic.position);
        w.i32(from[0]);
        w.i32(from[1]);
    }
    w.i32(pic.div_x);
    w.i32(pic.div_y);
    w.i32(pic.pattern);
    w.i32(pic.opacity);
    if sver >= 155 {
        w.i32(pic.from_opacity.unwrap_or(pic.opacity));
    }
    w.i32(pic.blend);
    w.i32(pic.remaining);
    w.i32(pic.duration);
    w.i32(pic.scale_x);
    w.i32(pic.scale_y);
    if sver >= 155 {
        let from_sc = pic.from_scale.unwrap_or([pic.scale_x, pic.scale_y]);
        w.i32(from_sc[0]);
        w.i32(from_sc[1]);
    }
    w.i32(pic.angle);
    if sver >= 155 {
        w.i32(pic.from_angle.unwrap_or(pic.angle));
    }
    for v in pic.base_color_to {
        w.i32(v);
    }
    for v in pic.base_color_from {
        w.i32(v);
    }
    if sver >= 105 {
        write_pic_v105_effects(w, pic);
    }
    if sver >= 107 {
        w.u8(u8::from(pic.map_relative));
    }
    if sver >= 114 {
        write_pic_v114_free_deform(w, sver, pic);
    }
    write_pic_versioned_tail(w, sver, pic);
    Ok(())
}

pub(super) fn write_sec6_pictures(
    w: &mut SavWriter,
    sver: u16,
    pictures: &[NativePicture],
    screen_mask_ops: &[NativeScreenMaskEntry],
) -> Result<(), SaveError> {
    let count = i16::try_from(pictures.len()).map_err(|_| {
        SaveError::CorruptSnapshot(format!(
            "picture count {} exceeds native i16::MAX",
            pictures.len()
        ))
    })?;
    w.i16(count);
    for pic in pictures {
        write_pic(w, sver, pic)?;
    }
    if sver >= 147 {
        let n_mask = i32::try_from(screen_mask_ops.len()).map_err(|_| {
            SaveError::CorruptSnapshot("screen mask op count exceeds i32::MAX".into())
        })?;
        w.i32(n_mask);
        for entry in screen_mask_ops {
            w.path_u32(&entry.path)?;
            w.i32(entry.x);
            w.i32(entry.y);
            w.i32(entry.mode);
        }
    }
    Ok(())
}
