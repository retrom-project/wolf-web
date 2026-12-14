//! Procedural simple-window shape parsers (`<SQUARE>`, `<CIRCLE>`, `<TRI-*>`, `<LINE>`,
//! `<GRADX/Y>`, `<CUT/X...>`) and pure-data GPU quad emitters.

use super::{PictureError, PictureSource, ShapeKind};
use crate::render_scene::{
    BlendMode, DrawQuad, GradientSpec, QuadGeometry, RenderLayer, TextureRef, UvRect, WOLF_PI,
};

const MAX_SHAPE_AXIS: i32 = 16_777_216;

/// Grouped draw parameters for [`emit_shape_quads`].
pub(super) struct ShapeDrawStyle {
    pub layer: RenderLayer,
    pub rect: [f32; 4],
    pub rotation: f32,
    pub opacity: u8,
    pub rgb_tint: [i16; 3],
    pub blend: BlendMode,
    pub masked: bool,
}

impl ShapeDrawStyle {
    fn push_quad(&self, geometry: QuadGeometry, rotation: f32, out: &mut Vec<DrawQuad>) {
        out.push(DrawQuad {
            layer: self.layer,
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry,
            rotation,
            opacity: self.opacity,
            rgb_tint: self.rgb_tint,
            blend: self.blend,
            masked: self.masked,
        });
    }

    fn rotate_point(&self, px: f32, py: f32) -> [f32; 2] {
        if self.rotation == 0.0 {
            return [px, py];
        }
        let [x, y, w, h] = self.rect;
        let cx = f64::from(x) + f64::from(w) * 0.5;
        let cy = f64::from(y) + f64::from(h) * 0.5;
        let (sin, cos) = f64::from(self.rotation).sin_cos();
        let lx = f64::from(px) - cx;
        let ly = f64::from(py) - cy;
        [
            (cx + lx * cos - ly * sin) as f32,
            (cy + lx * sin + ly * cos) as f32,
        ]
    }
}

/// Parses WOLF 3.x `<CUT/X{x1}-{x2}/Y{y1}-{y2}>` source-crop prefix (`kalwud_372` `sub_972D00`
/// `0x973c7c..0x974127`), returning `(Some([x1, x2 - x1, y1, y2 - y1]), remainder)`.
pub(super) fn parse_cut_prefix(text: &str) -> (Option<[i32; 4]>, &str) {
    let Some(head) = text.get(..6) else {
        return (None, text);
    };
    if !head.eq_ignore_ascii_case("<CUT/X") {
        return (None, text);
    }
    let Some(gt) = text.find('>') else {
        return (None, text);
    };
    let body = &text[6..gt];
    let upper = body.to_ascii_uppercase();
    let Some(slash_y) = upper.find("/Y") else {
        return (None, text);
    };
    let x_part = &body[..slash_y];
    let y_part = &body[slash_y + 2..];
    let parse_span = |part: &str| -> Option<(i32, i32)> {
        let dash = part.get(1..)?.find('-').map(|idx| idx + 1)?;
        let a: i32 = part[..dash].trim().parse().ok()?;
        let b: i32 = part[dash + 1..].trim().parse().ok()?;
        Some((a, b.saturating_sub(a)))
    };
    let Some((x1, cw)) = parse_span(x_part) else {
        return (None, text);
    };
    let Some((y1, ch)) = parse_span(y_part) else {
        return (None, text);
    };
    (Some([x1, cw, y1, ch]), &text[gt + 1..])
}

/// Clamps `<CUT/X{x1}-{x2}/Y{y1}-{y2}>` against `[base_w, base_h]` (`kalwud_372` `0x974377..0x97443b`).
pub(super) fn clamp_cut_rect(cut: [i32; 4], base: [u32; 2]) -> [u32; 4] {
    let bw = base[0].max(1) as i32;
    let bh = base[1].max(1) as i32;
    let cx = cut[0].clamp(0, bw - 1);
    let cy = cut[2].clamp(0, bh - 1);
    let max_w = (bw - cx).max(1);
    let max_h = (bh - cy).max(1);
    let cw = cut[1].clamp(1, max_w);
    let ch = cut[3].clamp(1, max_h);
    [cx as u32, cy as u32, cw as u32, ch as u32]
}

