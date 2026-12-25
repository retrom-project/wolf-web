use super::actor::ActorState;
use super::backdrop::{MapFogState, MapParallaxState};
use super::{CameraState, MapEventRuntime, MapScene, SceneError, ScreenShakeState};
use crate::arithmetic::{DatabaseAddress, DatabaseKind};
use crate::tile_actor::{
    WOLF1_TILESET_SLOTS, WOLF2_TILESET_SLOTS, WOLF3_TILESET_SLOTS, animation_period,
};
use crate::world::{VarContext, WorldError, WorldState};
use std::collections::{BTreeMap, VecDeque};
use wolf_data::{GameConfig, Map, Page, TileSet, WolfString};

/// Default WOLF quarter-pixel/tick walking speed table (`Game.dat` words `1..=14`).
pub const DEFAULT_WALKING_SPEEDS: [i16; 7] = [1, 2, 4, 8, 16, 32, 64];

pub(super) fn default_walking_speeds() -> [i16; 7] {
    DEFAULT_WALKING_SPEEDS
}

pub(super) fn default_diagonal_percent() -> [i32; 2] {
    [100, 100]
}

fn parse_walking_speeds(config: Option<&GameConfig>, player: bool) -> [i16; 7] {
    let mut speeds = DEFAULT_WALKING_SPEEDS;
    let Some(cfg) = config else {
        return speeds;
    };
    for (idx, slot) in speeds.iter_mut().enumerate() {
        let word_idx = idx * 2 + if player { 1 } else { 2 };
        if let Some(val) = cfg.word(word_idx)
            && val > 0
        {
            *slot = val;
        }
    }
    speeds
}

struct SceneLoadConfig {
    tile_px: u32,
    directions: u8,
    event_directions: u8,
    shadows_enabled: bool,
    patterns: u8,
    player_standing_frame: i16,
    configured_step_mode: u8,
    default_step_width: i32,
    collision_layer_limit: usize,
    player_graphic: String,
    player_half_height: bool,
    native_version: Option<i16>,
    player_walking_speeds: [i16; 7],
    event_walking_speeds: [i16; 7],
    diagonal_percent: [i32; 2],
    walk_anim_cyclic: bool,
    behavior_version: u16,
    sys_char_y_offset: i32,
    loop_axes: [bool; 2],
    last_viewport: [u32; 2],
}

