use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wolf_core::engine::{EngineConfig, WolfEngine};
use wolf_core::host::{ExecutionMode, InMemorySaveStore, InputState};
use wolf_core::render_scene::{QuadGeometry, RenderLayer, RenderScene, TextureRef};
use wolf_core::scene::{ActorState, MapScene};
use wolf_vfs::WolfVfs;

use crate::boot::{
    DirSaveStore, EnterGameplayDriver, InvariantReport, InvariantViolation, VfsAssetHost,
    evaluate_gameplay_render_samples, find_missing_inline_icon_paths, find_no_file_text_leak,
    find_overlapping_text_collisions, find_raw_control_code_leak,
};
use crate::input_script::{InputScript, InputScriptSampler};
use crate::mount::mount_game_with_dxa_keys;

const MAX_VIOLATIONS_PER_KIND: usize = 32;

#[derive(Debug, Clone)]
pub struct StressOptions {
    pub ticks: u64,
    pub mode: ExecutionMode,
    pub input_script: InputScript,
    pub fallback_font: Option<PathBuf>,
    pub save_dir: Option<PathBuf>,
    /// Actively fuzz directional + Confirm + Cancel inputs during locked cutscenes/transitions.
    pub fuzz_cutscene_inputs: bool,
    /// Check 3-bucket actor depth ordering & solid collision invariants.
    pub check_depth_and_collision: bool,
    /// Check 1-frame picture flickers, unmasked map flashes, and missing textures.
    pub check_picture_flicker: bool,
    /// Auto-advance past title screens into real Map 1 gameplay and assert Rule 3 hard invariants.
    pub enter_gameplay: bool,
    /// Optional caller-supplied custom DXA v8 key strings (`--dxa-key`).
    pub dxa_keys: Vec<String>,
}