pub(super) fn parse_generated_window_spec(
    trimmed: &str,
    width: i32,
    height: i32,
) -> Result<PictureSource, PictureError> {
    let upper = trimmed.to_ascii_uppercase();
    // Native WOLF 3.72 (`kalwud_372` `0x970f1b..0x97148c`) checks shape prefixes in exact order
    // (`<SQUARE>`, `<LINE>`, `<LINE-n>`, `<CIRCLE>`, `<TRI-*>`, `<GRADX-`, `<GRADY-`) and tests
    // `.contains("FRAME")` on shape forms, ignoring any trailing tags (e.g. Go Down, B-Girl!'s
    // composite `<SQUARE>FRAME<GRADX-000-999>`, #40).
    let has_frame = upper.contains("FRAME");
    if upper.starts_with("<SQUARE>") {
        return Ok(make_shape_source(
            if has_frame {
                ShapeKind::SquareFrame
            } else {
                ShapeKind::Square
            },
            width,
            height,
        ));
    }
    if upper.starts_with("<LINE>") || upper.starts_with("<LINE-") {
        let thickness = if upper.starts_with("<LINE>") {
            1
        } else {
            let after = &upper["<LINE-".len()..];
            let num_part = after.split('>').next().unwrap_or(after).trim();
            num_part.parse::<i32>().unwrap_or(1).clamp(1, 512) as u32
        };
        let dx = width.clamp(-MAX_SHAPE_AXIS, MAX_SHAPE_AXIS);
        let dy = height.clamp(-MAX_SHAPE_AXIS, MAX_SHAPE_AXIS);
        return Ok(PictureSource::Shape {
            kind: ShapeKind::Line,
            width: dx.unsigned_abs().max(thickness).min(MAX_SHAPE_AXIS as u32),
            height: dy.unsigned_abs().max(thickness).min(MAX_SHAPE_AXIS as u32),
            thickness,
            signed_delta: Some([dx, dy]),
        });
    }
    if upper.starts_with("<CIRCLE>") {
        return Ok(make_shape_source(
            if has_frame {
                ShapeKind::CircleFrame
            } else {
                ShapeKind::Circle
            },
            width,
            height,
        ));
    }
    if let Some(after_tri) = upper.strip_prefix("<TRI-") {
        let kind = if after_tri.starts_with("UP>") {
            if has_frame {
                ShapeKind::TriUpFrame
            } else {
                ShapeKind::TriUp
            }
        } else if after_tri.starts_with("DOWN>") {
            if has_frame {
                ShapeKind::TriDownFrame
            } else {
                ShapeKind::TriDown
            }
        } else if after_tri.starts_with("LEFT>") {
            if has_frame {
                ShapeKind::TriLeftFrame
            } else {
                ShapeKind::TriLeft
            }
        } else if after_tri.starts_with("RIGHT>") {
            if has_frame {
                ShapeKind::TriRightFrame
            } else {
                ShapeKind::TriRight
            }
        } else if has_frame {
            ShapeKind::SquareFrame
        } else {
            ShapeKind::Square
        };
        return Ok(make_shape_source(kind, width, height));
    }
    if upper.starts_with("<GRADX-") || upper.starts_with("<GRADY-") {
        let spec = GradientSpec::parse(&upper, width, height).map_err(PictureError::InvalidArgs)?;
        return Ok(PictureSource::Gradient(spec));
    }
    Ok(make_shape_source(
        if has_frame {
            ShapeKind::SquareFrame
        } else {
            ShapeKind::Square
        },
        width,
        height,
    ))
}

fn make_shape_source(kind: ShapeKind, width: i32, height: i32) -> PictureSource {
    PictureSource::Shape {
        kind,
        width: width.clamp(1, MAX_SHAPE_AXIS) as u32,
        height: height.clamp(1, MAX_SHAPE_AXIS) as u32,
        thickness: 1,
        signed_delta: None,
    }
}

