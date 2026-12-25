//! Pure WOLF map scene, actor movement, route execution, passability, page reselection,
//! triggers, tile replacement (`242`), camera control (`281`), and `130`/`173`/`201`/`202` state.
//!
//! Ported from MPL-2.0 `wolf-rs` (`native_scene.rs`, `native_scene/{route,route/path,route_host,
//! tile_commands,trigger}.rs`, `startup.rs`: `9440C0`, `9D27D0`, `9F16E0`, `9F4FB0`, `9F63E0`,
//! `9F6900`, `9F8AA0`, `9FEDE0`, `9FF930`, `A1F9B0`, `429370`).
//!
//! Version-agnostic across WOLF 2.x (16 tileset slots) and WOLF 3.x (32 tileset slots).
//! Emits pure GPU-ready [`crate::render_scene::DrawQuad`] lists via
//! [`crate::tile_actor::emit_map_scene_quads`] with zero CPU pixel compositing.

mod actor;
mod backdrop;
mod camera;
mod commands;
mod events;
mod load;
mod party;
mod passability;
mod pathfind;
mod queries;
mod render;
mod route;
mod route_ops;
mod tick;
mod tiles;

pub use actor::{
    ActiveRoute, ActorAutoFlash, ActorFlash, ActorState, ActorToneTween, JumpState, ScalarTween,
    StepMotion,
};
pub use backdrop::{MapFogState, MapParallaxState, resolve_fog_image_dimensions};
pub use load::{DEFAULT_WALKING_SPEEDS, resolve_initial_position, select_event_page};
pub use passability::StepCheckOptions;

use actor::default_true;
use load::{default_diagonal_percent, default_walking_speeds};

#[cfg(test)]
use crate::arithmetic::DatabaseKind;
#[cfg(test)]
use crate::host::{InputPolicy, InputState};
#[cfg(test)]
use crate::render_scene::{BlendMode, QuadGeometry, RenderLayer, TextureRef};
#[cfg(test)]
use crate::tile_actor::{WOLF2_TILESET_SLOTS, WOLF3_TILESET_SLOTS};
#[cfg(test)]
use crate::world::WorldState;
#[cfg(test)]
use actor::half_to_quarters;
#[cfg(test)]
use tick::{advance_walk_frame, desired_player_direction};
#[cfg(test)]
use wolf_data::{GameConfig, Map, MoveData, RawCommand, RouteCommand};

use crate::render_scene::SceneZoom;
use crate::tile_actor::TileActorError;
use crate::world::{VarContext, WorldError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use thiserror::Error;
use wolf_data::{MapEvent, Page, TileSet, WolfString};

/// Actor ID representing the player character in WOLF commands (`124`, `130`, `201`).
pub const PLAYER_ACTOR_ID: i32 = -2;
/// Actor ID sentinel meaning "this map event" in WOLF commands (`124`, `201`).
pub const THIS_EVENT_ACTOR_ID: i32 = -1;

/// Errors returned by [`MapScene`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SceneError {
    #[error("invalid scene configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid scene command opcode {opcode}: {reason}")]
    InvalidCommand { opcode: u32, reason: String },
    #[error("actor {0} not found on active map")]
    UnknownActor(i32),
    #[error("tile buffer mismatch or absent on active map")]
    MissingTileBuffer,
    #[error("world lookup error: {0}")]
    World(#[from] WorldError),
    #[error("tile/actor render emission error: {0}")]
    TileActor(#[from] TileActorError),
}

/// Map transfer request emitted by WOLF opcode `130` (`PlaceMove`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapTransferRequest {
    pub map_id: u32,
    /// Target X in WOLF half-tile coordinates (`tile_x * 2`).
    pub x_half_tiles: i32,
    /// Target Y in WOLF half-tile coordinates (`tile_y * 2`).
    pub y_half_tiles: i32,
    /// Optional forced player facing direction (`1..=9`), `None` keeps current direction.
    pub direction: Option<i16>,
    /// Transition mode word passed by `130`.
    pub transition: i32,
}

/// Candidate map event triggered by player confirmation, touch, auto, or parallel execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TriggerEvent {
    pub event_id: u32,
    pub page_index: usize,
    /// Page trigger kind (`0`=decide, `1`=auto, `2`=parallel, `3`=player touch, `4`=event touch).
    pub trigger: u8,
}

