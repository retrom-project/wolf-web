//! Native WOLF `.sav` Section 6 picture (`Pic::Load` `0x98a040`) and ScreenMask history
//! (`0x9877d0`) binary parsers covering in-flight `op=150`/`op=290` tweens, free deformation,
//! conversion filters, video playback, and `sver >= 160` string length upgrades.

use super::reader::SavReader;
use super::types::{
    NativeAxisTween, NativeColorEffect, NativeColorFlash, NativeColorTransition, NativeFreeDeform,
    NativePatternAnim, NativePicture, NativeScalarTween, NativeScalePulse, NativeScreenMaskEntry,
    NativeSwing, NativeVideoState, NativeZoomTween,
};

/// Hard cap on imported picture entries per save file.
const MAX_SAV_PICTURES: usize = 65_536;
/// Hard cap on persisted conversion filters per picture (`Pic+0x50c`).
const MAX_PIC_FILTERS: usize = 256;

const fn unpack_rgb(packed: i32) -> [i32; 3] {
    [(packed >> 16) & 0xFF, (packed >> 8) & 0xFF, packed & 0xFF]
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

fn read_pic_v114_free_deform(r: &mut SavReader<'_>, sver: u16) -> Option<(bool, NativeFreeDeform)> {
    let sharp = r.u8()? != 0;
    let active = r.u8()? != 0;
    let mut to_x = [0i32; 4];
    let mut to_y = [0i32; 4];
    for slot in &mut to_x {
        *slot = r.i32()?;
    }
    for slot in &mut to_y {
        *slot = r.i32()?;
    }
    let to_corners = std::array::from_fn(|i| [to_x[i], to_y[i]]);
    let from_corners = if sver >= 154 {
        let mut from_x = [0i32; 4];
        let mut from_y = [0i32; 4];
        for slot in &mut from_x {
            *slot = r.i32()?;
        }
        for slot in &mut from_y {
            *slot = r.i32()?;
        }
        Some(std::array::from_fn(|i| [from_x[i], from_y[i]]))
    } else {
        None
    };
    Some((
        sharp,
        NativeFreeDeform {
            active,
            to_corners,
            from_corners,
        },
    ))
}

fn read_pic_v129_effects(
    r: &mut SavReader<'_>,
) -> Option<(
    NativeAxisTween,
    NativeAxisTween,
    NativeScalarTween,
    NativeScalarTween,
)> {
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

    let _misc_4ec = r.i32()?;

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
    Some((
        rot_scale_offset,
        scale_effect,
        rotation_effect,
        opacity_effect,
    ))
}

struct PicFiltersAndCrop {
    filters: Vec<Vec<i32>>,
    sharp_558: bool,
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
    let sharp_558 = r.i32()? != 0;
    let _flags_55c = r.i32()?;
    let has_crop = r.i32()?;
    let crop_x = r.i32()?;
    let crop_w = r.i32()?;
    let crop_y = r.i32()?;
    let crop_h = r.i32()?;
    let crop_rect =
        (has_crop != 0 && crop_w > 0 && crop_h > 0).then_some([crop_x, crop_y, crop_w, crop_h]);
    Some(PicFiltersAndCrop {
        filters,
        sharp_558,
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
    rot_scale_offset: NativeAxisTween,
    scale_effect: NativeAxisTween,
    rotation_effect: NativeScalarTween,
    opacity_effect: NativeScalarTween,
    video: Option<NativeVideoState>,
    conversion_filters: Vec<Vec<i32>>,
    sharp_558: bool,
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

    r.skip_if(sver >= 118, 3 * 4)?;

    let (rot_scale_offset, scale_effect, rotation_effect, opacity_effect) = if sver >= 129 {
        read_pic_v129_effects(r)?
    } else {
        (
            NativeAxisTween::zero(),
            NativeAxisTween::constant([100, 100]),
            NativeScalarTween::default(),
            NativeScalarTween::default(),
        )
    };

    let video = if sver >= 135 {
        let position_ms = r.i32()?;
        let speed_pct = r.i32()?;
        let reserved = r.i32()?;
        let volume_pct = r.i32()?;
        let playing = r.i32()?;
        Some(NativeVideoState {
            position_ms,
            speed_pct,
            reserved,
            volume_pct,
            playing,
        })
    } else {
        None
    };

    let fc = if sver >= 137 {
        read_pic_v137_filters_and_crop(r)?
    } else {
        PicFiltersAndCrop {
            filters: Vec::new(),
            sharp_558: false,
            crop_rect: None,
        }
    };
    let (conversion_filters, sharp_558, crop_rect) = (fc.filters, fc.sharp_558, fc.crop_rect);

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
        rot_scale_offset,
        scale_effect,
        rotation_effect,
        opacity_effect,
        video,
        conversion_filters,
        sharp_558,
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
    let map_relative = r.u8()? != 0;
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
    let masked = if sver >= 107 { r.u8()? != 0 } else { false };
    let (sharp_307, free_deform) = if sver >= 114 {
        let (s, fd) = read_pic_v114_free_deform(r, sver)?;
        (s, Some(fd))
    } else {
        (false, None)
    };
    let tail = read_pic_versioned_tail(r, sver)?;

    Some(NativePicture {
        id,
        map_relative,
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
        masked,
        sharp: sharp_307 || tail.sharp_558,
        free_deform,
        color_effect: tail.color_effect,
        scale_pulse: tail.scale_pulse,
        pattern_anim: tail.pattern_anim,
        rot_scale_offset: tail.rot_scale_offset,
        scale_effect: tail.scale_effect,
        rotation_effect: tail.rotation_effect,
        opacity_effect: tail.opacity_effect,
        video: tail.video,
        conversion_filters: tail.conversion_filters,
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
