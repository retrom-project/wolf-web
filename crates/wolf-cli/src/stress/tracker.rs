use std::collections::{BTreeMap, BTreeSet};

use wolf_core::render_scene::{QuadGeometry, RenderLayer, RenderScene, TextureRef};
use wolf_core::scene::{ActorState, MapScene};
use wolf_vfs::WolfVfs;

use crate::boot::{
    InvariantViolation, find_missing_inline_icon_paths, find_no_file_text_leak,
    find_overlapping_text_collisions, find_raw_control_code_leak,
};

use super::StressInvariantReport;

const MAX_VIOLATIONS_PER_KIND: usize = 32;

#[derive(Debug, Clone)]
pub(super) struct PlayerTickSnap {
    pub(super) map_id: u32,
    pub(super) position: [i32; 2],
    pub(super) direction: i16,
    pub(super) frame: i16,
    pub(super) through: bool,
    pub(super) has_step: bool,
    pub(super) has_jump: bool,
    pub(super) has_route: bool,
    pub(super) sim_buttons: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PicKey {
    bucket: u8,
    pic_id: i32,
}

#[derive(Debug, Default)]
pub(super) struct StressTracker {
    pub(super) report: StressInvariantReport,
    pub(super) seen: BTreeSet<String>,
    prev_map_id: Option<u32>,
    /// Tracks a recent unmasked cross-map transfer `(tick, prev_map, new_map)` so if a `162`
    /// transition starts 1..=2 ticks later, we catch the exact `161 -> 130 -> 162` 1-frame
    /// unmasked new-map flash!
    recent_unmasked_transfer: Option<(u64, u32, u32)>,
    prev_pics_t2: BTreeMap<PicKey, String>,
    prev_pics_t1: BTreeMap<PicKey, String>,
    prev_map_t2: Option<u32>,
    prev_map_t1: Option<u32>,
}

impl StressTracker {
    pub(super) fn record(
        seen: &mut BTreeSet<String>,
        list: &mut Vec<InvariantViolation>,
        key: String,
        tick: u64,
        detail: String,
    ) {
        if seen.insert(key) && list.len() < MAX_VIOLATIONS_PER_KIND {
            list.push(InvariantViolation { tick, detail });
        }
    }

    pub(super) fn check_depth_and_collision(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        scene: &MapScene,
        prev_snap: Option<&PlayerTickSnap>,
    ) {
        self.check_map_layer_order(tick, render_scene, scene.map_id);
        self.check_actor_depth_buckets(tick, render_scene, scene);
        self.check_solid_collision(tick, scene, prev_snap);
    }

    fn check_map_layer_order(&mut self, tick: u64, render_scene: &RenderScene, map_id: u32) {
        let mut last_map_layer: Option<RenderLayer> = None;
        for q in &render_scene.quads {
            if !q.layer.is_map_pass() {
                continue;
            }
            if let Some(prev) = last_map_layer
                && q.layer < prev
            {
                Self::record(
                    &mut self.seen,
                    &mut self.report.depth_order_violations,
                    format!("layer_order:{map_id}:{prev:?}:{:?}", q.layer),
                    tick,
                    format!(
                        "map={map_id} non-monotonic map RenderLayer: {prev:?} followed by {:?}",
                        q.layer
                    ),
                );
            }
            last_map_layer = Some(q.layer);
        }
    }

