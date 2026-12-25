//! Fast table-driven YCbCr (`PF_420`, `PF_422`, `PF_444`) -> RGBA8 conversion.
//!
//! Uses ITU-R BT.601 studio-swing coefficients matching Xiph `libtheora` and FFmpeg's
//! default Theora YCbCr conversion (`Y: 16..235`, `Cb/Cr: 16..240`).

use theora_rs::{Colorspace, ImgPlaneRef, PixelFmt, YCbCrRef};

struct YuvLut {
    y: [i32; 256],
    cr_r: [i32; 256],
    cb_g: [i32; 256],
    cr_g: [i32; 256],
    cb_b: [i32; 256],
}

const fn build_bt601_lut() -> YuvLut {
    let mut y = [0i32; 256];
    let mut cr_r = [0i32; 256];
    let mut cb_g = [0i32; 256];
    let mut cr_g = [0i32; 256];
    let mut cb_b = [0i32; 256];
    let mut i = 0usize;
    while i < 256 {
        let v = i as i32;
        // 16-bit fixed-point (shift >> 16) matching standard BT.601 studio swing:
        //   R = 1.16438356 * (Y - 16) + 1.59602678 * (Cr - 128)
        //   G = 1.16438356 * (Y - 16) - 0.39176229 * (Cb - 128) - 0.81296765 * (Cr - 128)
        //   B = 1.16438356 * (Y - 16) + 2.01723214 * (Cb - 128)
        y[i] = 76_309 * (v - 16) + 32_768;
        cr_r[i] = 104_597 * (v - 128);
        cb_g[i] = -25_675 * (v - 128);
        cr_g[i] = -53_279 * (v - 128);
        cb_b[i] = 132_201 * (v - 128);
        i += 1;
    }
    YuvLut {
        y,
        cr_r,
        cb_g,
        cr_g,
        cb_b,
    }
}

static BT601_LUT: YuvLut = build_bt601_lut();

#[inline(always)]
fn clamp_u8(val: i32) -> u8 {
    let shifted = val >> 16;
    if shifted <= 0 {
        0
    } else if shifted >= 255 {
        255
    } else {
        shifted as u8
    }
}

#[inline]
fn plane_row<'a>(
    plane: &ImgPlaneRef<'a>,
    row: usize,
    x_start: usize,
    count: usize,
) -> Option<&'a [u8]> {
    let offset = (plane.data_offset as isize)
        .checked_add((row as isize).checked_mul(plane.stride as isize)?)?
        .checked_add(x_start as isize)?;
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(count)?;
    plane.data.get(start..end)
}

/// Visible picture rectangle within the decoded Theora YCbCr planes.
#[derive(Debug, Clone, Copy)]
pub struct FrameRect {
    pub crop_x: usize,
    pub crop_y: usize,
    pub width: usize,
    pub height: usize,
}