impl Default for StressOptions {
    fn default() -> Self {
        Self {
            ticks: 300,
            mode: ExecutionMode::Compat,
            input_script: InputScript::default(),
            fallback_font: None,
            save_dir: None,
            fuzz_cutscene_inputs: true,
            check_depth_and_collision: true,
            check_picture_flicker: true,
            enter_gameplay: false,
            dxa_keys: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StressInvariantReport {
    pub locked_ticks_fuzzed: u64,
    pub map_transfers_observed: u64,
    pub cutscene_input_leaks: Vec<InvariantViolation>,
    pub depth_order_violations: Vec<InvariantViolation>,
    pub solid_collision_violations: Vec<InvariantViolation>,
    pub unmasked_map_flashes: Vec<InvariantViolation>,
    pub picture_flickers: Vec<InvariantViolation>,
    pub missing_asset_violations: Vec<InvariantViolation>,
    pub raw_control_code_leaks: Vec<InvariantViolation>,
    #[serde(default)]
    pub black_gameplay_frames: Vec<InvariantViolation>,
    #[serde(default)]
    pub no_file_text_leaks: Vec<InvariantViolation>,
    #[serde(default)]
    pub missing_inline_icons: Vec<InvariantViolation>,
    #[serde(default)]
    pub overlapping_text_collisions: Vec<InvariantViolation>,
}

impl StressInvariantReport {
    pub fn hard_failure_count(&self) -> usize {
        self.cutscene_input_leaks.len()
            + self.depth_order_violations.len()
            + self.solid_collision_violations.len()
            + self.unmasked_map_flashes.len()
            + self.missing_asset_violations.len()
            + self.raw_control_code_leaks.len()
            + self.black_gameplay_frames.len()
            + self.no_file_text_leaks.len()
            + self.missing_inline_icons.len()
            + self.overlapping_text_collisions.len()
    }

    pub fn passed_strict(&self) -> bool {
        self.hard_failure_count() == 0 && self.picture_flickers.is_empty()
    }

    pub fn passed_hard(&self) -> bool {
        self.hard_failure_count() == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StressGameReport {
    pub label: String,
    pub boot_ok: bool,
    pub ticks_requested: u64,
    pub ticks_completed: u64,
    pub final_map_id: Option<u32>,
    pub final_player_tile: Option<[i32; 2]>,
    #[serde(default)]
    pub exit_requested: bool,
    pub error: Option<String>,
    pub stress: StressInvariantReport,
}

impl StressGameReport {
    pub fn passed(&self) -> bool {
        self.boot_ok
            && (self.ticks_completed == self.ticks_requested || self.exit_requested)
            && self.error.is_none()
            && self.stress.passed_hard()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StressCorpusReport {
    pub root: String,
    pub ticks_requested: u64,
    pub games: Vec<StressGameReport>,
    pub boot_ok_count: usize,
    pub hard_ok_count: usize,
    pub strict_ok_count: usize,
    pub total_locked_ticks_fuzzed: u64,
    pub total_cutscene_input_leaks: usize,
    pub total_depth_order_violations: usize,
    pub total_solid_collision_violations: usize,
    pub total_unmasked_map_flashes: usize,
    pub total_picture_flickers: usize,
    pub total_missing_asset_violations: usize,
}

#[derive(Debug, Clone)]
struct PlayerTickSnap {
    map_id: u32,
    position: [i32; 2],
    direction: i16,
    frame: i16,
    through: bool,
    has_step: bool,
    has_jump: bool,
    has_route: bool,
    sim_buttons: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PicKey {
    bucket: u8,
    pic_id: i32,
}

#[derive(Debug, Default)]
struct StressTracker {
    report: StressInvariantReport,
    seen: BTreeSet<String>,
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
    fn record(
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

    fn check_depth_and_collision(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        scene: &MapScene,
        prev_snap: Option<&PlayerTickSnap>,
    ) {
        // 1. Monotonic map-pass layer ordering in RenderScene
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
                    format!("layer_order:{}:{prev:?}:{:?}", scene.map_id, q.layer),
                    tick,
                    format!(
                        "map={} non-monotonic map RenderLayer: {:?} followed by {:?}",
                        scene.map_id, prev, q.layer
                    ),
                );
            }
            last_map_layer = Some(q.layer);
        }

        // 2. Verify live actor bucket placement via MapScene actors vs emitted RenderScene layers
        // Check that `through && !above_player` events sharing exact graphic & position with a
        // normal Player appear in MapActorBelow, and `above_player` events appear in MapActorAbove.
        let p = &scene.player;
        let p_visible = !p.erased && p.opacity > 0 && (p.tile_id >= 0 || !p.graphic.is_empty());
        if p_visible && !p.through && !p.above_player {
            // Find Player quad index in MapInterleaved (matching player graphic/position)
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
                                RenderLayer::MapInterleaved { .. }
                                    | RenderLayer::MapActorAbove { .. }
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

        // 3. Solid collision invariant on completed non-through player steps
        if let Some(prev) = prev_snap
            && prev.map_id == scene.map_id
            && p.moved_this_tick
            && !p.through
            && !p.above_player
            && !prev.through
            && p.jump.is_none()
        {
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
    }

    fn check_pictures_and_assets(
        &mut self,
        tick: u64,
        render_scene: &RenderScene,
        cur_map_id: Option<u32>,
        trans_blocks: bool,
        vfs: &WolfVfs,
    ) {
        // 1. 1-frame unmasked map flash detector (`161 -> 130 -> 162` gap)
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

        // 2. Missing VFS texture / degenerate quad & raw control code check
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

        // 3. 1-frame picture flash detector (absent at t-2, present at t-1, absent at t on same map)
        if self.prev_map_t2.is_some()
            && self.prev_map_t2 == self.prev_map_t1
            && self.prev_map_t1 == cur_map_id
        {
            for (pk, desc) in &self.prev_pics_t1 {
                if !self.prev_pics_t2.contains_key(pk) && !cur_pics.contains_key(pk) {
                    Self::record(
                        &mut self.seen,
                        &mut self.report.picture_flickers,
                        format!("1f_pic:{:?}:{}:{}:{desc}", cur_map_id, pk.bucket, pk.pic_id),
                        tick.saturating_sub(1),
                        format!(
                            "map={cur_map_id:?} pic={} (bucket={}) flashed for 1 tick ({desc})",
                            pk.pic_id, pk.bucket
                        ),
                    );
                }
            }
        }

        self.prev_map_t2 = self.prev_map_t1;
        self.prev_map_t1 = cur_map_id;
        self.prev_pics_t2 = std::mem::take(&mut self.prev_pics_t1);
        self.prev_pics_t1 = cur_pics;
        self.prev_map_id = cur_map_id;
    }
}

fn footprints_overlap(a_pos: [i32; 2], a_half_h: bool, b_pos: [i32; 2], b_half_h: bool) -> bool {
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
            .map(|s| s.as_str())
            .unwrap_or("")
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

const DIK_UP: u8 = 200;
const DIK_LEFT: u8 = 203;
const DIK_RIGHT: u8 = 205;
const DIK_DOWN: u8 = 208;
const DIK_Z: u8 = 44;
const DIK_X: u8 = 45;

fn apply_fuzz_to_input(base: &InputState, tick: u64, allow_buttons: bool) -> (InputState, i16) {
    let mut inp = *base;
    let script_has_dir = inp.logical.directions.iter().any(|&d| d != 0);
    let injected_dir = if script_has_dir {
        0
    } else {
        let (dik, dir) = match tick % 4 {
            0 => (DIK_UP, 8i16),
            1 => (DIK_RIGHT, 6i16),
            2 => (DIK_DOWN, 2i16),
            _ => (DIK_LEFT, 4i16),
        };
        inp.set_key(dik, true);
        let d = i32::from(dir);
        inp.logical.directions = [
            d,
            d,
            if dir == 8 { 8 } else { 0 },
            if dir == 2 { 2 } else { 0 },
            if dir == 4 { 4 } else { 0 },
            if dir == 6 { 6 } else { 0 },
            if dir == 8 || dir == 2 { d } else { 0 },
            if dir == 4 || dir == 6 { d } else { 0 },
        ];
        dir
    };
    if allow_buttons {
        if tick.is_multiple_of(2) {
            inp.set_key(DIK_Z, true);
            inp.logical.buttons |= 0x01;
        } else {
            inp.set_key(DIK_X, true);
            inp.logical.buttons |= 0x02;
        }
    }
    (inp, injected_dir)
}

/// Runs headless adversarial stress probing against a single game directory or `.zip`.
pub fn stress_game(path: &Path, options: &StressOptions) -> Result<StressGameReport, String> {
    let mounted = mount_game_with_dxa_keys(path, &options.dxa_keys)?;
    let label = mounted.label.clone();
    let mut host = VfsAssetHost::new(&mounted.vfs);
    host.load_vfs_fonts();
    if let Some(ref font_path) = options.fallback_font {
        let _ = host.load_fallback_font(font_path);
    }

    let mut dir_saves = match &options.save_dir {
        Some(dir) => Some(DirSaveStore::load_from_dir(dir)?),
        None => None,
    };
    let mut mem_saves = InMemorySaveStore::new();

    let cfg = EngineConfig {
        execution_mode: options.mode,
        ..EngineConfig::default()
    };

    let engine_res = if let Some(ref mut ds) = dir_saves {
        WolfEngine::boot(&mut host, ds, cfg)
    } else {
        WolfEngine::boot(&mut host, &mut mem_saves, cfg)
    };

    let mut engine = match engine_res {
        Ok(e) => e,
        Err(err) => {
            return Ok(StressGameReport {
                label,
                boot_ok: false,
                ticks_requested: options.ticks,
                ticks_completed: 0,
                final_map_id: None,
                final_player_tile: None,
                exit_requested: false,
                error: Some(err.to_string()),
                stress: StressInvariantReport::default(),
            });
        }
    };

    host.bind_game_font_slots(&engine.game_config);
    let has_script = !options.input_script.events.is_empty();
    let initial_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let mut gameplay_driver = options
        .enter_gameplay
        .then(|| EnterGameplayDriver::new(initial_map_id));
    let mut sampler = InputScriptSampler::new(&options.input_script);
    let mut tracker = StressTracker::default();
    let mut gameplay_samples: Vec<(u64, Option<u32>, RenderScene)> = Vec::new();
    let mut ticks_since_map_change = 0u64;
    let mut final_scene: Option<RenderScene> = None;
    let mut completed = 0u64;
    let mut exit_requested = false;
    let mut error = None;

    for tick in 0..options.ticks {
        let cur_map_before = engine.scene.as_ref().map(|s| s.map_id);
        let main_active = engine.vm.is_main_active();
        let has_ui_prompt =
            engine.vm.active_message().is_some() || engine.vm.active_choice().is_some();
        let trans_locked = engine.pictures.transition_blocks_player_control();
        let script_inp = if has_script {
            sampler.sample_tick(tick)
        } else if let Some(ref mut driver) = gameplay_driver {
            driver.next_input(
                tick,
                options.ticks,
                cur_map_before,
                main_active,
                has_ui_prompt,
                trans_locked,
            )
        } else {
            sampler.sample_tick(tick)
        };
        let locked = main_active || trans_locked;

        let prev_snap = engine.scene.as_ref().map(|s| PlayerTickSnap {
            map_id: s.map_id,
            position: s.player.position,
            direction: s.player.direction,
            frame: s.player.frame,
            through: s.player.through,
            has_step: s.player.step.is_some(),
            has_jump: s.player.jump.is_some(),
            has_route: s.player.route.is_some(),
            sim_buttons: engine.vm.input_policy.simulated_buttons,
        });

        let mut injected_dir = 0i16;
        // When an explicit `--input-script` or `--enter-gameplay` drives navigation off the initial
        // title map, avoid clobbering menu selection on the title map; once off the title map (or
        // during any active screen transition), fuzz directional keys on every locked tick without
        // stomping script buttons.
        let allow_fuzz_this_tick = (!has_script && !options.enter_gameplay)
            || cur_map_before != initial_map_id
            || trans_locked;
        let input = if locked && options.fuzz_cutscene_inputs && allow_fuzz_this_tick {
            tracker.report.locked_ticks_fuzzed += 1;
            let allow_buttons = !has_script && !options.enter_gameplay && !has_ui_prompt;
            let (fuzzed, dir) = apply_fuzz_to_input(&script_inp, tick, allow_buttons);
            injected_dir = dir;
            fuzzed
        } else {
            script_inp
        };

        let step_res = if let Some(ref mut ds) = dir_saves {
            engine.step_tick(&input, &mut host, ds)
        } else {
            engine.step_tick(&input, &mut host, &mut mem_saves)
        };

        match step_res {
            Ok(out) => {
                completed += 1;

                // Check Cutscene Input-Lock invariant
                if locked
                    && options.fuzz_cutscene_inputs
                    && injected_dir != 0
                    && let (Some(prev), Some(scene)) = (prev_snap.as_ref(), engine.scene.as_ref())
                    && prev.map_id == scene.map_id
                    && prev.sim_buttons == 0
                {
                    let p = &scene.player;
                    let direct_step_started = !prev.has_step
                        && p.step.is_some()
                        && p.route.is_none()
                        && !prev.has_jump
                        && p.jump.is_none();
                    let direct_bump_or_turn = !prev.has_route
                        && p.route.is_none()
                        && p.bumped_target.is_some()
                        && !prev.has_step;
                    if direct_step_started || direct_bump_or_turn {
                        let kind = if direct_step_started {
                            "direct_step"
                        } else {
                            "direct_bump_turn"
                        };
                        StressTracker::record(
                            &mut tracker.seen,
                            &mut tracker.report.cutscene_input_leaks,
                            format!(
                                "cutscene_leak:{}:{kind}:main={main_active}:trans={trans_locked}",
                                scene.map_id
                            ),
                            tick,
                            format!(
                                "map={} locked(main={main_active},trans={trans_locked}) fuzz_dir={injected_dir} caused {kind}: pos {:?}->{:?} dir {}->{} frame {}->{}",
                                scene.map_id,
                                prev.position,
                                p.position,
                                prev.direction,
                                p.direction,
                                prev.frame,
                                p.frame
                            ),
                        );
                    }
                }

                if options.check_depth_and_collision
                    && let Some(scene) = engine.scene.as_ref()
                {
                    tracker.check_depth_and_collision(
                        tick,
                        &out.render_scene,
                        scene,
                        prev_snap.as_ref(),
                    );
                }

                if options.check_picture_flicker {
                    tracker.check_pictures_and_assets(
                        tick,
                        &out.render_scene,
                        out.active_map_id,
                        engine.pictures.transition_blocks_player_control(),
                        &mounted.vfs,
                    );
                }

                for diag in &out.diagnostics {
                    if matches!(
                        diag.code.as_str(),
                        "MISSING_INLINE_ICON" | "MISSING_INLINE_IMAGE"
                    ) {
                        StressTracker::record(
                            &mut tracker.seen,
                            &mut tracker.report.missing_inline_icons,
                            format!("diag:{}:{}", diag.code, diag.message),
                            tick,
                            format!("[{}] {}", diag.code, diag.message),
                        );
                    }
                }

                if options.enter_gameplay {
                    let on_new_map =
                        out.active_map_id.is_some() && out.active_map_id != initial_map_id;
                    if on_new_map {
                        ticks_since_map_change += 1;
                    }
                    let tone = out.render_scene.screen_tone;
                    let is_black_tone = tone[0] <= -240 && tone[1] <= -240 && tone[2] <= -240;
                    if out.render_scene.transition.is_none() && !is_black_tone {
                        if on_new_map
                            && (ticks_since_map_change == 15
                                || ticks_since_map_change == 120
                                || completed == options.ticks)
                        {
                            if gameplay_samples.len() >= 4 {
                                gameplay_samples.remove(0);
                            }
                            gameplay_samples.push((
                                completed,
                                out.active_map_id,
                                out.render_scene.clone(),
                            ));
                        } else if !on_new_map
                            && (completed == options.ticks.min(300) || completed == options.ticks)
                            && gameplay_samples.is_empty()
                        {
                            gameplay_samples.push((
                                completed,
                                out.active_map_id,
                                out.render_scene.clone(),
                            ));
                        }
                    }
                }
                final_scene = Some(out.render_scene);

                if out.exit_requested {
                    exit_requested = true;
                    break;
                }
                if out.return_to_title_requested {
                    let reset_res = if let Some(ref mut ds) = dir_saves {
                        engine.reset_to_title(&mut host, ds)
                    } else {
                        engine.reset_to_title(&mut host, &mut mem_saves)
                    };
                    if let Err(err) = reset_res {
                        error = Some(err.to_string());
                        break;
                    }
                }
            }
            Err(err) => {
                error = Some(err.to_string());
                break;
            }
        }
    }

    if options.enter_gameplay && error.is_none() {
        if gameplay_samples.is_empty()
            && let Some(ref scene) = final_scene
        {
            gameplay_samples.push((
                completed,
                engine.scene.as_ref().map(|s| s.map_id),
                scene.clone(),
            ));
        }
        let mut gp_inv = InvariantReport {
            enter_gameplay_mode: true,
            ..InvariantReport::default()
        };
        let mut px_opt = None;
        evaluate_gameplay_render_samples(&gameplay_samples, &mut host, &mut gp_inv, &mut px_opt);
        tracker
            .report
            .black_gameplay_frames
            .extend(gp_inv.black_gameplay_frames);
    }

    let final_map_id = engine.scene.as_ref().map(|s| s.map_id);
    let final_player_tile = engine
        .scene
        .as_ref()
        .map(|s| [s.player.position[0] / 2, s.player.position[1] / 2]);

    Ok(StressGameReport {
        label,
        boot_ok: true,
        ticks_requested: options.ticks,
        ticks_completed: completed,
        final_map_id,
        final_player_tile,
        exit_requested,
        error,
        stress: tracker.report,
    })
}

/// Runs headless adversarial stress probing across every `.zip` game in `corpus_dir`.
pub fn stress_corpus(
    corpus_dir: &Path,
    options: &StressOptions,
) -> Result<StressCorpusReport, String> {
    let entries = fs::read_dir(corpus_dir).map_err(|e| {
        format!(
            "failed to read corpus directory '{}': {e}",
            corpus_dir.display()
        )
    })?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        })
        .collect();
    paths.sort();
    if paths.is_empty() {
        return Err(format!(
            "no .zip game archives found in '{}'",
            corpus_dir.display()
        ));
    }

    let mut games = Vec::with_capacity(paths.len());
    for p in paths {
        games.push(stress_game(&p, options)?);
    }

    let boot_ok_count = games.iter().filter(|g| g.boot_ok).count();
    let hard_ok_count = games.iter().filter(|g| g.passed()).count();
    let strict_ok_count = games
        .iter()
        .filter(|g| g.passed() && g.stress.passed_strict())
        .count();
    let total_locked_ticks_fuzzed = games.iter().map(|g| g.stress.locked_ticks_fuzzed).sum();
    let total_cutscene_input_leaks = games
        .iter()
        .map(|g| g.stress.cutscene_input_leaks.len())
        .sum();
    let total_depth_order_violations = games
        .iter()
        .map(|g| g.stress.depth_order_violations.len())
        .sum();
    let total_solid_collision_violations = games
        .iter()
        .map(|g| g.stress.solid_collision_violations.len())
        .sum();
    let total_unmasked_map_flashes = games
        .iter()
        .map(|g| g.stress.unmasked_map_flashes.len())
        .sum();
    let total_picture_flickers = games.iter().map(|g| g.stress.picture_flickers.len()).sum();
    let total_missing_asset_violations = games
        .iter()
        .map(|g| g.stress.missing_asset_violations.len())
        .sum();

    Ok(StressCorpusReport {
        root: corpus_dir.display().to_string(),
        ticks_requested: options.ticks,
        games,
        boot_ok_count,
        hard_ok_count,
        strict_ok_count,
        total_locked_ticks_fuzzed,
        total_cutscene_input_leaks,
        total_depth_order_violations,
        total_solid_collision_violations,
        total_unmasked_map_flashes,
        total_picture_flickers,
        total_missing_asset_violations,
    })
}

pub fn format_stress_game_report_human(r: &StressGameReport) -> String {
    let status = if r.passed() { "OK" } else { "FAIL" };
    let s = &r.stress;
    let mut out = format!(
        "Stress: {} [{status}] ticks={}/{} map={:?} tile={:?} fuzzed_locked={} xfers={} leaks={} depth={} coll={} map_flash={} pic_1f={} missing={} raw_code={} black_gp={} no_file={} miss_icons={} text_overlap={}\n",
        r.label,
        r.ticks_completed,
        r.ticks_requested,
        r.final_map_id,
        r.final_player_tile,
        s.locked_ticks_fuzzed,
        s.map_transfers_observed,
        s.cutscene_input_leaks.len(),
        s.depth_order_violations.len(),
        s.solid_collision_violations.len(),
        s.unmasked_map_flashes.len(),
        s.picture_flickers.len(),
        s.missing_asset_violations.len(),
        s.raw_control_code_leaks.len(),
        s.black_gameplay_frames.len(),
        s.no_file_text_leaks.len(),
        s.missing_inline_icons.len(),
        s.overlapping_text_collisions.len(),
    );
    if r.exit_requested {
        out.push_str(&format!(
            "  note: game requested exit (op=175) at tick {}/{}\n",
            r.ticks_completed, r.ticks_requested
        ));
    }
    if let Some(ref err) = r.error {
        out.push_str(&format!("  error: {err}\n"));
    }
    for (tag, list) in [
        ("cutscene_leak", &s.cutscene_input_leaks),
        ("depth_order", &s.depth_order_violations),
        ("solid_coll", &s.solid_collision_violations),
        ("unmasked_map_flash", &s.unmasked_map_flashes),
        ("missing_asset", &s.missing_asset_violations),
        ("raw_code", &s.raw_control_code_leaks),
        ("black_gameplay", &s.black_gameplay_frames),
        ("no_file", &s.no_file_text_leaks),
        ("missing_icon", &s.missing_inline_icons),
        ("text_overlap", &s.overlapping_text_collisions),
        ("pic_1f", &s.picture_flickers),
    ] {
        for v in list {
            out.push_str(&format!("  - [{tag}@t{}] {}\n", v.tick, v.detail));
        }
    }
    out
}

pub fn format_stress_corpus_report_human(r: &StressCorpusReport) -> String {
    let mut out = format!(
        "=== WOLF Adversarial Stress Report: {} (ticks={}, boot_ok={}/{}, hard_ok={}/{}, strict_ok={}/{}, locked_fuzzed={}) ===\n\n",
        r.root,
        r.ticks_requested,
        r.boot_ok_count,
        r.games.len(),
        r.hard_ok_count,
        r.games.len(),
        r.strict_ok_count,
        r.games.len(),
        r.total_locked_ticks_fuzzed,
    );
    for g in &r.games {
        out.push_str(&format_stress_game_report_human(g));
    }
    out.push_str(&format!(
        "\n=== Stress Totals: leaks={} depth={} coll={} map_flash={} missing={} pic_1f={} ===\n",
        r.total_cutscene_input_leaks,
        r.total_depth_order_violations,
        r.total_solid_collision_violations,
        r.total_unmasked_map_flashes,
        r.total_missing_asset_violations,
        r.total_picture_flickers,
    ));
    out
}

#[cfg(test)]
mod tests {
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
}