    fn check_actor_depth_buckets(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        scene: &MapScene,
    ) {
        // Verify live actor bucket placement via MapScene actors vs emitted RenderScene layers:
        // `through && !above_player` events sharing exact graphic & position with a normal Player
        // appear in MapActorBelow, and `above_player` events appear in MapActorAbove.
        let p = &scene.player;
        let p_visible = !p.erased && p.opacity > 0 && (p.tile_id >= 0 || !p.graphic.is_empty());
        if !p_visible || p.through || p.above_player {
            return;
        }

        let p_idx = find_actor_quad_index(render_scene, p, scene, |l| {
            matches!(l, RenderLayer::MapInterleaved { .. })
        });
        for (&ev_id, rt) in &scene.events {
            let a = &rt.actor;
            if a.erased || a.active_page.is_none() || a.opacity == 0 {
                continue;
            }
            if a.tile_id < 0 && a.graphic.is_empty() {
                continue;
            }
            if a.through && !a.above_player && a.position == p.position {
                let ev_below = find_actor_quad_index(render_scene, a, scene, |l| {
                    matches!(l, RenderLayer::MapActorBelow { .. })
                });
                if let (Some(pi), Some(ei)) = (p_idx, ev_below) {
                    if ei >= pi {
                        Self::record(
                            &mut self.seen,
                            &mut self.report.depth_order_violations,
                            format!("below_after_player:{}:{ev_id}", scene.map_id),
                            tick,
                            format!(
                                "map={} through-event Ev#{ev_id} at {:?} quad_idx={ei} >= player quad_idx={pi}",
                                scene.map_id, a.position
                            ),
                        );
                    }
                } else if ev_below.is_none()
                    && find_actor_quad_index(render_scene, a, scene, |l| {
                        matches!(
                            l,
                            RenderLayer::MapInterleaved { .. } | RenderLayer::MapActorAbove { .. }
                        )
                    })
                    .is_some()
                {
                    Self::record(
                        &mut self.seen,
                        &mut self.report.depth_order_violations,
                        format!("through_not_below:{}:{ev_id}", scene.map_id),
                        tick,
                        format!(
                            "map={} through-event Ev#{ev_id} at {:?} rendered outside MapActorBelow",
                            scene.map_id, a.position
                        ),
                    );
                }
            } else if a.above_player
                && let Some(pi) = p_idx
                && let Some(ei) = find_actor_quad_index(render_scene, a, scene, |l| {
                    matches!(l, RenderLayer::MapActorAbove { .. })
                })
                && ei <= pi
            {
                Self::record(
                    &mut self.seen,
                    &mut self.report.depth_order_violations,
                    format!("above_before_player:{}:{ev_id}", scene.map_id),
                    tick,
                    format!(
                        "map={} above_player Ev#{ev_id} quad_idx={ei} <= player quad_idx={pi}",
                        scene.map_id
                    ),
                );
            }
        }
        // Followers must inherit Bucket 1 (MapInterleaved), NOT MapActorBelow
        for (&fid, follower) in &scene.party_followers {
            if follower.erased
                || follower.opacity == 0
                || (follower.tile_id < 0 && follower.graphic.is_empty())
            {
                continue;
            }
            if !follower.above_player
                && find_actor_quad_index(render_scene, follower, scene, |l| {
                    matches!(l, RenderLayer::MapActorBelow { .. })
                })
                .is_some()
            {
                Self::record(
                    &mut self.seen,
                    &mut self.report.depth_order_violations,
                    format!("follower_in_below:{}:{fid}", scene.map_id),
                    tick,
                    format!(
                        "map={} follower {fid} wrongly placed in MapActorBelow while player is normal",
                        scene.map_id
                    ),
                );
            }
        }
    }

    fn check_solid_collision(
        &mut self,
        tick: u64,
        scene: &MapScene,
        prev_snap: Option<&PlayerTickSnap>,
    ) {
        let p = &scene.player;
        let Some(prev) = prev_snap else {
            return;
        };
        if prev.map_id != scene.map_id
            || !p.moved_this_tick
            || p.through
            || p.above_player
            || prev.through
            || p.jump.is_some()
        {
            return;
        }
        if !scene.passable_direction(
            p.position[0],
            p.position[1],
            p.half_height,
            0,
            p.step_width(),
        ) {
            Self::record(
                &mut self.seen,
                &mut self.report.solid_collision_violations,
                format!("impassable_tile:{}:{:?}", scene.map_id, p.position),
                tick,
                format!(
                    "map={} non-through player stepped onto impassable tile {:?}",
                    scene.map_id, p.position
                ),
            );
        }
        for (&ev_id, rt) in &scene.events {
            let a = &rt.actor;
            if a.erased
                || a.active_page.is_none()
                || a.through
                || a.above_player
                || (a.tile_id < 0 && a.graphic.is_empty())
            {
                continue;
            }
            if footprints_overlap(p.position, p.half_height, a.position, a.half_height) {
                Self::record(
                    &mut self.seen,
                    &mut self.report.solid_collision_violations,
                    format!(
                        "solid_event_overlap:{}:{ev_id}:{:?}",
                        scene.map_id, p.position
                    ),
                    tick,
                    format!(
                        "map={} non-through player at {:?} overlaps solid Ev#{ev_id} at {:?}",
                        scene.map_id, p.position, a.position
                    ),
                );
            }
        }
    }

    pub(super) fn check_pictures_and_assets(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        cur_map_id: Option<u32>,
        trans_blocks: bool,
        vfs: &WolfVfs,
    ) {
        self.check_unmasked_map_transfer(tick, render_scene, cur_map_id, trans_blocks);
        let cur_pics =
            self.collect_quad_pictures_and_check_assets(tick, render_scene, cur_map_id, vfs);
        self.check_text_overlay_invariants(tick, render_scene, vfs);
        self.check_one_frame_picture_flickers(tick, cur_map_id, &cur_pics);

        self.prev_map_t2 = self.prev_map_t1;
        self.prev_map_t1 = cur_map_id;
        self.prev_pics_t2 = std::mem::take(&mut self.prev_pics_t1);
        self.prev_pics_t1 = cur_pics;
        self.prev_map_id = cur_map_id;
    }