/// Side-effect produced while stepping movement routes during [`MapScene::tick`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SceneEffect {
    /// Route opcode `41`: play SysDB SE row on route SE group 1.
    PlayRouteSe(i32),
    /// Route self-variable mutation on a map event.
    UpdateEventSelfVar {
        event_id: u32,
        slot: i32,
        value: i32,
    },
    /// Actor started a map transfer (e.g., via command `130`).
    TransferRequested(MapTransferRequest),
    /// A delayed `173` (`EraseEvent`) timer expired and erased `event_id` on `map_id`.
    EventErased { map_id: u32, event_id: u32 },
    /// Unrecognized or unsupported move-route opcode (e.g. `42`/`43`) skipped during stepping.
    UnsupportedRouteOpcode { actor_id: i32, opcode: u8 },
}

/// Active `280` (`MapEffect`) deterministic screen shake state (`GamePro.exe` `0x4bd130`/`0x4a6dd0`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShakeState {
    /// Horizontal shake amplitude in pixels (`0` = inactive).
    pub power: i32,
    /// Remaining horizontal shake frames (`0` = inactive unless legacy `continuous`).
    pub remaining_ticks: i32,
    /// Legacy continuous shake flag retained for `#316` checkpoints (`false` for native `280`).
    pub continuous: bool,
    /// Horizontal shake speed level (`>= 1`, higher = faster).
    pub speed: i32,
    /// Vertical shake amplitude in pixels (`0` = inactive, `280` `mode == 1`).
    #[serde(default)]
    pub vertical_power: i32,
    /// Remaining vertical shake frames (`0` = inactive).
    #[serde(default)]
    pub vertical_remaining_ticks: i32,
    /// Vertical shake speed level (`>= 1`, higher = faster).
    #[serde(default)]
    pub vertical_speed: i32,
}

impl ScreenShakeState {
    fn horiz_active(&self) -> bool {
        self.power > 0 && (self.continuous || self.remaining_ticks > 0)
    }

    fn vert_active(&self) -> bool {
        self.vertical_power > 0 && self.vertical_remaining_ticks > 0
    }

    pub fn is_active(&self) -> bool {
        self.horiz_active() || self.vert_active()
    }

    pub fn offset(&self, tick: u64) -> [f32; 2] {
        let dx = if self.horiz_active() {
            let phase = (tick as f64 + 1.0) * (0.35 * f64::from(self.speed.max(1)));
            (phase.sin() * f64::from(self.power)) as f32
        } else {
            0.0
        };
        let dy = if self.vert_active() {
            let phase = (tick as f64 + 1.0) * (0.35 * f64::from(self.vertical_speed.max(1)));
            (phase.sin() * f64::from(self.vertical_power)) as f32
        } else {
            0.0
        };
        [dx, dy]
    }

    pub fn tick(&mut self) {
        // Native `GamePro.exe` `0xa0d2e5` / `0xa0d396`: `remaining >= 100_000` (`0x186a0`,
        // i.e. `duration >= 99_999`) runs infinitely until stopped by `op=280 mode 2` or
        // overwritten by a finite shake.
        if !self.continuous && self.remaining_ticks > 0 && self.remaining_ticks < 100_000 {
            self.remaining_ticks -= 1;
            if self.remaining_ticks == 0 {
                self.power = 0;
            }
        }
        if self.vertical_remaining_ticks > 0 && self.vertical_remaining_ticks < 100_000 {
            self.vertical_remaining_ticks -= 1;
            if self.vertical_remaining_ticks == 0 {
                self.vertical_power = 0;
            }
        }
    }
}

