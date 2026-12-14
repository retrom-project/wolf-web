use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use wolf_core::engine::{CHOICE_OVERLAY_PICTURE_ID_BASE, MESSAGE_OVERLAY_PICTURE_ID};
use wolf_core::render_scene::{DrawQuad, DynamicTextRunKind, RenderLayer, RenderScene, TextureRef};
use wolf_core::scene::MapScene;
use wolf_vfs::WolfVfs;

use super::text_invariants::{
    find_missing_inline_icon_paths, find_no_file_text_leak, find_overlapping_text_collisions,
    find_raw_control_code_leak, is_progress_save_path,
};

const MAX_INVARIANT_VIOLATIONS_PER_KIND: usize = 32;

/// Single runtime invariant violation captured during headless execution (Audit #2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantViolation {
    pub tick: u64,
    pub detail: String,
}

/// Automated runtime invariant verification summary for one headless boot run (Audit #2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantReport {
    /// `true` when executed with an empty input script (passive 0-input boot).
    pub passive_boot: bool,
    /// Non-settings gameplay-progress save files written during a 0-input passive boot.
    #[serde(default)]
    pub passive_boot_progress_saves: Vec<String>,
    /// Unparsed leading `@\d+` or raw WOLF backslash control tags observed in visible text runs.
    #[serde(default)]
    pub raw_control_code_leaks: Vec<InvariantViolation>,
    /// Non-looping camera positions observed outside clamped viewport bounds.
    #[serde(default)]
    pub camera_bounds_violations: Vec<InvariantViolation>,
    /// Stationary non-`step_anim` map events whose graphic/frame toggled unexpectedly across frames.
    #[serde(default)]
    pub stationary_npc_flickers: Vec<InvariantViolation>,
    /// Built-in `101`/`102` overlay quads or text overlays emitted completely off-screen.
    #[serde(default)]
    pub offscreen_builtin_ui_leaks: Vec<InvariantViolation>,
    /// `true` when `--enter-gameplay` auto-advance verification mode was enabled (Rule 3).
    #[serde(default)]
    pub enter_gameplay_mode: bool,
    /// `true` when the engine transitioned off its initial map during `--enter-gameplay`.
    #[serde(default)]
    pub entered_gameplay_map: bool,
    /// Highest non-black pixel count rendered across settled gameplay samples (Rule 3a).
    #[serde(default)]
    pub gameplay_sample_non_black_pixels: Option<usize>,
    /// Rule 3(a): Black or empty-backdrop Map 1 / gameplay frames during `--enter-gameplay`.
    #[serde(default)]
    pub black_gameplay_frames: Vec<InvariantViolation>,
    /// Rule 3(b): Visible `<NoFile>` or standalone `"no file"` text leaks in UI text overlays.
    #[serde(default)]
    pub no_file_text_leaks: Vec<InvariantViolation>,
    /// Rule 3(b): Fatal VM / missing-asset boot or step aborts.
    #[serde(default)]
    pub fatal_vm_aborts: Vec<InvariantViolation>,
    /// Rule 3(c): Silently missing `\i[n]` inline icons (broken `InlineImage` path or diagnostic).
    #[serde(default)]
    pub missing_inline_icons: Vec<InvariantViolation>,
    /// Rule 3(d): Overlapping UI `DynamicText` lines/runs (intra-overlay or un-occluded inter-overlay).
    #[serde(default)]
    pub overlapping_text_collisions: Vec<InvariantViolation>,
}

impl InvariantReport {
    /// Total number of invariant violations recorded across all checks.
    pub fn total_violations(&self) -> usize {
        self.passive_boot_progress_saves.len()
            + self.raw_control_code_leaks.len()
            + self.camera_bounds_violations.len()
            + self.stationary_npc_flickers.len()
            + self.offscreen_builtin_ui_leaks.len()
            + self.black_gameplay_frames.len()
            + self.no_file_text_leaks.len()
            + self.fatal_vm_aborts.len()
            + self.missing_inline_icons.len()
            + self.overlapping_text_collisions.len()
    }