impl SceneLoadConfig {
    fn from_inputs(
        map_id: u32,
        map: &Map,
        config: Option<&GameConfig>,
        world: &WorldState,
    ) -> Self {
        let tile_px = config
            .and_then(GameConfig::tile_size)
            .filter(|&s| s >= 2 && s % 2 == 0)
            .map_or(32, u32::from);
        let directions = config
            .and_then(GameConfig::direction_count)
            .filter(|&d| matches!(d, 4 | 8))
            .unwrap_or(4);
        let event_directions = config
            .and_then(|c| c.configuration.get(2).copied())
            .filter(|&d| matches!(d, 4 | 8))
            .unwrap_or(0);
        let shadows_enabled = config.and_then(|c| c.configuration.get(5).copied()) == Some(1);
        let patterns = config
            .and_then(GameConfig::pattern_count)
            .filter(|&p| (1..=5).contains(&p))
            .unwrap_or(3);
        // 9ECAF7..9ECB08: 5-pattern sheets start at standing frame 2, others at 1.
        let player_standing_frame = if patterns == 5 { 2 } else { 1 };
        // native_scene.rs:228-229: configuration[8] == 1 => full-tile (step=2), 0 => half-tile (step=1).
        let configured_step_mode = config
            .and_then(|c| c.configuration.get(8).copied())
            .unwrap_or(1);
        let default_step_width = 1 + i32::from(configured_step_mode == 1);
        // native_scene.rs:254-257: configuration[36] sets collision layer limit when present & > 0.
        let collision_layer_limit = config
            .and_then(|c| c.configuration.get(36).copied())
            .filter(|&n| n > 0)
            .map_or(map.layers as usize, usize::from);
        let player_graphic = config.map_or_else(Default::default, |c| {
            c.default_character_graphic.as_str().to_owned()
        });
        let player_half_height = config.and_then(|c| c.configuration.get(9).copied()) == Some(1);
        let native_version = config.and_then(GameConfig::native_version_word);
        let player_walking_speeds = parse_walking_speeds(config, true);
        let event_walking_speeds = parse_walking_speeds(config, false);
        let diagonal_percent = [world.systems.number(129), world.systems.number(130)]
            .map(|v| if v > 0 { v } else { 100 });
        let walk_anim_cyclic = config
            .and_then(|c| c.configuration.get(34).copied())
            .unwrap_or(0)
            != 0;
        let behavior_version = native_version
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(0);
        let min_char_y_off = 1 - (tile_px as i32).max(1);
        let sys_char_y_offset = world.systems.number(34).clamp(min_char_y_off, 0);
        // IDA `kalwud_372` `sub_9E4340` (`0x9e4e04..0x9e4e30`): `SysDB[0][map_id][3]`
        // (`ﾙｰﾌﾟ:1横2縦3両方`): `1` = loop X, `2` = loop Y, `3` = loop X & Y, else no loop.
        let loop_mode = world
            .databases
            .read_number(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: map_id as usize,
                field: 3,
            })
            .unwrap_or(0);
        let loop_axes = match loop_mode {
            1 => [true, false],
            2 => [false, true],
            3 => [true, true],
            _ => [false, false],
        };
        let last_viewport = config
            .and_then(GameConfig::logical_resolution)
            .map_or([320, 240], |(w, h)| [w, h]);
        Self {
            tile_px,
            directions,
            event_directions,
            shadows_enabled,
            patterns,
            player_standing_frame,
            configured_step_mode,
            default_step_width,
            collision_layer_limit,
            player_graphic,
            player_half_height,
            native_version,
            player_walking_speeds,
            event_walking_speeds,
            diagonal_percent,
            walk_anim_cyclic,
            behavior_version,
            sys_char_y_offset,
            loop_axes,
            last_viewport,
        }
    }
}