/// Camera position and `281` lock/scroll state in logical pixels.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraState {
    /// Top-left camera viewport offset in logical pixels.
    pub position: [i32; 2],
    /// `281` lock mask: bit 0 = lock X, bit 1 = lock Y (modes `2..=5`).
    pub lock_mask: u8,
    /// Legacy absolute manual scroll destination `[x, y]` in pixels (retained for `#316` saves).
    pub scroll_target: Option<[i32; 2]>,
    /// Manual scroll speed in pixels per tick (`>= 1`).
    pub scroll_speed: i32,
    /// Pre-clamp signed `281` scroll offset `[dx, dy]` in logical pixels relative to base camera.
    #[serde(default)]
    pub scroll_offset: [i32; 2],
    /// Active `281` scroll offset destination `[dx, dy]` in logical pixels (`None` when settled).
    #[serde(default)]
    pub scroll_offset_target: Option<[i32; 2]>,
    /// Latched base camera origin `[x, y]` while `lock_mask != 0` (`None` when unlocked).
    #[serde(default)]
    pub locked_base: Option<[i32; 2]>,
}

/// Runtime entry for one map event, pairing its parsed pages with live [`ActorState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapEventRuntime {
    pub event: MapEvent,
    pub actor: ActorState,
    /// When this event was dynamically cloned via `op=122 <<MAKE_EVENT.../COPY=src>>`,
    /// points to the source event ID in `ProgramLibrary` while `event.id` retains its own
    /// distinct ID for `Self[]` variables and actor addressing.
    #[serde(default)]
    pub program_event_id: Option<u32>,
    /// `true` when dynamically created by `op=122 <<MAKE_EVENT_X=...>>` (eligible for `<<DELETE_EVENT_ID>>`).
    #[serde(default)]
    pub dynamic_made: bool,
}

impl MapEventRuntime {
    pub fn program_event_id(&self) -> u32 {
        self.program_event_id.unwrap_or(self.event.id)
    }
}

/// Parameters for `MapScene::make_dynamic_event` (`op=122 0x40200 <<MAKE_EVENT_X=...>>`, #36).
#[derive(Debug, Clone)]
pub struct MakeEventParams {
    pub x: i32,
    pub y: i32,
    pub half: bool,
    pub explicit_id: Option<i32>,
    pub trigger: Option<u8>,
    pub extend: Option<(u8, u8)>,
    pub copy_from: Option<i32>,
    pub shade: Option<u8>,
    pub one_by_one: bool,
    pub graphic: String,
}

