use super::*;
use crate::host::FixedTextMetrics;

fn assert_all_within_viewport(scene: &RenderScene, viewport: [u32; 2]) {
    let vw = viewport[0] as f32;
    let vh = viewport[1] as f32;
    for q in &scene.quads {
        if let QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } = q.geometry
        {
            assert!(
                x >= -0.01 && y >= -0.01 && x + width <= vw + 0.01 && y + height <= vh + 0.01,
                "quad {:?} rect [{x}, {y}, {}x{}] exceeds viewport {viewport:?}",
                q.layer,
                width,
                height
            );
        }
    }
    for ov in &scene.text_overlays {
        let [x, y, w, h] = ov.rect;
        assert!(
            x >= -0.01 && y >= -0.01 && x + w <= vw + 0.01 && y + h <= vh + 0.01,
            "overlay {} rect {:?} exceeds viewport {viewport:?}",
            ov.picture_id,
            ov.rect
        );
    }
}

mod suite_01;
mod suite_02;