impl MapScene {
    /// Initializes a live [`MapScene`] from a parsed `wolf_data::Map`, `TileSet`, optional
    /// `GameConfig`, player start tile coordinates `(x_tile, y_tile)`, and `WorldState`.
    pub fn load(
        map_id: u32,
        map: &Map,
        tileset: TileSet,
        config: Option<&GameConfig>,
        start_tile: [i32; 2],
        world: &WorldState,
    ) -> Result<Self, SceneError> {
        let cfg = SceneLoadConfig::from_inputs(map_id, map, config, world);
        let slots = tileset.slot_count();
        if !matches!(
            slots,
            WOLF1_TILESET_SLOTS | WOLF2_TILESET_SLOTS | WOLF3_TILESET_SLOTS
        ) {
            return Err(SceneError::InvalidConfig(format!(
                "tileset slot count {slots} must be 8 (WOLF 1.x), 16 (WOLF 2.x), or 32 (WOLF 3.x)"
            )));
        }

        let mut events = BTreeMap::new();
        for ev in &map.events {
            let actor = ActorState::new_event(ev, cfg.tile_px, cfg.default_step_width);
            events.insert(
                ev.id,
                MapEventRuntime {
                    event: ev.clone(),
                    actor,
                    program_event_id: None,
                    dynamic_made: false,
                },
            );
        }

        let mut party_followers = BTreeMap::new();
        for follower_id in -7..=-3 {
            party_followers.insert(
                follower_id,
                ActorState::new_follower(
                    follower_id,
                    start_tile[0] * 2,
                    start_tile[1] * 2,
                    cfg.tile_px,
                    cfg.default_step_width,
                    cfg.player_standing_frame,
                ),
            );
        }
        let mut party_characters = BTreeMap::new();
        if !cfg.player_graphic.is_empty() {
            party_characters.insert(1, (cfg.player_graphic.clone(), String::new()));
        }

        let base_tileset_flags = tileset.flags.clone();
        let autotile_anim_frames = vec![1_i32; slots];
        let autotile_frame_intervals: Vec<i32> = tileset
            .images
            .iter()
            .map(|p| animation_period(p.as_str()).clamp(1, i32::MAX as u64) as i32)
            .collect();

        let mut scene = Self {
            map_id,
            width: map.width,
            height: map.height,
            layers: map.layers,
            tiles: map.tiles.clone(),
            tileset,
            tile_px: cfg.tile_px,
            directions: cfg.directions,
            patterns: cfg.patterns,
            loop_axes: cfg.loop_axes,
            collision_layer_limit: cfg.collision_layer_limit,
            configured_step_mode: cfg.configured_step_mode,
            native_version: cfg.native_version,
            tick: 0,
            player: ActorState::new_player(
                start_tile[0] * 2,
                start_tile[1] * 2,
                cfg.tile_px,
                cfg.player_graphic,
                cfg.default_step_width,
                cfg.player_half_height,
                cfg.player_standing_frame,
            ),
            events,
            camera: CameraState::default(),
            pending_transfer: None,
            waited_actors: Vec::new(),
            party_followers,
            party_characters,
            saved_party_characters: BTreeMap::new(),
            saved_party_overlays: BTreeMap::new(),
            caterpillar_enabled: false,
            party_flag: true,
            tileset_id: map.tileset,
            pending_tileset_id: None,
            screen_shake: ScreenShakeState::default(),
            player_walking_speeds: cfg.player_walking_speeds,
            event_walking_speeds: cfg.event_walking_speeds,
            diagonal_percent: cfg.diagonal_percent,
            pending_erases: Vec::new(),
            parallax: MapParallaxState::default(),
            fog: MapFogState::default(),
            event_directions: cfg.event_directions,
            shadows_enabled: cfg.shadows_enabled,
            shadow_paths: BTreeMap::new(),
            player_shadow_row: None,
            follower_shadow_rows: [None; 5],
            camera_center_offset: [0, 0],
            chara_y_offset: 0,
            player_trail: VecDeque::new(),
            player_pixel_trail: VecDeque::new(),
            pending_pixel_move: false,
            last_player_step_dir: 0,
            last_viewport: cfg.last_viewport,
            last_scene_zoom_bits: None,
            sys_camera_override_mask: 0,
            base_tileset_flags,
            base_tileset_id: Some(map.tileset),
            autotile_anim_frames,
            autotile_frame_intervals,
            autotile_meta_tileset_id: Some(map.tileset),
            map_masked: false,
            sys_char_y_offset: cfg.sys_char_y_offset,
            walk_anim_cyclic: cfg.walk_anim_cyclic,
            behavior_version: cfg.behavior_version,
        };
        scene.sync_shadows_from_world(world);
        scene.sync_camera_center_offset(world);
        scene.reselect_all_pages(world, false)?;
        Ok(scene)
    }