    /// Returns `true` when every runtime invariant check passed with zero violations.
    pub fn passed(&self) -> bool {
        self.total_violations() == 0
    }
}

pub(super) fn is_builtin_ui_picture_id(picture_id: i32) -> bool {
    picture_id == MESSAGE_OVERLAY_PICTURE_ID
        || ((CHOICE_OVERLAY_PICTURE_ID_BASE - 999)..=CHOICE_OVERLAY_PICTURE_ID_BASE)
            .contains(&picture_id)
}

fn is_builtin_ui_quad(quad: &DrawQuad) -> bool {
    matches!(quad.layer, RenderLayer::UiPicture(id) if (900_000..=900_199).contains(&id))
        || matches!(
            quad.texture,
            TextureRef::DynamicText { picture_id, .. } if is_builtin_ui_picture_id(picture_id)
        )
}

pub(super) fn aabb_is_completely_offscreen(bounds: [f32; 4], viewport: [u32; 2]) -> bool {
    let [vw, vh] = viewport;
    if vw == 0 || vh == 0 {
        return false;
    }
    let [min_x, min_y, max_x, max_y] = bounds;
    max_x <= 0.0 || min_x >= vw as f32 || max_y <= 0.0 || min_y >= vh as f32
}

pub(super) fn quad_aabb(quad: &DrawQuad) -> [f32; 4] {
    let corners = quad.geometry.to_corners(quad.rotation);
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for [x, y] in corners {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    [min_x, min_y, max_x, max_y]
}

fn rect_aabb(rect: [f32; 4]) -> [f32; 4] {
    let [x, y, w, h] = rect;
    [x.min(x + w), y.min(y + h), x.max(x + w), y.max(y + h)]
}

pub(super) fn summarize_text_excerpt(text: &str) -> String {
    let cleaned = text.replace('\r', "").replace('\n', "\\n");
    let mut out = String::new();
    for (idx, ch) in cleaned.chars().enumerate() {
        if idx >= 64 {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StationaryActorSnapshot {
    active_page: Option<usize>,
    position: [i32; 2],
    render_quarters: [i32; 2],
    direction: i16,
    graphic: String,
    tile_id: i32,
    frame: i16,
    standing_frame: i16,
    forced_cell: Option<u32>,
    stationary: bool,
}

#[derive(Debug, Default)]
pub(super) struct InvariantTracker {
    pub(super) report: InvariantReport,
    seen_control_leaks: BTreeSet<String>,
    seen_camera_bounds: BTreeSet<String>,
    seen_npc_flickers: BTreeSet<String>,
    seen_offscreen_ui: BTreeSet<String>,
    seen_no_file_leaks: BTreeSet<String>,
    seen_missing_icons: BTreeSet<String>,
    seen_text_overlaps: BTreeSet<String>,
    prev_map_id: Option<u32>,
    prev_events: BTreeMap<u32, StationaryActorSnapshot>,
}

impl InvariantTracker {
    pub(super) fn new(passive_boot: bool, enter_gameplay_mode: bool) -> Self {
        Self {
            report: InvariantReport {
                passive_boot,
                enter_gameplay_mode,
                ..InvariantReport::default()
            },
            ..Self::default()
        }
    }

    pub(super) fn observe_tick(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        map_scene: Option<&MapScene>,
        viewport: [u32; 2],
        vfs: &WolfVfs,
    ) {
        self.check_text_overlays(tick, render_scene, vfs);
        self.check_offscreen_builtin_ui(tick, render_scene, viewport);
        if let Some(scene) = map_scene {
            self.check_camera_bounds(tick, scene, viewport);
            self.check_stationary_npcs(tick, scene);
        } else {
            self.prev_map_id = None;
            self.prev_events.clear();
        }
    }

    pub(super) fn observe_diagnostic(&mut self, tick: u64, code: &str, message: &str) {
        if matches!(code, "MISSING_INLINE_ICON" | "MISSING_INLINE_IMAGE") {
            let key = format!("diag:{code}:{message}");
            if self.seen_missing_icons.insert(key)
                && self.report.missing_inline_icons.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
            {
                self.report.missing_inline_icons.push(InvariantViolation {
                    tick,
                    detail: format!("[{code}] {message}"),
                });
            }
        }
    }

    pub(super) fn record_fatal_abort(&mut self, tick: u64, stage: &str, err: &str) {
        if self.report.fatal_vm_aborts.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND {
            self.report.fatal_vm_aborts.push(InvariantViolation {
                tick,
                detail: format!("{stage}: {err}"),
            });
        }
    }

    fn check_text_overlays(&mut self, tick: u64, render_scene: &RenderScene, vfs: &WolfVfs) {
        let mut visible_pics: BTreeMap<(i32, u64), u8> = BTreeMap::new();
        for q in &render_scene.quads {
            if let TextureRef::DynamicText {
                picture_id,
                revision,
            } = q.texture
            {
                visible_pics
                    .entry((picture_id, revision))
                    .and_modify(|op| *op = (*op).max(q.opacity))
                    .or_insert(q.opacity);
            }
        }

        for overlay in &render_scene.text_overlays {
            let is_hidden = visible_pics
                .get(&(overlay.picture_id, overlay.revision))
                .is_some_and(|&op| op == 0);
            if !overlay.runs.is_empty() {
                for run in &overlay.runs {
                    if let DynamicTextRunKind::Text { text, .. } = &run.kind {
                        if let Some(token) = find_raw_control_code_leak(text) {
                            self.record_control_leak(tick, overlay.picture_id, "run", token, text);
                        }
                        if !is_hidden && let Some(token) = find_no_file_text_leak(text) {
                            self.record_no_file_leak(tick, overlay.picture_id, "run", token, text);
                        }
                    }
                }
            }
            if let Some(token) = find_raw_control_code_leak(&overlay.text) {
                self.record_control_leak(tick, overlay.picture_id, "text", token, &overlay.text);
            }
            if !is_hidden && let Some(token) = find_no_file_text_leak(&overlay.text) {
                self.record_no_file_leak(tick, overlay.picture_id, "text", token, &overlay.text);
            }
        }

        // Rule 3(c): Check all visible InlineImage runs resolve in VFS.
        for (pic_id, path) in find_missing_inline_icon_paths(render_scene, vfs) {
            let key = format!("icon:{pic_id}:{path}");
            if self.seen_missing_icons.insert(key)
                && self.report.missing_inline_icons.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
            {
                self.report.missing_inline_icons.push(InvariantViolation {
                    tick,
                    detail: format!("pic={pic_id} inline icon missing in VFS: {path:?}"),
                });
            }
        }

        // Rule 3(d): Overlapping UI DynamicText line/run collision check.
        for detail in find_overlapping_text_collisions(render_scene) {
            if self.seen_text_overlaps.insert(detail.clone())
                && self.report.overlapping_text_collisions.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
            {
                self.report
                    .overlapping_text_collisions
                    .push(InvariantViolation { tick, detail });
            }
        }
    }

    fn record_no_file_leak(
        &mut self,
        tick: u64,
        picture_id: i32,
        source: &str,
        token: &str,
        sample: &str,
    ) {
        let excerpt = summarize_text_excerpt(sample);
        let key = format!("{picture_id}:{token}:{excerpt}");
        if self.seen_no_file_leaks.insert(key)
            && self.report.no_file_text_leaks.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
        {
            self.report.no_file_text_leaks.push(InvariantViolation {
                tick,
                detail: format!("pic={picture_id} ({source}) leaked {token} in \"{excerpt}\""),
            });
        }
    }

    fn record_control_leak(
        &mut self,
        tick: u64,
        picture_id: i32,
        source: &str,
        token: &str,
        sample: &str,
    ) {
        let excerpt = summarize_text_excerpt(sample);
        let key = format!("{picture_id}:{token}:{excerpt}");
        if self.seen_control_leaks.insert(key)
            && self.report.raw_control_code_leaks.len() < MAX_INVARIANT_VIOLATIONS_PER_KIND
        {
            self.report.raw_control_code_leaks.push(InvariantViolation {
                tick,
                detail: format!("pic={picture_id} ({source}) leaked {token} in \"{excerpt}\""),
            });
        }
    }

    fn check_camera_bounds(&mut self, tick: u64, scene: &MapScene, viewport: [u32; 2]) {
        if scene.width == 0 || scene.height == 0 || scene.tile_px == 0 {
            return;
        }
        let dims = [scene.width, scene.height];
        let axis_names = ['X', 'Y'];
        for axis in 0..2 {
            if scene.loop_axes[axis] {
                continue;
            }
            let map_px = (dims[axis] as i32).saturating_mul(scene.tile_px as i32);
            let (min_b, max_b) = MapScene::zoomed_camera_axis_bounds(
                map_px,
                viewport[axis] as i32,
                scene.last_scene_zoom(),
                axis,
            );
            let pos = scene.camera.position[axis];
            if pos < min_b || pos > max_b {
                let key = format!(
                    "{}:{}:{pos}:{min_b}..{max_b}",
                    scene.map_id, axis_names[axis]
                );
                if self.seen_camera_bounds.insert(key)
                    && self.report.camera_bounds_violations.len()
                        < MAX_INVARIANT_VIOLATIONS_PER_KIND
                {
                    self.report
                        .camera_bounds_violations
                        .push(InvariantViolation {
                            tick,
                            detail: format!(
                                "map={} axis={} camera={} outside [{}..={}] (map_tiles={}, tile_px={}, vp={})",
                                scene.map_id,
                                axis_names[axis],
                                pos,
                                min_b,
                                max_b,
                                dims[axis],
                                scene.tile_px,
                                viewport[axis],
                            ),
                        });
                }
            }
        }
    }

    fn check_stationary_npcs(&mut self, tick: u64, scene: &MapScene) {
        let same_map = self.prev_map_id == Some(scene.map_id);
        let mut current = BTreeMap::new();
        for (&event_id, entry) in &scene.events {
            let actor = &entry.actor;
            let visible = !actor.erased
                && actor.active_page.is_some()
                && (actor.tile_id >= 0 || !actor.graphic.is_empty());
            let stationary = visible
                && !actor.moved_this_tick
                && !actor.step_anim
                && actor.route.is_none()
                && actor.step.is_none()
                && actor.jump.is_none();
            let snap = StationaryActorSnapshot {
                active_page: actor.active_page,
                position: actor.position,
                render_quarters: actor.render_quarters,
                direction: actor.direction,
                graphic: actor.graphic.clone(),
                tile_id: actor.tile_id,
                frame: actor.frame,
                standing_frame: actor.standing_frame,
                forced_cell: actor.forced_cell,
                stationary,
            };
            if same_map
                && snap.stationary
                && let Some(prev) = self.prev_events.get(&event_id)
                && prev.stationary
                && prev.active_page == snap.active_page
                && prev.position == snap.position
                && prev.render_quarters == snap.render_quarters
                && prev.direction == snap.direction
                && prev.forced_cell == snap.forced_cell
            {
                // Returning once from a walk-step leg pose (`prev.frame != standing_frame`) back
                // to `standing_frame` on post-step idle settle is authentic WOLF behavior; flag
                // frame changes away from `standing_frame` or between non-standing frames.
                let unexpected_frame = prev.frame != snap.frame
                    && prev.standing_frame == snap.standing_frame
                    && snap.frame != snap.standing_frame;
                let graphic_changed = prev.graphic != snap.graphic || prev.tile_id != snap.tile_id;
                if unexpected_frame || graphic_changed {
                    let key = format!(
                        "{}:{}:{}:{}:{}:{}:{}:{}",
                        scene.map_id,
                        event_id,
                        prev.graphic,
                        snap.graphic,
                        prev.tile_id,
                        snap.tile_id,
                        prev.frame,
                        snap.frame
                    );
                    if self.seen_npc_flickers.insert(key)
                        && self.report.stationary_npc_flickers.len()
                            < MAX_INVARIANT_VIOLATIONS_PER_KIND
                    {
                        self.report
                            .stationary_npc_flickers
                            .push(InvariantViolation {
                                tick,
                                detail: format!(
                                    "map={} event={} page={:?} stationary sprite changed: graphic={:?}->{:?} tile_id={}->{} frame={}->{} (standing_frame={})",
                                    scene.map_id,
                                    event_id,
                                    snap.active_page,
                                    prev.graphic,
                                    snap.graphic,
                                    prev.tile_id,
                                    snap.tile_id,
                                    prev.frame,
                                    snap.frame,
                                    snap.standing_frame,
                                ),
                            });
                    }
                }
            }
            current.insert(event_id, snap);
        }
        self.prev_map_id = Some(scene.map_id);
        self.prev_events = current;
    }

    fn check_offscreen_builtin_ui(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        viewport: [u32; 2],
    ) {
        let vp = if render_scene.viewport[0] > 0 && render_scene.viewport[1] > 0 {
            render_scene.viewport
        } else {
            viewport
        };
        for quad in &render_scene.quads {
            if !is_builtin_ui_quad(quad) {
                continue;
            }
            let aabb = quad_aabb(quad);
            if aabb_is_completely_offscreen(aabb, vp) {
                let key = format!(
                    "quad:{:?}:{:.0},{:.0},{:.0},{:.0}",
                    quad.layer, aabb[0], aabb[1], aabb[2], aabb[3]
                );
                if self.seen_offscreen_ui.insert(key)
                    && self.report.offscreen_builtin_ui_leaks.len()
                        < MAX_INVARIANT_VIOLATIONS_PER_KIND
                {
                    self.report
                        .offscreen_builtin_ui_leaks
                        .push(InvariantViolation {
                            tick,
                            detail: format!(
                                "off-screen built-in UI quad layer={:?} aabb=[{:.1}, {:.1}, {:.1}, {:.1}] vp={}x{}",
                                quad.layer, aabb[0], aabb[1], aabb[2], aabb[3], vp[0], vp[1]
                            ),
                        });
                }
            }
        }
        for overlay in &render_scene.text_overlays {
            if !is_builtin_ui_picture_id(overlay.picture_id) {
                continue;
            }
            let aabb = rect_aabb(overlay.rect);
            if aabb_is_completely_offscreen(aabb, vp) {
                let key = format!(
                    "overlay:{}:{:.0},{:.0},{:.0},{:.0}",
                    overlay.picture_id, aabb[0], aabb[1], aabb[2], aabb[3]
                );
                if self.seen_offscreen_ui.insert(key)
                    && self.report.offscreen_builtin_ui_leaks.len()
                        < MAX_INVARIANT_VIOLATIONS_PER_KIND
                {
                    self.report
                        .offscreen_builtin_ui_leaks
                        .push(InvariantViolation {
                            tick,
                            detail: format!(
                                "off-screen built-in DynamicTextOverlay pic={} rect={:?} vp={}x{}",
                                overlay.picture_id, overlay.rect, vp[0], vp[1]
                            ),
                        });
                }
            }
        }
    }

    pub(super) fn check_passive_saves(&mut self, written: &[(String, Vec<u8>)]) {
        if !self.report.passive_boot {
            return;
        }
        for (path, bytes) in written {
            if is_progress_save_path(path, bytes) {
                self.report.passive_boot_progress_saves.push(path.clone());
            }
        }
        self.report.passive_boot_progress_saves.sort();
        self.report.passive_boot_progress_saves.dedup();
    }

    pub(super) fn finish(self) -> InvariantReport {
        self.report
    }
}