    fn check_unmasked_map_transfer(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        cur_map_id: Option<u32>,
        trans_blocks: bool,
    ) {
        if let Some((xfer_tick, prev_m, new_m)) = self.recent_unmasked_transfer {
            if tick.saturating_sub(xfer_tick) <= 2 && render_scene.transition.is_some() {
                Self::record(
                    &mut self.seen,
                    &mut self.report.unmasked_map_flashes,
                    format!("unmasked_161_130_162:{prev_m}->{new_m}"),
                    xfer_tick,
                    format!(
                        "map transfer {prev_m}->{new_m} at t={xfer_tick} rendered unmasked frame before 162 transition activated at t={tick}"
                    ),
                );
                self.recent_unmasked_transfer = None;
            } else if tick.saturating_sub(xfer_tick) > 2 {
                self.recent_unmasked_transfer = None;
            }
        }
        if let Some(prev_m) = self.prev_map_id
            && let Some(cur_m) = cur_map_id
            && prev_m != cur_m
        {
            self.report.map_transfers_observed += 1;
            if render_scene.transition.is_none() {
                if trans_blocks {
                    Self::record(
                        &mut self.seen,
                        &mut self.report.unmasked_map_flashes,
                        format!("unmasked_flash:{prev_m}->{cur_m}"),
                        tick,
                        format!(
                            "map transfer {prev_m}->{cur_m} rendered unmasked frame (transition_blocks_player_control=true but render_scene.transition=None)"
                        ),
                    );
                } else {
                    self.recent_unmasked_transfer = Some((tick, prev_m, cur_m));
                }
            } else {
                self.recent_unmasked_transfer = None;
            }
        }
    }

    fn collect_quad_pictures_and_check_assets(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        cur_map_id: Option<u32>,
        vfs: &WolfVfs,
    ) -> BTreeMap<PicKey, String> {
        let mut cur_pics: BTreeMap<PicKey, String> = BTreeMap::new();
        for q in &render_scene.quads {
            if let TextureRef::ImagePath(ref path) = q.texture
                && !path.is_empty()
                && !vfs.exists(path)
            {
                Self::record(
                    &mut self.seen,
                    &mut self.report.missing_asset_violations,
                    format!("missing_tex:{path}"),
                    tick,
                    format!("map={cur_map_id:?} quad references missing VFS texture {path:?}"),
                );
            }
            if let QuadGeometry::Rect { width, height, .. } = q.geometry
                && (width == 0.0 || height == 0.0)
                && matches!(
                    q.layer,
                    RenderLayer::BackgroundPicture(_)
                        | RenderLayer::MapFloorPicture(_)
                        | RenderLayer::MapAttachedPicture(_)
                        | RenderLayer::MapPicture(_)
                        | RenderLayer::UiPicture(_)
                )
            {
                Self::record(
                    &mut self.seen,
                    &mut self.report.missing_asset_violations,
                    format!("zero_quad:{:?}", q.layer),
                    tick,
                    format!(
                        "map={cur_map_id:?} degenerate picture quad {:?} size=({width},{height})",
                        q.layer
                    ),
                );
            }
            let pic_key = match q.layer {
                RenderLayer::BackgroundPicture(id) => Some(PicKey {
                    bucket: 0,
                    pic_id: id,
                }),
                RenderLayer::MapPicture(id) => Some(PicKey {
                    bucket: 1,
                    pic_id: id,
                }),
                RenderLayer::UiPicture(id) => Some(PicKey {
                    bucket: 2,
                    pic_id: id,
                }),
                RenderLayer::MapFloorPicture(id) => Some(PicKey {
                    bucket: 3,
                    pic_id: id,
                }),
                RenderLayer::MapAttachedPicture(id) => Some(PicKey {
                    bucket: 4,
                    pic_id: id,
                }),
                _ => None,
            };
            if let Some(pk) = pic_key {
                let desc = match &q.texture {
                    TextureRef::ImagePath(p) => format!("img:{p}"),
                    TextureRef::DynamicText { picture_id, .. } => format!("txt:{picture_id}"),
                    TextureRef::SolidWhite => "solid_white".to_owned(),
                    TextureRef::ScreenCapture { capture_id } => format!("cap:{capture_id}"),
                    TextureRef::MapCapture { capture_id } => format!("mapcap:{capture_id}"),
                    TextureRef::DynamicRgba { image_id } => format!("rgba:{image_id}"),
                    TextureRef::Gradient(_) => "grad".to_owned(),
                    TextureRef::Video { picture_id, .. } => format!("vid:{picture_id}"),
                };
                cur_pics.entry(pk).or_insert(desc);
            }
        }
        cur_pics
    }