    /// Synchronizes `Sys[36]` (player shadow), `Sys[87..=91]` (follower 1..5 shadows; `-1` inherits
    /// player shadow, `<= -2` hides shadow, `>= 0` selects 0-based `SysDB[9]` row), and `SysDB[9]`
    /// shadow image paths into this scene (IDA `sub_9B6490` / `sub_9DF5F0`).
    pub fn sync_shadows_from_world(&mut self, world: &WorldState) {
        let sys36 = world.systems.number(36);
        let player_row = if sys36 < 0 {
            None
        } else {
            Some(sys36.min(255) as u8)
        };
        let player_shadow = sys36.clamp(0, 255) as u8;
        self.player.shadow_graphic = player_shadow;
        self.player_shadow_row = player_row;
        for slot_idx in 0..5_i32 {
            let fid = -3 - slot_idx;
            let raw = world.systems.number(87 + slot_idx);
            let row = if raw == -1 {
                player_row
            } else if raw <= -2 {
                None
            } else {
                Some(raw.min(255) as u8)
            };
            self.follower_shadow_rows[slot_idx as usize] = row;
            let shadow_id = if raw < 0 {
                player_shadow
            } else {
                raw.clamp(0, 255) as u8
            };
            if let Some(follower) = self.party_followers.get_mut(&fid) {
                follower.shadow_graphic = shadow_id;
            }
        }
        self.shadow_paths.clear();
        if let Ok(rows) = world.databases.row_count(DatabaseKind::System, 9) {
            for row in 0..rows.clamp(0, 256) as usize {
                if let Ok(raw) = world.databases.read_text(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 9,
                    row,
                    field: 0,
                }) {
                    let norm = raw.trim().replace('\\', "/");
                    if !norm.is_empty() {
                        self.shadow_paths.insert(row as u8, norm);
                    }
                }
            }
        }
    }

    /// Evaluates active pages for all map events in reverse page order (`9440C0`/`9F8AA0`).
    ///
    /// When `reselect` is `true`, switching an event's active page honors `page.page_transfer`
    /// retention flags (direction, pattern frame, graphic).
    pub fn reselect_all_pages(
        &mut self,
        world: &WorldState,
        reselect: bool,
    ) -> Result<(), SceneError> {
        let map_id = self.map_id;
        let step_mode = self.configured_step_mode;
        for (&event_id, runtime) in &mut self.events {
            if runtime.actor.erased {
                runtime.actor.active_page = None;
                runtime.actor.page_route = None;
                continue;
            }
            let selected = select_event_page(&runtime.event.pages, event_id, map_id, world)?;
            if selected != runtime.actor.active_page {
                if let Some(page_idx) = selected {
                    let was_active = runtime.actor.active_page.is_some();
                    runtime.actor.apply_page(
                        &runtime.event.pages[page_idx],
                        page_idx,
                        reselect && was_active,
                        step_mode,
                    );
                } else {
                    runtime.actor.active_page = None;
                    runtime.actor.page_route = None;
                    if !runtime.actor.route.as_ref().is_some_and(|r| r.forced) {
                        runtime.actor.route = None;
                    }
                }
            }
        }
        Ok(())
    }

    /// Mutable counterpart to [`Self::reselect_all_pages`] that advances RNG on random page
    /// conditions (`8_000_000..=8_999_999`, #94).
    pub fn reselect_all_pages_mut(
        &mut self,
        world: &mut WorldState,
        reselect: bool,
    ) -> Result<(), SceneError> {
        let map_id = self.map_id;
        let step_mode = self.configured_step_mode;
        for (&event_id, runtime) in &mut self.events {
            if runtime.actor.erased {
                runtime.actor.active_page = None;
                runtime.actor.page_route = None;
                continue;
            }
            let selected = select_event_page_mut(&runtime.event.pages, event_id, map_id, world)?;
            if selected != runtime.actor.active_page {
                if let Some(page_idx) = selected {
                    let was_active = runtime.actor.active_page.is_some();
                    runtime.actor.apply_page(
                        &runtime.event.pages[page_idx],
                        page_idx,
                        reselect && was_active,
                        step_mode,
                    );
                } else {
                    runtime.actor.active_page = None;
                    runtime.actor.page_route = None;
                    if !runtime.actor.route.as_ref().is_some_and(|r| r.forced) {
                        runtime.actor.route = None;
                    }
                }
            }
        }
        Ok(())
    }

    /// Mutable counterpart to [`Self::evaluate_event_active_page`] advancing RNG on random
    /// conditions (#94).
    pub fn evaluate_event_active_page_mut(
        &self,
        event_id: u32,
        world: &mut WorldState,
    ) -> Result<Option<usize>, SceneError> {
        let Some(runtime) = self.events.get(&event_id) else {
            return Ok(None);
        };
        if runtime.actor.erased {
            return Ok(None);
        }
        Ok(select_event_page_mut(
            &runtime.event.pages,
            event_id,
            self.map_id,
            world,
        )?)
    }

    /// Evaluates the currently active page index for a single map event against the latest
    /// `world` state without mutating actor state. Returns `Ok(None)` if the event is missing,
    /// erased, or no page matches.
    pub fn evaluate_event_active_page(
        &self,
        event_id: u32,
        world: &WorldState,
    ) -> Result<Option<usize>, SceneError> {
        let Some(runtime) = self.events.get(&event_id) else {
            return Ok(None);
        };
        if runtime.actor.erased {
            return Ok(None);
        }
        Ok(select_event_page(
            &runtime.event.pages,
            event_id,
            self.map_id,
            world,
        )?)
    }

    /// Returns the unmodified base tileset attribute flag for flat slot `index` (`dword_143378C`,
    /// never mutated by `op=240` Chip Override; IDA `0x9FC31C`).
    pub(super) fn base_tileset_flag(&self, index: usize) -> Option<i32> {
        let flags = if self.base_tileset_id == Some(self.tileset_id)
            && !self.base_tileset_flags.is_empty()
        {
            &self.base_tileset_flags
        } else {
            &self.tileset.flags
        };
        flags.get(index).copied()
    }

    /// Returns the cached autotile horizontal animation frame count (`image_w / tile_px`, default `1`)
    /// for 1-based autotile `slot` (`1..slot_count`).
    pub(super) fn autotile_anim_frames_for(&self, slot: usize) -> i32 {
        if self.autotile_meta_tileset_id == Some(self.tileset_id)
            && let Some(&n) = self.autotile_anim_frames.get(slot)
            && n > 0
        {
            return n;
        }
        1
    }

    /// Returns the autotile animation frame interval (`_FRAME=N` or default `20`, clamped `>= 1`)
    /// for 1-based autotile `slot` (`1..slot_count`).
    pub(super) fn autotile_frame_interval_for(&self, slot: usize) -> i32 {
        if self.autotile_meta_tileset_id == Some(self.tileset_id)
            && let Some(&iv) = self.autotile_frame_intervals.get(slot)
            && iv >= 1
        {
            return iv;
        }
        self.tileset.images.get(slot).map_or(20, |p| {
            animation_period(p.as_str()).clamp(1, i32::MAX as u64) as i32
        })
    }

    /// Explicitly sets the horizontal animation frame count (`image_w / tile_px`) for autotile `slot`
    /// (`1..slot_count`), used by `op=124 0x2000` selectors `12..=15`.
    pub fn set_autotile_anim_frames(&mut self, slot: usize, frames: i32) {
        let slots = self.tileset.slot_count();
        if self.autotile_meta_tileset_id != Some(self.tileset_id)
            || self.autotile_anim_frames.len() < slots
        {
            self.autotile_anim_frames = vec![1; slots];
            self.autotile_frame_intervals = self
                .tileset
                .images
                .iter()
                .map(|p| animation_period(p.as_str()).clamp(1, i32::MAX as u64) as i32)
                .collect();
            self.autotile_meta_tileset_id = Some(self.tileset_id);
        }
        if let Some(entry) = self.autotile_anim_frames.get_mut(slot) {
            *entry = frames.max(1);
        }
    }

    /// Synchronizes autotile `anim_frames[slot]` (`image_w / tile_px`) and `frame_interval[slot]`
    /// (`_FRAME=N`, default `20`) from the active tileset's image dimensions.
    pub fn sync_autotile_dimensions(
        &mut self,
        mut dimensions: impl FnMut(&str) -> Result<[u32; 2], String>,
    ) {
        let slots = self.tileset.slot_count();
        let tile_px = self.tile_px.max(1);
        let mut frames = vec![1_i32; slots];
        let mut intervals = Vec::with_capacity(slots);
        for (slot, frame) in frames.iter_mut().enumerate() {
            let path = self.tileset.images.get(slot).map_or("", WolfString::as_str);
            let iv = animation_period(path).clamp(1, i32::MAX as u64) as i32;
            intervals.push(iv);
            if slot >= 1
                && !path.is_empty()
                && let Ok([w, _]) = dimensions(path)
                && w >= tile_px
            {
                *frame = (w / tile_px).max(1) as i32;
            }
        }
        self.autotile_anim_frames = frames;
        self.autotile_frame_intervals = intervals;
        self.autotile_meta_tileset_id = Some(self.tileset_id);
    }
}

