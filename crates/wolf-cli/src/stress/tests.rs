use super::*;
use wolf_core::render_scene::{BlendMode, DrawQuad, TransitionKind, TransitionState, UvRect};

fn empty_scene(with_transition: bool) -> RenderScene {
    let mut s = RenderScene::new(640, 480);
    if with_transition {
        s.transition = Some(TransitionState::from_timers(
            TransitionKind::Fade,
            TextureRef::ScreenCapture { capture_id: 1 },
            30,
            30,
            false,
        ));
    }
    s
}

fn make_pic_quad(layer: RenderLayer, tex: TextureRef) -> DrawQuad {
    DrawQuad {
        layer,
        texture: tex,
        uv: UvRect::FULL,
        geometry: QuadGeometry::Rect {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 64.0,
        },
        rotation: 0.0,
        opacity: 255,
        rgb_tint: [0, 0, 0],
        blend: BlendMode::Normal,
        masked: false,
    }
}

#[test]
fn detects_161_130_162_unmasked_new_map_flash() {
    let vfs = WolfVfs::new();
    let mut tracker = StressTracker::default();
    // t=0: map 1 rendered normally
    tracker.check_pictures_and_assets(0, &empty_scene(false), Some(1), false, &vfs);
    // t=1: map transfer 1 -> 2 lands unmasked (transition=None)
    tracker.check_pictures_and_assets(1, &empty_scene(false), Some(2), false, &vfs);
    assert_eq!(tracker.report.map_transfers_observed, 1);
    assert!(tracker.report.unmasked_map_flashes.is_empty());
    // t=2: 162 transition turns ON 1 tick later -> confirms t=1 leaked 1 unmasked frame!
    tracker.check_pictures_and_assets(2, &empty_scene(true), Some(2), true, &vfs);
    assert_eq!(tracker.report.unmasked_map_flashes.len(), 1);
    assert_eq!(tracker.report.unmasked_map_flashes[0].tick, 1);
}

#[test]
fn detects_one_frame_picture_flicker_and_missing_vfs_texture() {
    let mut vfs = WolfVfs::new();
    vfs.mount_loose_bytes(
        "Picture/ok.png",
        vec![1, 2, 3],
        "test",
        wolf_vfs::MountPriority::Loose,
    )
    .unwrap();
    let mut tracker = StressTracker::default();

    let s0 = empty_scene(false);
    let mut s1 = empty_scene(false);
    s1.quads.push(make_pic_quad(
        RenderLayer::MapPicture(42),
        TextureRef::ImagePath("Picture/ok.png".to_owned()),
    ));
    s1.quads.push(make_pic_quad(
        RenderLayer::UiPicture(99),
        TextureRef::ImagePath("Picture/missing.png".to_owned()),
    ));
    let s2 = empty_scene(false);

    tracker.check_pictures_and_assets(0, &s0, Some(0), false, &vfs);
    tracker.check_pictures_and_assets(1, &s1, Some(0), false, &vfs);
    tracker.check_pictures_and_assets(2, &s2, Some(0), false, &vfs);

    assert_eq!(tracker.report.picture_flickers.len(), 2);
    assert_eq!(tracker.report.missing_asset_violations.len(), 1);
    assert!(
        tracker.report.missing_asset_violations[0]
            .detail
            .contains("missing.png")
    );
}

#[test]
fn footprints_overlap_respects_half_height_flag() {
    assert!(footprints_overlap([4, 4], false, [4, 4], false));
    assert!(footprints_overlap([4, 4], false, [5, 4], false));
    assert!(!footprints_overlap([4, 4], false, [6, 4], false));
    assert!(footprints_overlap([4, 4], true, [4, 3], false));
    assert!(!footprints_overlap([4, 4], false, [4, 3], false));
}