    fn check_text_overlay_invariants(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        vfs: &WolfVfs,
    ) {
        for overlay in &render_scene.text_overlays {
            if let Some(tok) = find_raw_control_code_leak(&overlay.text) {
                Self::record(
                    &mut self.seen,
                    &mut self.report.raw_control_code_leaks,
                    format!("raw_code:{}:{tok}", overlay.picture_id),
                    tick,
                    format!("pic={} leaked raw control code {tok}", overlay.picture_id),
                );
            }
            if let Some(tok) = find_no_file_text_leak(&overlay.text) {
                Self::record(
                    &mut self.seen,
                    &mut self.report.no_file_text_leaks,
                    format!("no_file:{}:{tok}", overlay.picture_id),
                    tick,
                    format!("pic={} leaked {tok}", overlay.picture_id),
                );
            }
        }
        for (pic_id, path) in find_missing_inline_icon_paths(render_scene, vfs) {
            Self::record(
                &mut self.seen,
                &mut self.report.missing_inline_icons,
                format!("miss_icon:{pic_id}:{path}"),
                tick,
                format!("pic={pic_id} inline icon missing in VFS: {path:?}"),
            );
        }
        for detail in find_overlapping_text_collisions(render_scene) {
            Self::record(
                &mut self.seen,
                &mut self.report.overlapping_text_collisions,
                format!("text_overlap:{detail}"),
                tick,
                detail,
            );
        }
    }

    fn check_one_frame_picture_flickers(
        &mut self,
        tick: u64,
        cur_map_id: Option<u32>,
        cur_pics: &BTreeMap<PicKey, String>,
    ) {
        if self.prev_map_t2.is_some()
            && self.prev_map_t2 == self.prev_map_t1
            && self.prev_map_t1 == cur_map_id
        {
            for (pk, desc) in &self.prev_pics_t1 {
                if !self.prev_pics_t2.contains_key(pk) && !cur_pics.contains_key(pk) {
                    Self::record(
                        &mut self.seen,
                        &mut self.report.picture_flickers,
                        format!("1f_pic:{cur_map_id:?}:{}:{}:{desc}", pk.bucket, pk.pic_id),
                        tick.saturating_sub(1),
                        format!(
                            "map={cur_map_id:?} pic={} (bucket={}) flashed for 1 tick ({desc})",
                            pk.pic_id, pk.bucket
                        ),
                    );
                }
            }
        }
    }
}

pub(super) fn footprints_overlap(
    a_pos: [i32; 2],
    a_half_h: bool,
    b_pos: [i32; 2],
    b_half_h: bool,
) -> bool {
    let dx = (a_pos[0] - b_pos[0]).abs();
    if dx >= 2 {
        return false;
    }
    let a_top = a_pos[1] - i32::from(a_half_h);
    let a_bot = a_pos[1];
    let b_top = b_pos[1] - i32::from(b_half_h);
    let b_bot = b_pos[1];
    a_top <= b_bot && b_top <= a_bot
}

fn find_actor_quad_index(
    render_scene: &RenderScene,
    actor: &ActorState,
    scene: &MapScene,
    layer_pred: impl Fn(RenderLayer) -> bool,
) -> Option<usize> {
    let expected_tex = if actor.tile_id >= 0 {
        scene
            .tileset
            .images
            .first()
            .map_or("", wolf_data::WolfString::as_str)
    } else {
        actor.graphic.as_str()
    };
    let tile = scene.tile_px as i32;
    let ax = actor.render_quarters[0] / 4 + tile / 2 - scene.camera.position[0];
    let ay = actor.render_quarters[1] / 4 + tile - scene.camera.position[1];

    for (idx, q) in render_scene.quads.iter().enumerate() {
        if !layer_pred(q.layer) {
            continue;
        }
        let TextureRef::ImagePath(ref path) = q.texture else {
            continue;
        };
        if !path.eq_ignore_ascii_case(expected_tex) {
            continue;
        }
        if let QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } = q.geometry
        {
            let cx = x + width * 0.5;
            let bot = y + height;
            if (cx - ax as f32).abs() <= 2.5 && (bot - ay as f32).abs() <= 2.5 {
                return Some(idx);
            }
        }
    }
    None
}