pub(super) fn emit_shape_quads(kind: ShapeKind, style: &ShapeDrawStyle, out: &mut Vec<DrawQuad>) {
    let [x, y, w, h] = style.rect;
    match kind {
        ShapeKind::Square | ShapeKind::Line => {
            style.push_quad(
                QuadGeometry::Rect {
                    x,
                    y,
                    width: w,
                    height: h,
                },
                style.rotation,
                out,
            );
        }
        ShapeKind::SquareFrame => emit_square_frame_quads(style, out),
        ShapeKind::TriUp => {
            let tc = style.rotate_point(x + w * 0.5, y);
            let br = style.rotate_point(x + w, y + h);
            let bl = style.rotate_point(x, y + h);
            style.push_quad(QuadGeometry::FreeCorners([tc, tc, br, bl]), 0.0, out);
        }
        ShapeKind::TriDown => {
            let tl = style.rotate_point(x, y);
            let tr = style.rotate_point(x + w, y);
            let bc = style.rotate_point(x + w * 0.5, y + h);
            style.push_quad(QuadGeometry::FreeCorners([tl, tr, bc, bc]), 0.0, out);
        }
        ShapeKind::TriLeft => {
            let ml = style.rotate_point(x, y + h * 0.5);
            let tr = style.rotate_point(x + w, y);
            let br = style.rotate_point(x + w, y + h);
            style.push_quad(QuadGeometry::FreeCorners([ml, tr, br, ml]), 0.0, out);
        }
        ShapeKind::TriRight => {
            let tl = style.rotate_point(x, y);
            let mr = style.rotate_point(x + w, y + h * 0.5);
            let bl = style.rotate_point(x, y + h);
            style.push_quad(QuadGeometry::FreeCorners([tl, mr, mr, bl]), 0.0, out);
        }
        ShapeKind::Circle => emit_circle_quads(style, out),
        ShapeKind::CircleFrame => emit_circle_frame_quads(style, out),
        ShapeKind::TriUpFrame
        | ShapeKind::TriDownFrame
        | ShapeKind::TriLeftFrame
        | ShapeKind::TriRightFrame => emit_triangle_frame_quads(kind, style, out),
    }
}

fn emit_square_frame_quads(style: &ShapeDrawStyle, out: &mut Vec<DrawQuad>) {
    // Hollow 1px-border frame (4 edge quads) matching `<SQUARE><FRAME>`.
    let [x, y, w, h] = style.rect;
    let t = 1.0_f32.min(w.abs() * 0.5).min(h.abs() * 0.5).max(1.0);
    let edges = [
        [x, y, w, t],
        [x, y + h - t, w, t],
        [x, y + t, t, (h - 2.0 * t).max(0.0)],
        [x + w - t, y + t, t, (h - 2.0 * t).max(0.0)],
    ];
    for [ex, ey, ew, eh] in edges {
        if ew.abs() > 0.0 && eh.abs() > 0.0 {
            let corners = [
                style.rotate_point(ex, ey),
                style.rotate_point(ex + ew, ey),
                style.rotate_point(ex + ew, ey + eh),
                style.rotate_point(ex, ey + eh),
            ];
            style.push_quad(QuadGeometry::FreeCorners(corners), 0.0, out);
        }
    }
}

fn emit_circle_quads(style: &ShapeDrawStyle, out: &mut Vec<DrawQuad>) {
    // 16-segment triangle fan around ellipse center using degenerate FreeCorners quads.
    const SEGMENTS: usize = 16;
    let [x, y, w, h] = style.rect;
    let cx = f64::from(x) + f64::from(w) * 0.5;
    let cy = f64::from(y) + f64::from(h) * 0.5;
    let rx = f64::from(w) * 0.5;
    let ry = f64::from(h) * 0.5;
    let center = [cx as f32, cy as f32];
    for i in 0..SEGMENTS {
        let a0 = 2.0 * WOLF_PI * (i as f64) / (SEGMENTS as f64);
        let a1 = 2.0 * WOLF_PI * ((i + 1) as f64) / (SEGMENTS as f64);
        let p0 = style.rotate_point((cx + rx * a0.cos()) as f32, (cy + ry * a0.sin()) as f32);
        let p1 = style.rotate_point((cx + rx * a1.cos()) as f32, (cy + ry * a1.sin()) as f32);
        style.push_quad(
            QuadGeometry::FreeCorners([center, p0, p1, center]),
            0.0,
            out,
        );
    }
}