/// Mutable counterpart to [`select_event_page`] that draws and advances RNG on random condition
/// reads (`8_000_000..=8_999_999`, #94).
pub fn select_event_page_mut(
    pages: &[Page],
    event_id: u32,
    map_id: u32,
    world: &mut WorldState,
) -> Result<Option<usize>, WorldError> {
    let ctx = VarContext {
        map_id: Some(map_id),
        event_id: Some(event_id),
        common_event: None,
    };
    for (idx, page) in pages.iter().enumerate().rev() {
        let mut matched = true;
        for cond in &page.conditions.conditions {
            if (cond.op & 1) == 0 {
                break;
            }
            let raw_l = relocate_page_operand(cond.var, event_id, true);
            let raw_r = relocate_page_operand(cond.value, event_id, false);
            let lhs = world.resolve_operand_mut(raw_l, ctx)?;
            let rhs = world.resolve_operand_mut(raw_r, ctx)?;
            matched = match cond.op >> 4 {
                0 => lhs > rhs,
                1 => lhs >= rhs,
                2 => lhs == rhs,
                3 => lhs <= rhs,
                4 => lhs < rhs,
                5 => lhs != rhs,
                6 => (lhs & rhs) == cond.value,
                _ => false,
            };
            if !matched {
                break;
            }
        }
        if matched {
            return Ok(Some(idx));
        }
    }
    Ok(None)
}