/// Complete live map scene state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapScene {
    pub map_id: u32,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub tiles: Option<Vec<i32>>,
    pub tileset: TileSet,
    pub tile_px: u32,
    pub directions: u8,
    pub patterns: u8,
    /// `[loop_x, loop_y]` wrap flags.
    pub loop_axes: [bool; 2],
    /// Highest layer count checked for collision (`Game.dat` `configuration[36]`, or `layers`).
    pub collision_layer_limit: usize,
    /// Global step mode from `Game.dat` `configuration[8]` (`1` = full-tile step 2, `0` = half-tile step 1).
    pub configured_step_mode: u8,
    /// Engine version word from `Game.dat` (`word[15]`, e.g., `220`, `230`, `350`).
    pub native_version: Option<i16>,
    pub tick: u64,
    pub player: ActorState,
    pub events: BTreeMap<u32, MapEventRuntime>,
    pub camera: CameraState,
    pub pending_transfer: Option<MapTransferRequest>,
    /// Actor IDs currently awaited by `202` (`WaitForMove`).
    pub waited_actors: Vec<i32>,
    /// Party follower actors (`-3..=-7`, matching WOLF `270` slots `2..=6` & `124`/`201`).
    #[serde(default)]
    pub party_followers: BTreeMap<i32, ActorState>,
    /// One-based 6-member party graphic table (`270` / IDA `A2A570`).
    #[serde(default)]
    pub party_characters: BTreeMap<i32, (String, String)>,
    /// Saved 6-member party graphic snapshot (`270 [116]` save / `270 [132]` restore, `0x11ad504`).
    #[serde(default)]
    pub saved_party_characters: BTreeMap<i32, (String, String)>,
    /// Saved 6-member party CharaChip overlay layers (`270 [116]` save / `270 [132]` restore,
    /// `GamePro.exe` `0xa3dc00..0xa3e38d`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub saved_party_overlays: BTreeMap<i32, BTreeMap<i32, String>>,
    /// Caterpillar party follower trail toggle (`270 [52]` ON / `270 [68]` OFF, `0x11b07f1`).
    #[serde(default)]
    pub caterpillar_enabled: bool,
    /// Party auto-follow flag (`270 [148]` ON / `270 [164]` OFF, `0x11ad649`; native boot default `true`).
    #[serde(default = "default_true")]
    pub party_flag: bool,
    /// Active map tileset ID (`map.tileset`, updated by `241`).
    #[serde(default)]
    pub tileset_id: u32,
    /// Pending `241` (`ChipSet`) tileset ID switch committed by [`crate::engine::WolfEngine`].
    #[serde(default)]
    pub pending_tileset_id: Option<u32>,
    /// Active `280` (`MapEffect`) deterministic screen shake state.
    #[serde(default)]
    pub screen_shake: ScreenShakeState,
    /// Player walking speed table in quarter-pixels/tick (`Game.dat` words `1,3,5,7,9,11,13`).
    #[serde(default = "default_walking_speeds")]
    pub player_walking_speeds: [i16; 7],
    /// Event walking speed table in quarter-pixels/tick (`Game.dat` words `2,4,6,8,10,12,14`).
    #[serde(default = "default_walking_speeds")]
    pub event_walking_speeds: [i16; 7],
    /// Diagonal movement speed percentages `[x_pct, y_pct]` (`Sys[129..=130]`, default `100`).
    #[serde(default = "default_diagonal_percent")]
    pub diagonal_percent: [i32; 2],
    /// Pending delayed `173` (`EraseEvent`) countdowns `(event_id, remaining_ticks)`, cleared on map reload.
    #[serde(default)]
    pub pending_erases: Vec<(u32, i32)>,
    /// Active map parallax background (`遠景`, `SysDB[0]`/`SysDB[13]` + `Sys[66..=68]`/`SysStr[30]`).
    #[serde(default)]
    pub parallax: MapParallaxState,
    /// Active map foreground fog (`フォグ`, `SysDB[13]` + `Sys[61..=65]`/`SysS[31]`).
    #[serde(default)]
    pub fog: MapFogState,
    /// Event/NPC movement directions (`4` or `8`, `Game.dat` `configuration[2]`; `0` falls back to `directions`).
    #[serde(default)]
    pub event_directions: u8,
    /// Whether character shadow rendering is enabled (`Game.dat` `configuration[5] == 1`).
    #[serde(default)]
    pub shadows_enabled: bool,
    /// Cached `SysDB[9]` shadow graphic paths (`row_id -> normalized path`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shadow_paths: BTreeMap<u8, String>,
    /// Resolved 0-based `SysDB[9]` row for the player (`Sys[36]`, `None` when `< 0`).
    #[serde(default)]
    player_shadow_row: Option<u8>,
    /// Resolved 0-based `SysDB[9]` rows for followers `-3..=-7` (`Sys[87..=91]`, `-1` inherits
    /// `player_shadow_row`, `<= -2` is `None`, `>= 0` is `Some(row)` per IDA `sub_9DF5F0`).
    #[serde(default)]
    follower_shadow_rows: [Option<u8>; 5],
    /// Player camera center offset in pixels (`Sys[131]` X, `Sys[132]` Y; `GamePro.exe` `0x9e944c`).
    #[serde(default)]
    pub camera_center_offset: [i32; 2],
    /// Global vertical character/event sprite Y offset in pixels (`Sys[49]`, `Game.exe` `0x4c48c2`).
    #[serde(default)]
    pub chara_y_offset: i32,
    /// Breadcrumb trail of player `(position_half_tiles, direction)` steps for caterpillar followers (`Sys[37]`).
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub player_trail: VecDeque<([i32; 2], i16)>,
    /// Per-tick pixel-delta trail for `op=290 0x71` (`move_actor_pixels`) party followers
    /// (IDA `sub_9DF430` / `sub_9DF5F0`: `dword_14B0DE0`/`dword_14B0DEC`).
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub player_pixel_trail: VecDeque<[i32; 2]>,
    /// Pending pixel-move flag (`byte_14B0DF8`) consumed by `update_caterpillar_followers`.
    #[serde(default)]
    pending_pixel_move: bool,
    /// Latest player step direction for `op=270` `0x34` (`52`) parallel formation move (`0x14ed1a4`).
    #[serde(default)]
    pub last_player_step_dir: i16,
    /// Last logical viewport `[width, height]` used for camera clamping on direct `Sys[104/105]` writes.
    #[serde(default)]
    pub last_viewport: [u32; 2],
    /// Last active map `op=290(0x02)` zoom state (`([center_x.to_bits(), center_y.to_bits()], scale_percent.to_bits())`)
    /// used to clamp camera coordinates in zoomed world space while keeping `MapScene: Eq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_scene_zoom_bits: Option<([u32; 2], u32)>,
    /// Transient per-axis bitmask (`1` = X, `2` = Y) set when a script writes `Sys[104]`/`Sys[105]`
    /// during the current tick so end-of-tick `refresh_camera_position` does not clobber unlocked
    /// manual writes before the current frame renders; cleared on next tick's `update_camera` or `281`.
    #[serde(skip)]
    pub(crate) sys_camera_override_mask: u8,
    /// Unmodified base tileset flags (`dword_143378C`, never mutated by `op=240`) read by
    /// `op=124 0x2000` selectors `17, 18, 19, 28, 29`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_tileset_flags: Vec<i32>,
    /// Tileset ID corresponding to `base_tileset_flags` (detects direct `tileset` swaps via `op=241`).
    #[serde(default)]
    pub base_tileset_id: Option<u32>,
    /// Autotile horizontal animation frame count `image_w / tile_px` per slot (`1..slot_count`, default `1`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub autotile_anim_frames: Vec<i32>,
    /// Autotile animation frame interval `_FRAME=N` per slot (`1..slot_count`, default `20`, clamped `>= 1`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub autotile_frame_intervals: Vec<i32>,
    /// Tileset ID corresponding to `autotile_anim_frames` / `autotile_frame_intervals`.
    #[serde(default)]
    pub autotile_meta_tileset_id: Option<u32>,
    /// Whether `290[mask]` mode 9 (`0x93`) map tile masking (`dword_14AD7BC`) is enabled.
    #[serde(default)]
    pub map_masked: bool,
    /// `Sys[34]` character sprite Y draw offset (clamped `[1 - tile_px, 0]`, applied to non-tile sprites).
    #[serde(default)]
    pub sys_char_y_offset: i32,
    /// `Game.dat cfg[34]` walk animation loop mode (`false` = ping-pong, `true` = cyclic).
    #[serde(default)]
    pub walk_anim_cyclic: bool,
    /// Active `Game.dat` behavior version word (`ver >= 340` gates).
    #[serde(default)]
    pub behavior_version: u16,
}