/// Converts the visible picture rectangle from a `theora-rs` `YCbCrRef` into tightly packed
/// RGBA8 bytes (`rect.width * rect.height * 4`).
pub fn ycbcr_to_rgba(
    planes: &YCbCrRef<'_>,
    pixel_fmt: PixelFmt,
    _colorspace: Colorspace,
    rect: FrameRect,
    out: &mut [u8],
) -> Result<(), String> {
    let FrameRect {
        crop_x,
        crop_y,
        width,
        height,
    } = rect;
    let expected = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "RGBA buffer size overflow".to_string())?;
    if out.len() < expected {
        return Err(format!(
            "RGBA output buffer too small: need {expected}, got {}",
            out.len()
        ));
    }

    let y_plane = &planes[0];
    let cb_plane = &planes[1];
    let cr_plane = &planes[2];

    let lut = &BT601_LUT;

    match pixel_fmt {
        PixelFmt::Pf444 => {
            for row in 0..height {
                let sy = crop_y + row;
                let y_row = plane_row(y_plane, sy, crop_x, width)
                    .ok_or_else(|| "luma plane row out of bounds".to_string())?;
                let cb_row = plane_row(cb_plane, sy, crop_x, width)
                    .ok_or_else(|| "cb plane row out of bounds".to_string())?;
                let cr_row = plane_row(cr_plane, sy, crop_x, width)
                    .ok_or_else(|| "cr plane row out of bounds".to_string())?;
                let dst_row = &mut out[row * width * 4..(row + 1) * width * 4];
                for x in 0..width {
                    let yv = lut.y[usize::from(y_row[x])];
                    let cb = usize::from(cb_row[x]);
                    let cr = usize::from(cr_row[x]);
                    let d = x * 4;
                    dst_row[d] = clamp_u8(yv + lut.cr_r[cr]);
                    dst_row[d + 1] = clamp_u8(yv + lut.cb_g[cb] + lut.cr_g[cr]);
                    dst_row[d + 2] = clamp_u8(yv + lut.cb_b[cb]);
                    dst_row[d + 3] = 255;
                }
            }
        }
        PixelFmt::Pf422 => {
            let cx0 = crop_x >> 1;
            let c_width = ((crop_x + width + 1) >> 1).saturating_sub(cx0).max(1);
            for row in 0..height {
                let sy = crop_y + row;
                let y_row = plane_row(y_plane, sy, crop_x, width)
                    .ok_or_else(|| "luma plane row out of bounds".to_string())?;
                let cb_row = plane_row(cb_plane, sy, cx0, c_width)
                    .ok_or_else(|| "cb plane row out of bounds".to_string())?;
                let cr_row = plane_row(cr_plane, sy, cx0, c_width)
                    .ok_or_else(|| "cr plane row out of bounds".to_string())?;
                let dst_row = &mut out[row * width * 4..(row + 1) * width * 4];
                convert_row_hsub2(lut, y_row, cb_row, cr_row, crop_x & 1, dst_row);
            }
        }
        PixelFmt::Reserved => {
            return Err("unsupported reserved Theora pixel format".to_string());
        }
        PixelFmt::Pf420 => {
            let cx0 = crop_x >> 1;
            let c_width = ((crop_x + width + 1) >> 1).saturating_sub(cx0).max(1);
            let odd_x = crop_x & 1;
            for row in 0..height {
                let sy = crop_y + row;
                let csy = sy >> 1;
                let y_row = plane_row(y_plane, sy, crop_x, width)
                    .ok_or_else(|| "luma plane row out of bounds".to_string())?;
                let cb_row = plane_row(cb_plane, csy, cx0, c_width)
                    .ok_or_else(|| "cb plane row out of bounds".to_string())?;
                let cr_row = plane_row(cr_plane, csy, cx0, c_width)
                    .ok_or_else(|| "cr plane row out of bounds".to_string())?;
                let dst_row = &mut out[row * width * 4..(row + 1) * width * 4];
                convert_row_hsub2(lut, y_row, cb_row, cr_row, odd_x, dst_row);
            }
        }
    }

    Ok(())
}

#[inline]
fn convert_row_hsub2(
    lut: &YuvLut,
    y_row: &[u8],
    cb_row: &[u8],
    cr_row: &[u8],
    odd_x: usize,
    dst_row: &mut [u8],
) {
    let width = y_row.len();
    if odd_x == 0 {
        let pairs = width >> 1;
        for p in 0..pairs {
            let cb = usize::from(cb_row[p]);
            let cr = usize::from(cr_row[p]);
            let r_off = lut.cr_r[cr];
            let g_off = lut.cb_g[cb] + lut.cr_g[cr];
            let b_off = lut.cb_b[cb];

            let x0 = p << 1;
            let y0 = lut.y[usize::from(y_row[x0])];
            let d0 = x0 << 2;
            dst_row[d0] = clamp_u8(y0 + r_off);
            dst_row[d0 + 1] = clamp_u8(y0 + g_off);
            dst_row[d0 + 2] = clamp_u8(y0 + b_off);
            dst_row[d0 + 3] = 255;

            let y1 = lut.y[usize::from(y_row[x0 + 1])];
            dst_row[d0 + 4] = clamp_u8(y1 + r_off);
            dst_row[d0 + 5] = clamp_u8(y1 + g_off);
            dst_row[d0 + 6] = clamp_u8(y1 + b_off);
            dst_row[d0 + 7] = 255;
        }
        if (width & 1) != 0 {
            let x = width - 1;
            let p = x >> 1;
            let yv = lut.y[usize::from(y_row[x])];
            let cb = usize::from(cb_row[p]);
            let cr = usize::from(cr_row[p]);
            let d = x << 2;
            dst_row[d] = clamp_u8(yv + lut.cr_r[cr]);
            dst_row[d + 1] = clamp_u8(yv + lut.cb_g[cb] + lut.cr_g[cr]);
            dst_row[d + 2] = clamp_u8(yv + lut.cb_b[cb]);
            dst_row[d + 3] = 255;
        }
    } else {
        for (x, &y_byte) in y_row.iter().enumerate().take(width) {
            let cx = (x + 1) >> 1;
            let yv = lut.y[usize::from(y_byte)];
            let cb = usize::from(cb_row[cx]);
            let cr = usize::from(cr_row[cx]);
            let d = x << 2;
            dst_row[d] = clamp_u8(yv + lut.cr_r[cr]);
            dst_row[d + 1] = clamp_u8(yv + lut.cb_g[cb] + lut.cr_g[cr]);
            dst_row[d + 2] = clamp_u8(yv + lut.cb_b[cb]);
            dst_row[d + 3] = 255;
        }
    }
}