fn emit_circle_frame_quads(style: &ShapeDrawStyle, out: &mut Vec<DrawQuad>) {
    // Crisp hollow 1px-stroke elliptical ring (32 watertight non-overlapping segments).
    const SEGMENTS: usize = 32;
    const STROKE: f64 = 1.0;
    let [x, y, w, h] = style.rect;
    let cx = f64::from(x) + f64::from(w) * 0.5;
    let cy = f64::from(y) + f64::from(h) * 0.5;
    let rx = f64::from(w).abs() * 0.5;
    let ry = f64::from(h).abs() * 0.5;
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let irx = (rx - STROKE).max(0.0);
    let iry = (ry - STROKE).max(0.0);
    for i in 0..SEGMENTS {
        let a0 = 2.0 * WOLF_PI * (i as f64) / (SEGMENTS as f64);
        let a1 = 2.0 * WOLF_PI * ((i + 1) as f64) / (SEGMENTS as f64);
        let (s0, c0) = a0.sin_cos();
        let (s1, c1) = a1.sin_cos();
        let o0 = style.rotate_point((cx + rx * c0) as f32, (cy + ry * s0) as f32);
        let o1 = style.rotate_point((cx + rx * c1) as f32, (cy + ry * s1) as f32);
        let i1 = style.rotate_point((cx + irx * c1) as f32, (cy + iry * s1) as f32);
        let i0 = style.rotate_point((cx + irx * c0) as f32, (cy + iry * s0) as f32);
        style.push_quad(QuadGeometry::FreeCorners([o0, o1, i1, i0]), 0.0, out);
    }
}

fn emit_triangle_frame_quads(kind: ShapeKind, style: &ShapeDrawStyle, out: &mut Vec<DrawQuad>) {
    // Hollow 1px-stroke triangle outline (3 mitered non-overlapping edge quads).
    const STROKE: f64 = 1.0;
    let [x, y, w, h] = style.rect;
    let x0 = f64::from(x);
    let y0 = f64::from(y);
    let wf = f64::from(w);
    let hf = f64::from(h);
    let outer: [[f64; 2]; 3] = match kind {
        ShapeKind::TriUpFrame => [[x0 + wf * 0.5, y0], [x0 + wf, y0 + hf], [x0, y0 + hf]],
        ShapeKind::TriDownFrame => [[x0, y0], [x0 + wf, y0], [x0 + wf * 0.5, y0 + hf]],
        ShapeKind::TriLeftFrame => [[x0, y0 + hf * 0.5], [x0 + wf, y0], [x0 + wf, y0 + hf]],
        ShapeKind::TriRightFrame => [[x0, y0], [x0 + wf, y0 + hf * 0.5], [x0, y0 + hf]],
        _ => return,
    };
    let dist = |p: [f64; 2], q: [f64; 2]| (q[0] - p[0]).hypot(q[1] - p[1]);
    let a = dist(outer[1], outer[2]);
    let b = dist(outer[2], outer[0]);
    let c = dist(outer[0], outer[1]);
    let perimeter = a + b + c;
    if perimeter <= f64::EPSILON {
        return;
    }
    let double_area = ((outer[1][0] - outer[0][0]) * (outer[2][1] - outer[0][1])
        - (outer[1][1] - outer[0][1]) * (outer[2][0] - outer[0][0]))
        .abs();
    let inradius = double_area / perimeter;
    let incenter = [
        (a * outer[0][0] + b * outer[1][0] + c * outer[2][0]) / perimeter,
        (a * outer[0][1] + b * outer[1][1] + c * outer[2][1]) / perimeter,
    ];
    let inset_scale = if inradius > STROKE {
        (inradius - STROKE) / inradius
    } else {
        0.0
    };
    let inner: [[f64; 2]; 3] = std::array::from_fn(|idx| {
        [
            incenter[0] + (outer[idx][0] - incenter[0]) * inset_scale,
            incenter[1] + (outer[idx][1] - incenter[1]) * inset_scale,
        ]
    });
    for idx in 0..3 {
        let next = (idx + 1) % 3;
        let o0 = style.rotate_point(outer[idx][0] as f32, outer[idx][1] as f32);
        let o1 = style.rotate_point(outer[next][0] as f32, outer[next][1] as f32);
        let i1 = style.rotate_point(inner[next][0] as f32, inner[next][1] as f32);
        let i0 = style.rotate_point(inner[idx][0] as f32, inner[idx][1] as f32);
        style.push_quad(QuadGeometry::FreeCorners([o0, o1, i1, i0]), 0.0, out);
    }
}