impl MapScene {
    /// Returns effective movement direction count (`4` or `8`, from `Game.dat cfg[2]`,
    /// falling back to `self.directions` (`cfg[1]`) when `event_directions == 0`).
    ///
    /// Native WOLF (`Game.exe` `sub_441780` / `sub_446270` / `sub_44E720` / `sub_475DD0`):
    /// `cfg[1]` controls character sprite-sheet & facing directions (4 vs 8) for all actors,
    /// while `cfg[2]` controls movement directions (4 vs 8, e.g. 4-dir sprites with 8-dir
    /// movement in `LiEat`).
    pub const fn effective_event_directions(&self) -> u8 {
        if self.event_directions == 4 || self.event_directions == 8 {
            self.event_directions
        } else {
            self.directions
        }
    }

    /// Returns movement direction count (`4` or `8`) for `actor_id` (`cfg[2]`, falling back to
    /// `cfg[1]` when absent). Sprite facing always uses `self.directions` (`cfg[1]`).
    pub const fn directions_for_actor(&self, _actor_id: i32) -> u8 {
        self.effective_event_directions()
    }

    /// Returns the name of map event `event_id` on the current map (`<<GET_MAPEVENT_NAME_FROM_ID>>`,
    /// `GamePro.exe` `0xa1b289..0xa1b2af`), or `None` if no such event exists.
    pub fn event_name_by_id(&self, event_id: u32) -> Option<&str> {
        self.events.get(&event_id).map(|rt| rt.event.name.as_str())
    }