/// Evaluates WOLF page conditions in reverse order (`9440C0` / `9F8AA0`), returning the highest
/// page index whose active conditions all succeed.
pub fn select_event_page(
    pages: &[Page],
    event_id: u32,
    map_id: u32,
    world: &WorldState,
) -> Result<Option<usize>, WorldError> {
    let ctx = VarContext {
        map_id: Some(map_id),
        event_id: Some(event_id),
        common_event: None,
    };
    for (idx, page) in pages.iter().enumerate().rev() {
        let mut matched = true;
        for cond in &page.conditions.conditions {
            if (cond.op & 1) == 0 {
                break;
            }
            let raw_l = relocate_page_operand(cond.var, event_id, true);
            let raw_r = relocate_page_operand(cond.value, event_id, false);
            let lhs = world.resolve_operand(raw_l, ctx)?;
            let rhs = world.resolve_operand(raw_r, ctx)?;
            matched = match cond.op >> 4 {
                0 => lhs > rhs,
                1 => lhs >= rhs,
                2 => lhs == rhs,
                3 => lhs <= rhs,
                4 => lhs < rhs,
                5 => lhs != rhs,
                6 => (lhs & rhs) == cond.value,
                _ => false,
            };
            if !matched {
                break;
            }
        }
        if matched {
            return Ok(Some(idx));
        }
    }
    Ok(None)
}

fn relocate_page_operand(raw: i32, owner: u32, is_left: bool) -> i32 {
    let low = if is_left { 1_000_000 } else { 1_100_000 };
    if (low..=1_199_999).contains(&raw) {
        1_000_000 + (owner as i32) * 10 + (raw % 10)
    } else if (9_190_000..=9_199_999).contains(&raw) {
        9_100_000 + (owner as i32) * 10 + (raw % 10)
    } else {
        raw
    }
}

/// Reads initial startup map & tile position from `SysDB` type 7 (`A65079`/`9FD26A`).
pub fn resolve_initial_position(world: &WorldState) -> Result<(u32, [i32; 2]), SceneError> {
    let map_id = world.databases.read_number(DatabaseAddress {
        kind: DatabaseKind::System,
        type_id: 7,
        row: 0,
        field: 0,
    })?;
    let x = world.databases.read_number(DatabaseAddress {
        kind: DatabaseKind::System,
        type_id: 7,
        row: 0,
        field: 1,
    })?;
    let y = world.databases.read_number(DatabaseAddress {
        kind: DatabaseKind::System,
        type_id: 7,
        row: 0,
        field: 2,
    })?;
    let id = u32::try_from(map_id)
        .map_err(|_| SceneError::InvalidConfig(format!("negative startup map ID {map_id}")))?;
    Ok((id, [x, y]))
}
