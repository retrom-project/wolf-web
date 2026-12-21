//! GPU 2D compositor (`wgpu`) and deterministic headless software reference rasterizer
//! consuming `wolf-core` [`wolf_core::render_scene::RenderScene`] draw lists.

#![forbid(unsafe_code)]

use thiserror::Error;
use wolf_core::render_scene::{DrawQuad, QuadGeometry, SceneZoom};

pub mod filter;
pub mod software;
#[cfg(feature = "wgpu-backend")]
pub mod wgpu_backend;

/// Errors returned by `wolf-render` backends.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RenderError {
    #[error("missing texture in renderer store: {0}")]
    MissingTexture(String),
    #[error("invalid texture or viewport dimensions: {0}")]
    InvalidDimensions(String),
}

/// Applies map-layer `scene_zoom` (`290` `0x02`) and `screen_shake` directly to a [`QuadGeometry`]
/// in viewport space without cloning `DrawQuad` / `TextureRef::ImagePath`.
///
/// Returns `None` when `scale_percent <= 0.0` (native WOLF `0%` map zoom draws zero pixels).
pub(crate) fn transform_map_geometry(
    geometry: QuadGeometry,
    zoom: Option<SceneZoom>,
    shake: [f32; 2],
) -> Option<QuadGeometry> {
    let factor = zoom.map_or(1.0_f32, |z| z.scale_percent / 100.0);
    if factor <= 0.0 {
        return None;
    }
    let [cx, cy] = zoom.map_or([0.0_f32, 0.0], |z| z.center);
    let [sx, sy] = shake;
    if (factor - 1.0).abs() < 1e-6 && sx == 0.0 && sy == 0.0 {
        return Some(geometry);
    }
    Some(match geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => {
            let x0 = cx + (x - cx) * factor + sx;
            let y0 = cy + (y - cy) * factor + sy;
            let x1 = cx + (x + width - cx) * factor + sx;
            let y1 = cy + (y + height - cy) * factor + sy;
            QuadGeometry::Rect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            }
        }
        QuadGeometry::FreeCorners(corners) => QuadGeometry::FreeCorners(
            corners.map(|[px, py]| [cx + (px - cx) * factor + sx, cy + (py - cy) * factor + sy]),
        ),
    })
}

/// Computes the logical-space clipping rectangle `[x0, y0, x1, y1]` for map-pass quads under
/// `op=290` `scene_zoom` (`0x02`) and `screen_shake` (`#106`).
///
/// Native WOLF / Browser Woditor renders the map to a viewport-sized buffer `[0..vw, 0..vh]`
/// and scales that buffer around `zoom.center`, leaving black letterbox borders outside the
/// transformed `[0..vw, 0..vh]` rectangle whenever `scale_percent < 100.0` (or when an off-center
/// zoom pulls an edge inside the viewport). Returns `None` when the transformed map covers the
/// full viewport without clipping.
pub(crate) fn map_zoom_clip_rect(
    viewport: [u32; 2],
    zoom: Option<SceneZoom>,
    shake: [f32; 2],
) -> Option<[f32; 4]> {
    let z = zoom?;
    let factor = z.scale_percent / 100.0;
    if factor <= 0.0 {
        return Some([0.0, 0.0, 0.0, 0.0]);
    }
    let vw = viewport[0] as f32;
    let vh = viewport[1] as f32;
    let [cx, cy] = z.center;
    let [sx, sy] = shake;
    let x0 = cx + (0.0 - cx) * factor + sx;
    let y0 = cy + (0.0 - cy) * factor + sy;
    let x1 = cx + (vw - cx) * factor + sx;
    let y1 = cy + (vh - cy) * factor + sy;
    if x0 <= 0.0 && y0 <= 0.0 && x1 >= vw && y1 >= vh {
        return None;
    }
    Some([x0, y0, x1, y1])
}

/// Applies map-layer `scene_zoom` (`290` `0x02`) and `screen_shake` directly to a map-pass
/// [`DrawQuad`] in viewport space, using shared-endpoint coordinates (`x0`, `x1 - x0`) so
/// adjacent zoomed tiles share bit-exact edges without seams or 16:9 offscreen clipping.
///
/// Returns `None` when `scale_percent <= 0.0` (native WOLF `0%` map zoom draws zero pixels).
pub(crate) fn transform_map_quad(
    quad: &DrawQuad,
    zoom: Option<SceneZoom>,
    shake: [f32; 2],
) -> Option<DrawQuad> {
    let geometry = transform_map_geometry(quad.geometry, zoom, shake)?;
    let mut out = quad.clone();
    out.geometry = geometry;
    Some(out)
}