    /// Returns a reference to the active page of `event_id`, if any.
    pub fn active_page(&self, event_id: u32) -> Option<(usize, &Page)> {
        let rt = self.events.get(&event_id)?;
        let idx = rt.actor.active_page?;
        rt.event.pages.get(idx).map(|p| (idx, p))
    }

    /// Returns an actor by WOLF ID (`-2` player, `-7..=-3` party followers, `>= 0` map event).
    pub fn actor(&self, id: i32) -> Option<&ActorState> {
        if id == PLAYER_ACTOR_ID {
            Some(&self.player)
        } else if (-7..=-3).contains(&id) {
            self.party_followers.get(&id)
        } else if id >= 0 {
            self.events.get(&(id as u32)).map(|e| &e.actor)
        } else {
            None
        }
    }

    /// Returns a mutable reference to an actor by WOLF ID (`-2` player, `-7..=-3` followers, `>= 0` map event).
    pub fn actor_mut(&mut self, id: i32) -> Option<&mut ActorState> {
        if id == PLAYER_ACTOR_ID {
            Some(&mut self.player)
        } else if (-7..=-3).contains(&id) {
            self.party_followers.get_mut(&id)
        } else if id >= 0 {
            self.events.get_mut(&(id as u32)).map(|e| &mut e.actor)
        } else {
            None
        }
    }

    /// Returns the current deterministic screen-shake pixel offset `[dx, dy]`.
    pub fn screen_shake_offset(&self) -> [f32; 2] {
        self.screen_shake.offset(self.tick)
    }

    /// Returns the count of active party members (`1` player + non-empty followers `2..=6`).
    pub fn active_party_count(&self) -> i32 {
        let extra = (2..=6)
            .filter(|slot| {
                self.party_characters
                    .get(slot)
                    .is_some_and(|(g, _)| !g.is_empty())
            })
            .count() as i32;
        1 + extra
    }

    /// Resolves `THIS_EVENT_ACTOR_ID` (`-1`) using `ctx.event_id`.
    pub fn resolve_actor_id(&self, raw_id: i32, ctx: VarContext) -> Result<i32, SceneError> {
        if raw_id == THIS_EVENT_ACTOR_ID {
            ctx.event_id
                .map(|id| id as i32)
                .ok_or(SceneError::UnknownActor(raw_id))
        } else {
            Ok(raw_id)
        }
    }

    /// Returns the active behavior version word (explicit `set_behavior_version` or `Game.dat` word 15).
    pub(super) fn effective_behavior_version(&self) -> u16 {
        if self.behavior_version > 0 {
            self.behavior_version
        } else {
            self.native_version
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(0)
        }
    }

    /// Sets `Sys[34]` character sprite Y draw offset (clamped `[1 - tile_px, 0]`).
    pub fn set_char_y_offset(&mut self, offset: i32) {
        let min_off = 1 - (self.tile_px as i32).max(1);
        self.sys_char_y_offset = offset.clamp(min_off, 0);
    }

    /// Sets `Game.dat cfg[34]` cyclic walk animation mode (`false` = ping-pong, `true` = cyclic).
    pub fn set_walk_anim_cyclic(&mut self, cyclic: bool) {
        self.walk_anim_cyclic = cyclic;
    }

    /// Sets `290[mask]` mode 9/10 map tile mask flag (`dword_14AD7BC`).
    pub fn set_map_masked(&mut self, masked: bool) {
        self.map_masked = masked;
    }

    /// Returns whether `290[mask]` mode 9 map tile masking is enabled.
    pub fn map_masked(&self) -> bool {
        self.map_masked
    }

    /// Sets the active `Game.dat` behavior version word on this scene (`ver >= 340` gates).
    pub fn set_behavior_version(&mut self, ver: u16) {
        self.behavior_version = ver;
    }

    /// Returns sorted `(layer, graphic_or_tile_tag)` entries for an actor (`<<GET_MAPEV_FILENAME[_WITH_LAYER]>>`).
    pub fn actor_overlay_layers(&self, actor_id: i32) -> Option<Vec<(i32, String)>> {
        let actor = self.actor(actor_id)?;
        let mut out = Vec::new();
        if actor.tile_id >= 0 {
            out.push((0, format!("<TILE>{}", actor.tile_id + 32)));
        } else if !actor.graphic.is_empty() {
            out.push((0, actor.graphic.clone()));
        }
        for (&slot, path) in &actor.overlay_graphics {
            if slot != 0 && !path.is_empty() {
                out.push((slot, path.clone()));
            }
        }
        out.sort_by_key(|(slot, _)| *slot);
        Some(out)
    }

    /// Wipes all overlay layers (`slot != 0`) on `actor_id` while preserving base graphic (`<CLEAR>`).
    pub fn clear_actor_overlays(&mut self, actor_id: i32) {
        if let Some(actor) = self.actor_mut(actor_id) {
            actor.overlay_graphics.clear();
        }
    }

    /// Clears ScreenMask clipping (`290` `0x03`) on player, party followers, and all map events.
    pub fn clear_all_actors_masked(&mut self) {
        self.player.masked = false;
        for follower in self.party_followers.values_mut() {
            follower.masked = false;
        }
        for rt in self.events.values_mut() {
            rt.actor.masked = false;
        }
    }

    /// Returns `true` when an active `281` camera scroll animation is in progress.
    pub fn is_camera_scrolling(&self) -> bool {
        self.camera.scroll_offset_target.is_some() || self.camera.scroll_target.is_some()
    }

    /// Returns the tileset image filename for slot `slot` (`0` = base, `1..` = autotiles)
    /// for `op=122 0x40200 <<GET_TILE_FILENAME>>`.
    pub fn tileset_slot_filename(&self, slot: usize) -> Option<&str> {
        self.tileset.images.get(slot).map(WolfString::as_str)
    }

    /// Resolves the `ProgramLibrary` event ID backing `event_id` (equals `event_id` for normal
    /// map events, or the cloned template's source event ID for `<<MAKE_EVENT.../COPY=...>>`).
    pub fn program_event_id_for(&self, event_id: u32) -> u32 {
        self.events
            .get(&event_id)
            .map_or(event_id, MapEventRuntime::program_event_id)
    }

    /// Updates the cached `op=290(0x02)` map zoom used by camera clamping (`refresh_camera_position`
    /// & `write_camera_axis`).
    pub fn set_scene_zoom(&mut self, zoom: Option<SceneZoom>) {
        self.last_scene_zoom_bits = zoom.map(|z| {
            (
                [z.center[0].to_bits(), z.center[1].to_bits()],
                z.scale_percent.to_bits(),
            )
        });
    }

    /// Returns the cached `op=290(0x02)` map zoom used by camera clamping.
    pub fn last_scene_zoom(&self) -> Option<SceneZoom> {
        self.last_scene_zoom_bits
            .map(|([cx, cy], scale)| SceneZoom {
                center: [f32::from_bits(cx), f32::from_bits(cy)],
                scale_percent: f32::from_bits(scale),
            })
    }
}

#[cfg(test)]
mod tests;
